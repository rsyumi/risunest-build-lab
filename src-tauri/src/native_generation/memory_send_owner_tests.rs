use super::*;
use crate::native_generation::{aux_request::tests::{plugin_capture, replay_plugins}, host_port::HostPort};
use crate::native_generation::{cbs::HostCapture, memory_http::OPENAI_MEMORY_LOOPBACK, prepare::admit_ollama};

const CASES: &[u8] = include_bytes!("../../../tests/fixtures/rust-core/memory/send.cases.json");
const CAPTURE: &[u8] = include_bytes!("../../../tests/fixtures/rust-core/memory/send.expected.json");

fn overlay(value: &Value, changes: &Value) -> Value {
    let mut merged = value.as_object().unwrap().clone();
    if let Some(changes) = changes.as_object() {
        merged.extend(changes.clone());
    }
    Value::Object(merged)
}

fn database(base: &Value, entry: &Value, origin: &str) -> Value {
    let mut root = overlay(&base["root"], &entry["root"]);
    let mut character = overlay(&base["character"], &entry["character"]);
    let mut conversation = overlay(&base["conversation"], &entry["conversation"]);
    conversation["message"] = entry.get("messages").unwrap_or(&base["messages"]).clone();
    character["chats"] = json!([conversation]);
    root["ollamaURL"] = json!(origin);
    root["characters"] = json!([character]);
    root["botPresets"] = json!([overlay(&base["preset"], &entry["preset"])]);
    root
}

pub(in crate::native_generation) fn preview_case(id: &str, origin: &str) -> (Value, Value, Value) {
    let (cases, expected) = buffered_oracle(CASES, CAPTURE);
    let index = cases["cases"].as_array().unwrap().iter().position(|entry| entry["id"] == id).unwrap();
    let entry = &cases["cases"][index];
    let observation = &expected["cases"][index];
    assert_eq!(observation["id"], id);
    (database(&cases["base"], entry, origin), entry["steps"].clone(), observation["result"]["trace"].clone())
}

fn memory(conversation: &Value) -> Value {
    let mut marker = json!({});
    for field in ["supaMemoryData", "hypaV2Data", "hypaV3Data", "lastMemory"] {
        marker[field] = match conversation.get(field) {
            Some(value) => json!({"present":true, "value":value}),
            None => json!({"present":false}),
        };
    }
    marker
}

fn response(step: &Value) -> Reply {
    let status = match step["status"].as_u64().unwrap_or(200) {
        200 => "200 OK",
        500 => "500 Internal Server Error",
        503 => "503 Service Unavailable",
        status => panic!("Unrecognized memory fixture HTTP status {status}"),
    };
    let body = match step["phase"].as_str().unwrap() {
        "completions" => step["reply"].clone(),
        "embedding" => step.get("reply").cloned().unwrap_or_else(|| json!({
            "object": "list",
            "data": step["vectors"].as_array().unwrap().iter().enumerate().map(|(index, vector)|
                json!({"object":"embedding", "index":index, "embedding":vector})).collect::<Vec<_>>()
        })),
        "summary" | "main" if !step["error"].is_null() => json!({"error":step["error"]}),
        "summary" | "main" => json!({
            "model":"synthetic-memory-model", "done":true, "message":{"role":"assistant", "content":step["content"]}
        }),
        phase => panic!("Unexpected native memory phase {phase}"),
    };
    Reply::Respond { status, body: serde_json::to_vec(&body).unwrap() }
}

// The production owner draws fresh random numbers. This fixture's equally sized
// summaries permit three of the four candidates; TS can pick them in any order, then
// sends the chosen summaries in conversation order.
fn qualify_random_fill(observation: &mut Value, conversation: &Value) {
    let field = &conversation["hypaV3Data"];
    let actual = field["metrics"]["lastRandomSummaries"].as_array().unwrap();
    let expected_field = &observation["afterReloadStored"]["hypaV3Data"]["value"];
    let expected = expected_field["metrics"]["lastRandomSummaries"].as_array().unwrap();
    assert_eq!(actual.len(), expected.len());
    let summaries = expected_field["summaries"].as_array().unwrap();
    let recent = expected_field["metrics"]["lastRecentSummaries"].as_array().unwrap();
    let mut selected = actual.iter().map(|index| {
        let index = index.as_u64().unwrap() as usize;
        assert!(index < summaries.len() && !recent.contains(&json!(index)), "random fill picked an ineligible summary");
        index
    }).collect::<Vec<_>>();
    selected.sort_unstable();
    selected.dedup();
    assert_eq!(selected.len(), actual.len(), "random fill repeated a summary");
    let summary_text = |random: &[Value]| {
        let mut indices = random.iter().chain(recent).map(|index| index.as_u64().unwrap() as usize).collect::<Vec<_>>();
        indices.sort_unstable();
        indices.iter().map(|&index| summaries[index]["text"].as_str().unwrap()).collect::<Vec<_>>().join("\\n\\n")
    };
    let original = summary_text(expected);
    let chosen = summary_text(actual);
    let wire = observation["trace"][0]["body"].as_str().unwrap();
    assert_eq!(wire.matches(&original).count(), 1, "random fill oracle has one memory block");
    observation["trace"][0]["body"] = json!(wire.replacen(&original, &chosen, 1));
    observation["afterReloadStored"]["hypaV3Data"]["value"]["metrics"]["lastRandomSummaries"] = json!(actual);
    observation["trace"][0]["jsonMemory"]["hypaV3Data"]["value"]["metrics"]["lastRandomSummaries"] = json!(actual);
}

fn verify_wire(server: &loopback::Server, entry: &Value, observation: &Value) {
    let expected = observation["trace"].as_array().unwrap();
    let steps = entry["steps"].as_array().unwrap();
    let id = entry["id"].as_str().unwrap();
    let requests = server.requests();
    verify_requests(&requests, expected, steps, id);
}

fn verify_requests(requests: &[loopback::Request], expected: &[Value], steps: &[Value], id: &str) {
    assert_eq!(requests.len(), expected.len(), "{id}");
    assert_eq!(requests.len(), steps.len(), "{id}");
    for ((request, expected), step) in requests.iter().zip(expected).zip(steps) {
        let phase = step["phase"].as_str().unwrap();
        assert_eq!(expected["phase"], phase, "{id}");
        assert_eq!(request.method, "POST", "{id}: {phase}");
        assert_eq!(request.body, expected["body"].as_str().unwrap().as_bytes(), "{id}: exact {phase} bytes");
        if matches!(phase, "completions" | "embedding") {
            let endpoint = url::Url::parse(expected["url"].as_str().unwrap()).unwrap();
            assert_eq!(request.path, endpoint.path(), "{id}: {phase}");
            let headers = expected["headers"].as_array().unwrap();
            if !headers.iter().any(|header| header[0].as_str().is_some_and(|name| name.eq_ignore_ascii_case("authorization"))) {
                assert!(request.header("authorization").is_none(), "{id}: {phase} remains keyless");
            }
            for header in headers {
                let name = header[0].as_str().unwrap().to_ascii_lowercase();
                assert!(request.header(&name) == header[1].as_str(), "{id}: {phase} {name} must match the captured request");
            }
        } else {
            assert_eq!(request.path, "/api/chat", "{id}: {phase}");
            assert_eq!(request.header("content-type"), Some("application/json"), "{id}: {phase}");
            assert!(request.header("authorization").is_none(), "{id}: {phase} stays on the unauthenticated Ollama fixture");
        }
    }
}

fn verify_admission(harness: &mut Harness, expected: Result<(), PreparationError>, id: &str) {
    let snapshot = harness.store.generation_preparation_snapshot(&harness.intent).unwrap();
    assert_eq!(admit_ollama(&snapshot).map(|_| ()), expected, "{id}");
}

fn verify_refusal(server: &loopback::Server, mut harness: Harness, name: &str, id: &str) {
    verify_admission(&mut harness, Err(PreparationError::Unsupported(name.into())), id);
    verify_reservation_refusal(server, harness, name, id);
}

// Only reservation selects an explicit window. The standalone admission snapshot reads complete history.
fn verify_reservation_refusal(server: &loopback::Server, mut harness: Harness, name: &str, id: &str) {
    let expected = PreparationError::Unsupported(name.into());
    let revision = harness.store.revision().unwrap();
    let before = harness.conversation();
    let result = service::reserve_ollama(&mut harness.store, &harness.intent);
    assert!(matches!(result, Err(GenerationError::Preparation(error)) if error == expected), "{id}: {name}");
    assert!(service::active_generations(&harness.store).unwrap().is_empty(), "{id}");
    assert_eq!(harness.store.revision().unwrap(), revision, "{id}");
    assert_eq!(harness.conversation(), before, "{id}");
    assert!(server.requests().is_empty(), "{id}");
    assert_eq!(harness.cache_opens(), 0, "{id}: refusal does not open the cache");
}

// A decline the run meets ends the reserved send Failed with its name, before any request.
async fn verify_run_failure(server: &loopback::Server, mut harness: Harness, name: &str, id: &str) {
    verify_admission(&mut harness, Ok(()), id);
    let ticket = harness.reserve();
    let expected = PreparationError::Unsupported(name.into());
    let ReadyPreparation::Failed { error, status } = harness.prepare(&ticket).await.unwrap() else { panic!("{id}: {name} did not fail the send") };
    assert_eq!((error, status.phase, status.preparation_error), (expected.clone(), Phase::Failed, Some(expected)), "{id}");
    assert!(server.requests().is_empty(), "{id}");
}

async fn prepare_completion(harness: &Harness, ticket: &Ticket, server: &loopback::Server) -> ReadyPreparation {
    let origin = url::Url::parse(&server.origin).unwrap();
    OPENAI_MEMORY_LOOPBACK.scope(origin, harness.prepare(ticket)).await.unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn supa_memory_completion_failure_redacts_the_selected_wire_key_and_bounds_utf16() {
    const SYNTHETIC_TOKEN: &str = "s\"\\z";
    let fixture: Value = serde_json::from_slice(CASES).unwrap();
    let entry = fixture["cases"].as_array().unwrap().iter()
        .find(|entry| entry["id"] == "supa-completions-summary-failure").unwrap();
    let response = response(&json!({"phase":"completions", "status":500, "reply":{
        "error": format!("short context {SYNTHETIC_TOKEN}; {}", "🦊".repeat(3000)),
    }}));
    let server = serve(vec![response]).await;
    let mut settings = database(&fixture["base"], entry, &server.origin);
    settings["supaMemoryKey"] = json!(format!("{SYNTHETIC_TOKEN} "));
    let mut harness = setup_database(settings);
    let ticket = harness.reserve();
    let ReadyPreparation::Failed { error: PreparationError::Memory(message), status } =
        prepare_completion(&harness, &ticket, &server).await
    else { panic!("the owned summary failure was not reported") };
    assert_eq!(status.preparation_error, Some(PreparationError::MemoryFailed));
    assert!(message.starts_with("SupaMemory: HTTP: {\"error\":\"short context [redacted]; "));
    let escaped = serde_json::to_string(SYNTHETIC_TOKEN).unwrap();
    assert!(!message.contains(SYNTHETIC_TOKEN) && !message.contains(&escaped[1..escaped.len() - 1]));
    assert!((4095..=4096).contains(&message.encode_utf16().count()));
    assert!(message.ends_with('🦊'));
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].header("authorization").is_some_and(|value| value == format!("Bearer {SYNTHETIC_TOKEN}")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn supa_memory_completion_success_keeps_the_credential_out_of_storage_and_the_primary_request() {
    let fixture: Value = serde_json::from_slice(CASES).unwrap();
    let entry = fixture["cases"].as_array().unwrap().iter()
        .find(|entry| entry["id"] == "supa-completions-summary-success").unwrap();
    for (key, text, expected, sensitive) in [
        ("synthetic-legacy-completions-key-5421", "Note synthetic-legacy-completions-key-5421.", "Note [redacted].", true),
        ("cat", "A cat waits.", "A cat waits.", false),
    ] {
        let summary = serve(vec![response(&json!({"phase":"completions", "reply":{"choices":[{"text":text}]}}))]).await;
        let primary = serve(vec![response(&json!({"phase":"main", "content":"Synthetic main reply."}))]).await;
        let mut settings = database(&fixture["base"], entry, &primary.origin);
        settings["supaMemoryKey"] = json!(format!("{key} "));
        let mut harness = setup_database(settings);
        let ticket = harness.reserve();
        assert!(summary.requests().is_empty() && primary.requests().is_empty());
        let ReadyPreparation::Ready(ready) = prepare_completion(&harness, &ticket, &summary).await
        else { panic!("the owned summary did not finish") };
        let stored = harness.conversation();
        let memory = stored["supaMemoryData"].as_str().unwrap();
        assert!(memory.contains(expected));
        assert!(!sensitive || !memory.contains(key));
        assert!(primary.requests().is_empty());
        let summary_requests = summary.requests();
        assert_eq!(summary_requests.len(), 1);
        assert!(summary_requests[0].header("authorization").is_some_and(|value| value == format!("Bearer {key}")));

        let execution = finish(harness.execute(ready)).await;
        assert_labeled_output_row(&harness, &ticket, &execution, "Synthetic main reply.", "Ollama Local synthetic-memory-model");
        let primary_requests = primary.requests();
        assert_eq!(primary_requests.len(), 1);
        let body = std::str::from_utf8(&primary_requests[0].body).unwrap();
        assert!(body.contains(expected));
        assert!(!sensitive || !body.contains(key));
        assert!(primary_requests[0].header("authorization").is_none());
        let reopened = PersistentStore::open(harness.directory.path()).unwrap();
        let restored = reopened.read_conversation("character", "conversation", None).unwrap().unwrap().value;
        assert!(restored["supaMemoryData"].as_str().is_some_and(|value| value == memory));
    }
}

fn reserve_plugins(harness: &mut Harness, capture: crate::native_generation::cbs::PluginCapture) -> Ticket {
    let mut host = output_host(false);
    host.plugins = Some(capture);
    harness.intent.host = Some(host);
    let (ticket, _, _, page_calls, ..) = service::reserve_ollama_with_route(&mut harness.store, &harness.intent, None).unwrap();
    assert!(page_calls, "the page must serve the summary during preparation");
    ticket
}

fn preparing_plugins(harness: &Harness, ticket: &Ticket, port: &Arc<HostPort>)
    -> tokio::task::JoinHandle<service::PreparationServiceResult<ReadyPreparation>> {
    tokio::spawn(service::prepare_ready_ollama_async(ticket.clone(), harness.host.clone(), harness.access.clone(),
        Arc::default(), None, Some(port.clone())))
}

async fn compare_send(base: &Value, entry: &Value, observation: &Value) {
    let port = entry["plugin"].is_string().then(Arc::<HostPort>::default);
    let send = Box::pin(compare_recorded_send(base, entry, observation, port.as_ref()));
    if let Some(port) = port.as_ref() {
        let replay = replay_plugins(port, observation, "memory");
        tokio::time::timeout(std::time::Duration::from_secs(60), async { tokio::join!(send, replay) }).await
            .unwrap_or_else(|_| panic!("plugin operation did not settle: {}", entry["id"]));
    } else {
        send.await
    }
}

async fn compare_recorded_send(base: &Value, entry: &Value, observation: &Value, port: Option<&Arc<HostPort>>) {
    let id = entry["id"].as_str().unwrap();
    let expectation = entry["expected"].as_str().unwrap();
    let aborts_request = entry["mode"] == "hypav3" && expectation == "aborted";
    let parsed_history = observation.get("parsedHistory");
    let mut observation = observation.clone();
    let steps = entry["steps"].as_array().unwrap();
    let release = Arc::new(Notify::new());
    let embedding_usage = observation.get("embeddingCache").map(|entries| {
        let bytes = steps.first().unwrap()["vectors"].as_array().unwrap().iter()
            .map(|vector| vector.as_array().unwrap().len() as u64 * 4).sum();
        (entries.as_array().unwrap().len() as u64, bytes)
    });
    let replies = steps.iter().enumerate().map(|(index, step)| {
        if aborts_request && step["abort"] == true { return Reply::HoldHeaders; }
        let reply = response(step);
        if step["phase"] == "main" || step["abort"] == true || (embedding_usage.is_some() && index == 1) {
            gated(&release, reply)
        } else { reply }
    }).collect();
    let server = serve(replies).await;
    let mut database = database(base, entry, &server.origin);
    if embedding_usage.is_some() {
        database["hypaCustomSettings"]["url"] = json!(format!("{}/v1", server.origin));
    }
    let mut harness = setup_database(database);
    let before = harness.conversation();
    let history = parsed_history.unwrap_or(&before["message"]).as_array().unwrap();
    assert_eq!(memory(&before), observation["before"], "{id}");
    let summary_aware = id == "hypav3-remote-similarity-picks-middle-greeting";
    if summary_aware {
        let mut host = output_host(false);
        host.summary_aware_total = Some(harness.message_count);
        harness.intent.host = Some(host);
    }
    if entry["historyLimit"] == true {
        // Only the suffix beginning at the reset marker is visible to the current-chat parser and the search.
        harness.intent.history_window = Some(crate::native_generation::inputs::HistoryWindowRequest { multiplier: 1.0 });
    }
    let ticket = if let Some(plugin) = entry["plugin"].as_str() {
        reserve_plugins(&mut harness, plugin_capture(plugin))
    } else {
        verify_admission(&mut harness, Ok(()), id);
        harness.reserve()
    };
    assert!(server.requests().is_empty(), "{id}: reservation never sends");
    assert_eq!(harness.conversation(), before, "{id}: reservation never commits memory");
    if summary_aware {
        // Full history also fits here and would produce the same wire. Check the reserved suffix.
        let body: Value = serde_json::from_str(&journal(&harness.store)).unwrap();
        let preparation = &body["journal"]["records"][ticket.sequence.0.to_string()]["preparation"];
        assert_eq!(preparation["window"]["start"], 3, "{id}: five uncovered turns");
    }

    let completions = steps.first().is_some_and(|step| step["phase"] == "completions");
    let result = if expectation == "aborted" {
        let preparing = harness.preparing(&ticket);
        while server.requests().len() < steps.len() { server.seen().await; }
        assert_eq!(harness.conversation(), before, "{id}: summary still held");
        assert_eq!(harness.evidence(&ticket).dispatch, DispatchState::None);
        let ReadyPreparation::Existing(existing) = harness.prepare(&ticket).await.unwrap() else { panic!("{id}: duplicate prepares") };
        assert_eq!(existing.phase, Phase::Running, "{id}");
        assert_eq!(service::cancel_generation(&mut harness.store, &ticket).unwrap().phase, Phase::Running, "{id}: soft Stop");
        assert_eq!(harness.evidence(&ticket).cancel_decision, Some(CancelReason::User));
        if !aborts_request { release.notify_one(); }
        prepared(preparing).await.unwrap()
    } else if completions {
        prepare_completion(&harness, &ticket, &server).await
    } else if let Some(usage) = embedding_usage {
        assert_eq!(harness.cache_opens(), 0, "{id}: reservation never opens the cache");
        assert_eq!(harness.store.device_store().unwrap().hypa_embedding_usage().unwrap(), (0, 0));
        let preparing = harness.preparing(&ticket);
        while server.requests().len() < 2 { server.seen().await; }
        assert_eq!(memory(&harness.conversation()), observation["trace"][1]["jsonMemory"], "{id}: pre-primary conversation");
        assert_eq!(harness.evidence(&ticket).dispatch, DispatchState::None);
        assert_eq!(harness.store.device_store().unwrap().hypa_embedding_usage().unwrap(), usage, "{id}: documents are durable before a query");
        release.notify_one();
        prepared(preparing).await.unwrap()
    } else if let Some(port) = port {
        prepared(preparing_plugins(&harness, &ticket, port)).await.unwrap()
    } else {
        prepared(harness.preparing(&ticket)).await.unwrap()
    };

    let expected_phase = match result {
        ReadyPreparation::Ready(mut ready) => {
            if let Some(port) = port { ready.attach_host_port(|| Some(port.clone())); }
            assert!(matches!(expectation, "success" | "main-failure"), "{id}");
            let execution = harness.execute(ready);
            while server.requests().len() < steps.len() { server.seen().await; }
            if id == "hypav3-similarity-off-random-fill" {
                qualify_random_fill(&mut observation, &harness.conversation());
            }
            let main = observation["trace"].as_array().unwrap().last().unwrap();
            assert_eq!(main["phase"], "main", "{id}");
            assert_eq!(memory(&harness.conversation()), main["jsonMemory"], "{id}: memory is durable before primary response");
            assert_eq!(harness.evidence(&ticket).dispatch, DispatchState::Issued, "{id}");
            assert_eq!(&harness.messages(), history, "{id}: primary reply still held");
            release.notify_one();
            let execution = finish(execution).await;
            if expectation == "success" {
                let expected = &observation["output"];
                assert_labeled_output_row(&harness, &ticket, &execution, expected["data"].as_str().unwrap(),
                    "Ollama Local synthetic-memory-model");
                let conversation = harness.conversation();
                let output = conversation["message"].as_array().unwrap().last().unwrap();
                assert_eq!(output["role"], expected["role"], "{id}");
                for field in ["inputTokens", "outputTokens"] {
                    assert_eq!(output["generationInfo"][field], expected[field], "{id}: {field}");
                }
                Phase::Completed
            } else {
                let diagnostic = execution.diagnostic.as_ref().unwrap();
                assert_eq!(String::from_utf16_lossy(diagnostic.message.as_ref().unwrap()),
                    observation["outcome"]["error"]["message"].as_str().unwrap(), "{id}");
                assert!(execution.output.is_none(), "{id}");
                Phase::Failed
            }
        }
        ReadyPreparation::Failed { status, error } => {
            let diagnostic = match expectation {
                "memory-failure" => &observation["alerts"][0],
                "embedding-failure" => &observation["outcome"]["error"]["message"],
                _ => panic!("{id}: unexpected failure {error:?}"),
            };
            assert_eq!(status.phase, Phase::Failed, "{id}");
            assert_eq!(error, PreparationError::Memory(diagnostic.as_str().unwrap().into()), "{id}");
            assert_eq!(status.preparation_error, Some(PreparationError::MemoryFailed), "{id}");
            assert_eq!(harness.evidence(&ticket).dispatch, DispatchState::None, "{id}");
            Phase::Failed
        }
        ReadyPreparation::Existing(status) => {
            assert_eq!(expectation, "aborted", "{id}");
            assert_eq!(status.phase, Phase::Cancelled, "{id}");
            assert_eq!(harness.evidence(&ticket).dispatch, DispatchState::None, "{id}");
            Phase::Cancelled
        }
    };
    let after = harness.conversation();
    let rows = after["message"].as_array().unwrap();
    assert_eq!(rows.len(), harness.message_count + usize::from(expectation == "success"), "{id}");
    assert_eq!(&rows[..harness.message_count], history, "{id}");
    assert_eq!(after["futureConversation"], before["futureConversation"], "{id}");
    assert_eq!(memory(&after), observation["afterReloadStored"], "{id}");

    let mut reopened = PersistentStore::open(harness.directory.path()).unwrap();
    assert_eq!(service::resolve_owner(&mut reopened, &ticket).unwrap().phase, expected_phase, "{id}");
    let ReadyPreparation::Existing(duplicate) = harness.prepare(&ticket).await.unwrap() else { panic!("{id}: duplicate executes") };
    assert_eq!(duplicate.phase, expected_phase, "{id}");
    let restored = reopened.read_conversation("character", "conversation", None).unwrap().unwrap().value;
    assert_eq!(restored, after, "{id}: reopened store");
    if let Some(usage) = embedding_usage {
        assert_eq!(reopened.device_store().unwrap().hypa_embedding_usage().unwrap(), usage, "{id}: reopened document cache");
    }
    verify_wire(&server, entry, &observation);
}

fn hanurai_database(base: &Value, entry: &Value, origin: &str) -> Value {
    let mut database = database(base, entry, origin);
    database["hypaCustomSettings"]["url"] = json!(format!("{origin}/v1"));
    let chats = database["characters"][0]["chats"].as_array_mut().unwrap();
    let mut warm = chats[0].clone();
    warm["id"] = json!("warm");
    chats.push(warm);
    database
}

fn stored_conversation(store: &PersistentStore, id: &str) -> Value {
    store.read_conversation("character", id, None).unwrap().unwrap().value
}

async fn compare_hanurai_send(base: &Value, entry: &Value, observation: &Value) {
    let steps = entry["steps"].as_array().unwrap();
    let trace = observation["trace"].as_array().unwrap();
    let release = Arc::new(Notify::new());
    let cold = steps.iter().enumerate().map(|(index, step)| {
        let reply = response(step);
        if index == 1 { gated(&release, reply) } else { reply }
    });
    let warm = steps[1..].iter().enumerate().map(|(index, step)| {
        let reply = response(step);
        if index == 0 { gated(&release, reply) } else { reply }
    });
    let server = serve(cold.chain(warm).collect()).await;
    let mut harness = setup_database(hanurai_database(base, entry, &server.origin));
    let expected_usage = (observation["embeddingCache"].as_array().unwrap().len() as u64, 72);
    assert_eq!(expected_usage.0, 6);
    assert_eq!(harness.store.device_store().unwrap().hypa_embedding_usage().unwrap(), (0, 0));

    for (id, start, expected_steps, expected_trace) in [
        ("conversation", 0, &steps[..], &trace[..]),
        ("warm", steps.len(), &steps[1..], &trace[1..]),
    ] {
        let before = stored_conversation(&harness.store, id);
        let device_before = harness.store.device_store().unwrap().revision().unwrap();
        let usage_before = harness.store.device_store().unwrap().hypa_embedding_usage().unwrap();
        let cache_opens = harness.cache_opens();
        let ticket = harness.reserve_in(id);
        verify_admission(&mut harness, Ok(()), id);
        assert_eq!(server.requests().len(), start, "{id}: no request in reservation");
        assert_eq!(harness.cache_opens(), cache_opens, "{id}: no cache segments in reservation");
        assert_eq!(harness.store.device_store().unwrap().revision().unwrap(), device_before, "{id}: no device write in reservation");
        assert_eq!(harness.store.device_store().unwrap().hypa_embedding_usage().unwrap(), usage_before);
        assert_eq!(stored_conversation(&harness.store, id), before);
        let preparing = harness.preparing(&ticket);
        let query_pending = start + if id == "warm" { 1 } else { 2 };
        while server.requests().len() < query_pending { server.seen().await; }
        assert_eq!(harness.evidence(&ticket).dispatch, DispatchState::None);
        assert_eq!(harness.cache_opens() - cache_opens, if id == "warm" { 1 } else { 2 });
        assert_eq!(harness.store.device_store().unwrap().hypa_embedding_usage().unwrap(), expected_usage,
            "{id}: documents are already durable at the first query");
        release.notify_one();
        let ReadyPreparation::Ready(ready) = prepared(preparing).await.unwrap() else { panic!("{id}: Hanurai must finish preparation") };
        assert_eq!(server.requests().len(), start + expected_steps.len() - 1, "{id}: no primary request during preparation");
        assert_eq!(harness.cache_opens() - cache_opens, if id == "warm" { 1 } else { 2 }, "{id}: queries never touch the cache");
        assert_eq!(memory(&stored_conversation(&harness.store, id)), observation["before"]);
        let execution = finish(harness.execute(ready)).await;
        assert_eq!(phase(&execution), Phase::Completed, "{id}: {execution:?}");
        let after = stored_conversation(&harness.store, id);
        let rows = after["message"].as_array().unwrap();
        assert_eq!(rows.len(), harness.message_count + 1);
        assert_eq!(&rows[..harness.message_count], before["message"].as_array().unwrap());
        assert_eq!(after["futureConversation"], before["futureConversation"]);
        assert_eq!(memory(&after), observation["afterReloadStored"]);
        let output = rows.last().unwrap();
        assert_eq!(output["role"], observation["output"]["role"]);
        assert_eq!(output["data"], observation["output"]["data"]);
        for field in ["inputTokens", "outputTokens"] {
            assert_eq!(output["generationInfo"][field], observation["output"][field], "{id}: {field}");
        }
        let mut reopened = PersistentStore::open(harness.directory.path()).unwrap();
        assert_eq!(stored_conversation(&reopened, id), after);
        assert_eq!(reopened.device_store().unwrap().hypa_embedding_usage().unwrap(), expected_usage);
        if id == "warm" {
            assert_eq!(reopened.device_store().unwrap().revision().unwrap(), device_before, "warm cache neither rewrites documents nor stores queries");
        }
        assert_eq!(service::resolve_owner(&mut reopened, &ticket).unwrap().phase, Phase::Completed);
        let ReadyPreparation::Existing(duplicate) = harness.prepare(&ticket).await.unwrap() else { panic!("{id}: duplicate executes") };
        assert_eq!(duplicate.phase, Phase::Completed);
        verify_requests(&server.requests()[start..], expected_trace, expected_steps, id);
    }
}

async fn compare_hypav2_send(base: &Value, entry: &Value, observation: &Value, fails: bool, stops: bool) {
    let id = entry["id"].as_str().unwrap();
    let steps = entry["steps"].as_array().unwrap();
    let trace = observation["trace"].as_array().unwrap();
    let phase = if stops { Phase::Cancelled } else if fails { Phase::Failed } else { Phase::Completed };
    let auxiliary = if fails { 3 } else { 5 };
    let reply_count = auxiliary + usize::from(phase == Phase::Completed);
    let release = Arc::new(Notify::new());
    let query_error = json!({"error":"Synthetic HypaV2 query failure."});
    let server = serve(steps[..reply_count].iter().enumerate().map(|(index, step)| {
        let reply = if fails && index == 2 {
            response(&json!({"phase":"embedding", "status":503, "reply":query_error}))
        } else { response(step) };
        gated(&release, reply)
    }).collect()).await;
    let mut database = database(base, entry, &server.origin);
    if fails {
        database["characters"][0]["chats"][0]["hypaV2Data"] = json!({"lastMainChunkID":0,"chunks":[],"mainChunks":[]});
    }
    let mut harness = setup_database(database);
    let before = harness.conversation();
    let old_memory = memory(&before);
    verify_admission(&mut harness, Ok(()), id);
    let device_revision = harness.store.device_store().unwrap().revision().unwrap();
    let ticket = harness.reserve();
    assert!(server.requests().is_empty());
    assert_eq!(harness.cache_opens(), 0);
    assert_eq!(harness.store.device_store().unwrap().revision().unwrap(), device_revision);
    assert_eq!(harness.conversation(), before);
    let origin = url::Url::parse(&server.origin).unwrap();
    let preparing = tokio::spawn(OPENAI_MEMORY_LOOPBACK.scope(origin,
        service::prepare_ready_ollama_async(ticket.clone(), harness.host.clone(), harness.access.clone(), Arc::default(), None, None)));
    for index in 0..auxiliary {
        while server.requests().len() <= index { server.seen().await; }
        assert_eq!(harness.evidence(&ticket).dispatch, DispatchState::None);
        let expected_memory = if fails { &old_memory } else { &trace[index]["jsonMemory"] };
        assert_eq!(&memory(&harness.conversation()), expected_memory, "HypaV2 memory stays uncommitted during auxiliary requests");
        assert_eq!(harness.messages(), before["message"].as_array().unwrap().clone());
        let usage = if index < 2 { (0, 0) } else { (1, 12) };
        assert_eq!(harness.store.device_store().unwrap().hypa_embedding_usage().unwrap(), usage);
        if index == 2 && stops {
            assert_eq!(service::cancel_generation(&mut harness.store, &ticket).unwrap().phase, Phase::Running);
            assert_eq!(harness.evidence(&ticket).cancel_decision, Some(CancelReason::User));
            assert!(!preparing.is_finished(), "HypaV2 finishes the held query after Stop");
        }
        release.notify_one();
    }
    match prepared(preparing).await.unwrap() {
        ReadyPreparation::Ready(ready) => {
            assert_eq!(phase, Phase::Completed);
            let execution = harness.execute(ready);
            while server.requests().len() < reply_count { server.seen().await; }
            assert_eq!(harness.evidence(&ticket).dispatch, DispatchState::Issued);
            assert_eq!(memory(&harness.conversation()), trace[auxiliary]["jsonMemory"], "HypaV2 memory is durable before the primary reply");
            assert_eq!(harness.messages(), before["message"].as_array().unwrap().clone());
            release.notify_one();
            let execution = finish(execution).await;
            assert_eq!(super::phase(&execution), Phase::Completed);
            assert_labeled_output_row(&harness, &ticket, &execution, observation["output"]["data"].as_str().unwrap(),
                "Ollama Local synthetic-memory-model");
            let output = harness.messages().pop().unwrap();
            for field in ["inputTokens", "outputTokens"] {
                assert_eq!(output["generationInfo"][field], observation["output"][field]);
            }
        }
        ReadyPreparation::Failed { status, error } => {
            assert_eq!(phase, Phase::Failed);
            assert_eq!(status.phase, Phase::Failed);
            assert_eq!(status.preparation_error, Some(PreparationError::MemoryFailed));
            assert!(error == PreparationError::Memory(query_error.to_string()), "HypaV2 surfaces the bounded query failure");
        }
        ReadyPreparation::Existing(status) => {
            assert_eq!(phase, Phase::Cancelled);
            assert_eq!(status.phase, Phase::Cancelled);
            assert!(status.preparation_error.is_none(), "a stopped Send is silent even when its query fails");
        }
    }
    if phase != Phase::Completed {
        assert_eq!(harness.evidence(&ticket).dispatch, DispatchState::None);
        assert_eq!(harness.messages(), before["message"].as_array().unwrap().clone());
    }
    let after = harness.conversation();
    assert_eq!(memory(&after), if fails { old_memory } else { observation["afterReloadStored"].clone() });
    assert_eq!(after["futureConversation"], before["futureConversation"]);
    let mut reopened = PersistentStore::open(harness.directory.path()).unwrap();
    assert_eq!(stored_conversation(&reopened, "conversation"), after);
    assert_eq!(reopened.device_store().unwrap().hypa_embedding_usage().unwrap(), (1, 12));
    assert_eq!(harness.cache_opens(), 2, "only the document cache segments run");
    assert_eq!(service::resolve_owner(&mut reopened, &ticket).unwrap().phase, phase);
    let ReadyPreparation::Existing(duplicate) = harness.prepare(&ticket).await.unwrap() else { panic!("duplicate executes") };
    assert_eq!(duplicate.phase, phase);
    verify_requests(&server.requests(), &trace[..reply_count], &steps[..reply_count], id);
}

async fn compare_additional_text(id: &str) {
    let (cases, expected) = buffered_oracle(
        include_bytes!("../../../tests/fixtures/rust-core/memory/additional-text.cases.json"),
        include_bytes!("../../../tests/fixtures/rust-core/memory/additional-text.expected.json"));
    let entries = cases["cases"].as_array().unwrap();
    let index = entries.iter().position(|entry| entry["id"] == id).unwrap();
    let capture = &expected["cases"][index];
    assert_eq!(capture["id"], id);
    assert!(capture["result"]["embeddingCache"].is_array());
    compare_send(&cases["base"], &entries[index], &capture["result"]).await;
}

#[tokio::test]
async fn additional_text_uses_the_first_four_rows_of_a_complete_send() {
    compare_additional_text("additional-ranked").await;
}

#[tokio::test]
async fn additional_text_windowed_send_uses_only_the_parsed_window() {
    compare_additional_text("additional-window").await;
}

#[tokio::test]
async fn additional_text_keeps_cached_documents_and_fails_before_dispatch_on_query_error() {
    compare_additional_text("additional-query-error").await;
}

fn verify_continue_output(before: &[Value], conversation: &Value, result: &Value,
    status: &crate::native_generation::operation::Status, execution: OwnerExecution) {
    let original = before.last().unwrap();
    let expected = &result["output"];
    assert_eq!(status.follow_up, None);
    assert_eq!(status.continued_message_id.as_deref(), original["chatId"].as_str());
    assert_eq!(memory(conversation), result["afterReloadStored"]);
    let rows = conversation["message"].as_array().unwrap();
    assert_eq!(rows.len(), before.len());
    assert_eq!(expected["historyLength"], rows.len());
    assert_eq!(&rows[..rows.len()-1], &before[..before.len()-1]);
    let output = rows.last().unwrap();
    assert_eq!(output["role"], expected["role"]);
    assert_eq!(output["data"], expected["data"]);
    assert_eq!(execution.output.unwrap().output_hash, risunest_sync_wire::hash(output["data"].as_str().unwrap().as_bytes()));
    if status.streaming {
        assert_eq!(output["chatId"], original["chatId"]);
    } else {
        assert_eq!(output["chatId"], status.message_id);
        assert_eq!(expected["replaced"], output["chatId"] != original["chatId"]);
        assert_eq!(output["generationInfo"]["generationId"], output["chatId"]);
        for field in ["inputTokens", "outputTokens"] {
            assert_eq!(output["generationInfo"][field], expected[field], "{field}");
        }
    }
}

async fn compare_full_continue(base: &Value, entry: &Value, result: &Value) {
    use crate::native_generation::{inputs::SendMode, operation::FollowUp};

    let steps = entry["steps"].as_array().unwrap();
    let server = serve(steps.iter().map(response).collect()).await;
    let mut harness = setup_database(database(base, entry, &server.origin));
    let before = harness.messages();
    harness.intent.mode = SendMode::Continue { used_continue_tokens: 0 };
    let parent = harness.reserve();
    let ready = harness.ready_for(&parent, RegistryLimits::PRODUCTION).await;
    assert_eq!(memory(&harness.conversation()), result["trace"][1]["jsonMemory"]);
    assert_eq!(server.requests().len(), 1, "only the summary precedes the first main request");
    assert_eq!(harness.messages(), before);
    assert_eq!(phase(&finish(harness.execute(ready)).await), Phase::Completed);
    let first = harness.store.generation_status(&parent).unwrap();
    let Some(FollowUp::Continue { used_continue_tokens, .. }) = first.follow_up
        else { panic!("missing automatic Continue after the full-history summary") };
    let prior = before.last().unwrap();
    assert_eq!(first.continued_message_id.as_deref(), prior["chatId"].as_str());
    let interim = harness.messages();
    assert_eq!(interim.len(), before.len());
    assert_eq!(&interim[..interim.len()-1], &before[..before.len()-1]);
    let tail = interim.last().unwrap();
    assert_eq!(tail["chatId"], first.message_id);
    assert_ne!(tail["chatId"], prior["chatId"]);
    assert_eq!(tail["data"], format!("{}{}", prior["data"].as_str().unwrap(), steps[1]["content"].as_str().unwrap()));

    // The child uses the committed summary and continues the parent's replacement row.
    harness.intent.target.expected_revision = harness.store.revision().unwrap();
    harness.intent.mode = SendMode::Continue { used_continue_tokens };
    let (ticket, streaming, ..) = service::reserve_ollama_with_route(&mut harness.store, &harness.intent, Some(&parent)).unwrap();
    assert!(!streaming);
    let ready = harness.ready_for(&ticket, RegistryLimits::PRODUCTION).await;
    assert_eq!(server.requests().len(), 2, "the automatic round must reuse the summary");
    let execution = finish(harness.execute(ready)).await;
    let mut reopened = PersistentStore::open(harness.directory.path()).unwrap();
    let status = service::resolve_owner(&mut reopened, &ticket).unwrap();
    assert_eq!(status.phase, Phase::Completed);
    assert!(!status.streaming);
    let conversation = stored_conversation(&reopened, "conversation");
    assert_eq!(conversation["futureConversation"], base["conversation"]["futureConversation"]);
    verify_continue_output(&interim, &conversation, result, &status, execution);
    verify_wire(&server, entry, result);
}

async fn compare_window_continue(base: &Value, entry: &Value, result: &Value) {
    use crate::native_generation::{inputs::{HistoryWindowRequest, SendMode}, operation::FollowUp};

    let step = &entry["steps"][0];
    let expected = &result["output"];
    let tail = base["messages"].as_array().unwrap().last().unwrap();
    for automatic in [false, true] {
        // Recreate the captured tail through an ordinary streamed parent, then stop its child mid-reply.
        let replies = if automatic {
            vec![
                Reply::Stream(vec![(stream_line(&json!({"message":{"content":tail["data"]},"done":true})), None)]),
                Reply::Stream(vec![
                    (stream_line(&json!({"message":{"content":step["content"]},"done":false})), None),
                    (stream_line(&json!({"message":{"content":"discard"},"done":true})), Some(Arc::new(Notify::new()))),
                ]),
            ]
        } else { vec![response(step)] };
        let server = serve(replies).await;
        let mut db = database(base, entry, &server.origin);
        if automatic {
            db["characters"][0]["chats"][0]["message"].as_array_mut().unwrap().pop();
            db["useStreaming"] = json!(true);
            db["autoContinueMinTokens"] = json!(100);
        }
        let mut harness = setup_database(db);
        harness.intent.history_window = Some(HistoryWindowRequest { multiplier: 1.0 });
        let (parent, used_continue_tokens) = if automatic {
            harness.intent.host = Some(output_host(false));
            let ticket = harness.reserve();
            let ready = harness.ready_for(&ticket, RegistryLimits::PRODUCTION).await;
            assert_eq!(phase(&finish(harness.execute(ready)).await), Phase::Completed);
            let Some(FollowUp::Continue { used_continue_tokens, .. }) = harness.store.generation_status(&ticket).unwrap().follow_up
                else { panic!("missing HypaV3 automatic Continue") };
            (Some(ticket), used_continue_tokens)
        } else { (None, 0) };
        let before = harness.messages();
        let original = before.last().unwrap();
        assert_eq!(original["data"], tail["data"]);
        harness.intent.target.expected_revision = harness.store.revision().unwrap();
        harness.intent.mode = SendMode::Continue { used_continue_tokens };
        let (ticket, streaming, ..) = service::reserve_ollama_with_route(&mut harness.store, &harness.intent, parent.as_ref()).unwrap();
        assert_eq!(streaming, automatic);
        let body: Value = serde_json::from_str(&journal(&harness.store)).unwrap();
        let preparation = &body["journal"]["records"][ticket.sequence.0.to_string()]["preparation"];
        assert_eq!(preparation["window"]["start"], result["windowStart"]);
        let ready = harness.ready_for(&ticket, RegistryLimits::PRODUCTION).await;
        let task = harness.execute(ready);
        if automatic {
            while server.requests().len() < 2 { server.seen().await; }
            let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
            wait_for_live_text(&live, |text| text == expected["data"].as_str().unwrap()).await;
            service::cancel_generation(&mut harness.store, &ticket).unwrap();
        }
        let execution = finish(task).await;
        let mut reopened = PersistentStore::open(harness.directory.path()).unwrap();
        let status = service::resolve_owner(&mut reopened, &ticket).unwrap();
        assert_eq!(status.phase, if automatic { Phase::Cancelled } else { Phase::Completed });
        assert_eq!(status.streaming, automatic);
        let conversation = stored_conversation(&reopened, "conversation");
        assert_eq!(conversation["futureConversation"], base["conversation"]["futureConversation"]);
        verify_continue_output(&before, &conversation, result, &status, execution);
        if automatic {
            let requests = server.requests();
            assert_eq!(requests.len(), 2);
            let mut wire: Value = serde_json::from_str(result["trace"][0]["body"].as_str().unwrap()).unwrap();
            wire["stream"] = json!(true);
            assert_eq!(serde_json::from_slice::<Value>(&requests[1].body).unwrap(), wire);
        } else {
            verify_wire(&server, entry, result);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LocalRun { Cold, Warm, Stop, Retry }

async fn compare_experimental_local(base: &Value, entry: &Value, result: &Value, runs: &[LocalRun]) {
    use crate::native_generation::{host_port::HostExchange, inputs::{HistoryWindowRequest, LocalEmbedding, SendMode},
        owner::HypaProgress::{Similarity, Summary}, preview_tests::embedding_answer};
    use std::time::Duration;
    use LocalRun::*;

    let id = entry["id"].as_str().unwrap();
    let steps = entry["steps"].as_array().unwrap();
    let trace = result["trace"].as_array().unwrap();
    let main = steps.len() - 1;
    let documents = steps.iter().position(|step| step["phase"] == "embedding").unwrap();
    let query = main - 1;
    assert_eq!(trace.len(), steps.len(), "{id}");
    assert_eq!(steps[main]["phase"], "main");
    let mut replies = steps[..documents].iter().map(response).collect::<Vec<_>>();
    replies.extend(runs.iter().filter(|&&run| run != Stop).map(|_| response(&steps[main])));
    let server = serve(replies).await;
    let mut root = database(base, entry, &server.origin);
    if runs.contains(&Warm) {
        // The same pre-reply history in a second chat must reuse both documents and queries.
        let chats = root["characters"][0]["chats"].as_array_mut().unwrap();
        let mut copy = chats[0].clone();
        copy["id"] = json!("warm");
        chats.push(copy);
    }
    let mut harness = setup_database(root);
    let mut host = output_host(false);
    host.local_mini_lm = true;
    harness.intent.host = Some(host);
    if entry["historyLimit"] == true { harness.intent.history_window = Some(HistoryWindowRequest { multiplier: 1.0 }); }
    if entry["continue"] == true { harness.intent.mode = SendMode::Continue { used_continue_tokens: 0 }; }
    let (progress, mut updates) = tokio::sync::mpsc::unbounded_channel();
    harness.host = harness.host.with_hypa_progress(Arc::new(move |event| { let _ = progress.send(event); }));

    for &run in runs {
        let chat = if run == Warm { "warm" } else { "conversation" };
        let before = stored_conversation(&harness.store, chat);
        let prior = before["message"].as_array().unwrap();
        let start = server.requests().len();
        harness.intent.target.conversation_id = chat.into();
        harness.intent.target.expected_revision = harness.store.revision().unwrap();
        harness.intent.target.binding_authority = harness.store.lww_binding_authority().unwrap();
        let (ticket, _, inference, ..) = service::reserve_ollama_with_route(&mut harness.store, &harness.intent, None).unwrap();
        assert_eq!(inference.local_embedding, Some(LocalEmbedding::InterruptOnStop), "{id}");
        if entry["historyLimit"] == true {
            let body: Value = serde_json::from_str(&journal(&harness.store)).unwrap();
            let preparation = &body["journal"]["records"][ticket.sequence.0.to_string()]["preparation"];
            assert_eq!(preparation["window"]["start"], result["windowStart"], "{id}");
        }
        let port = Arc::<HostPort>::default();
        let consumer = uuid::Uuid::new_v4();
        let task = tokio::spawn(service::prepare_ready_ollama_async(ticket.clone(), harness.host.clone(), harness.access.clone(),
            Arc::default(), Some(port.clone()), None));
        let first = match run { Cold | Stop => documents, Retry => query, Warm => main };
        let summaries = if matches!(run, Cold | Stop) { documents } else { 0 };
        for index in first..main {
            let offered = port.exchange(consumer, true, None, None, Duration::from_secs(20)).await.unwrap();
            let HostExchange::Call { id: call, .. } = offered else { panic!("{id} {run:?}: missing embedding at {index}: {offered:?}") };
            assert_eq!(trace[index]["phase"], "embedding");
            let request: Value = serde_json::from_str(trace[index]["body"].as_str().unwrap()).unwrap();
            assert_eq!(serde_json::to_value(&offered).unwrap()["call"],
                json!({"kind":"embed","model":"MiniLM","texts":request["input"]}), "{id} {run:?}");
            if index == first && summaries > 0 { assert_eq!(updates.try_recv().unwrap(), Some(Summary(0))); }
            let queued = query.saturating_sub(index + 1);
            assert_eq!(updates.try_recv().unwrap(), Some(Similarity(queued)), "{id} {run:?}: progress before inference");
            assert!(updates.try_recv().is_err(), "{id}: progress closed during inference");
            assert_eq!(stored_conversation(&harness.store, chat), before, "{id}: pending similarity");
            assert_eq!(server.requests().len(), start + summaries, "{id}: no repeated summary or early dispatch");
            if index == query && run == Stop {
                service::cancel_generation(&mut harness.store, &ticket).unwrap();
                let cancelled = port.exchange(consumer, true, Some(call), None, Duration::from_secs(20)).await.unwrap();
                assert!(matches!(cancelled, HostExchange::Cancelled { id } if id == call), "{id}: release the held query");
                break;
            }
            let answer = embedding_answer(&steps[index]["vectors"]);
            let part = serde_json::from_value(json!({"id":call,"index":0,"last":true,"text":answer.to_string()})).unwrap();
            port.exchange(consumer, true, Some(call), Some(part), Duration::ZERO).await.unwrap();
        }
        let preparation = tokio::select! {
            result = prepared(task) => result.unwrap(),
            extra = port.exchange(consumer, true, None, None, Duration::from_secs(60)) =>
                panic!("{id} {run:?}: unexpected inference after the recorded misses: {extra:?}"),
        };
        if run != Warm { assert_eq!(updates.try_recv().unwrap(), None, "{id} {run:?}: close progress"); }
        assert!(updates.try_recv().is_err(), "{id} {run:?}: extra progress");
        verify_requests(&server.requests()[start..], &trace[..summaries], &steps[..summaries], id);
        if run == Stop {
            assert!(matches!(preparation, ReadyPreparation::Existing(status)
                if status.phase == Phase::Cancelled && status.preparation_error.is_none()), "{id}: Stop during query");
            assert_eq!(harness.evidence(&ticket).dispatch, DispatchState::None);
            assert_eq!(harness.evidence(&ticket).cancel_decision, Some(CancelReason::User));
            let reopened = PersistentStore::open(harness.directory.path()).unwrap();
            let mut expected = before.clone();
            expected["hypaV3Data"] = json!({"summaries":result["afterReloadStored"]["hypaV3Data"]["value"]["summaries"]});
            assert_eq!(stored_conversation(&reopened, chat), expected, "{id}: completed summary survives Stop");
            assert_eq!(reopened.device_store().unwrap().hypa_embedding_usage().unwrap().0, 1, "{id}: only the document was cached");
            continue;
        }
        let ReadyPreparation::Ready(ready) = preparation else { panic!("{id} {run:?}: {preparation:?}") };
        let execution = finish(harness.execute(ready)).await;
        verify_requests(&server.requests()[start + summaries..], &trace[main..], &steps[main..], id);
        let mut reopened = PersistentStore::open(harness.directory.path()).unwrap();
        let status = service::resolve_owner(&mut reopened, &ticket).unwrap();
        assert_eq!(status.phase, Phase::Completed, "{id} {run:?}");
        let after = stored_conversation(&reopened, chat);
        if entry["continue"] == true {
            verify_continue_output(prior, &after, result, &status, execution);
        } else {
            assert_eq!(memory(&after), result["afterReloadStored"], "{id} {run:?}");
            let rows = after["message"].as_array().unwrap();
            assert_eq!(&rows[..rows.len()-1], prior);
            for field in ["role", "data"] { assert_eq!(rows.last().unwrap()[field], result["output"][field], "{id}"); }
            for field in ["inputTokens", "outputTokens"] {
                assert_eq!(rows.last().unwrap()["generationInfo"][field], result["output"][field], "{id}");
            }
        }
        let mut keys = reopened.device_store().unwrap().connection()
            .prepare("SELECT cache_key FROM hypa_embeddings ORDER BY cache_key").unwrap();
        let saved = keys.query_map([], |row| row.get::<_, String>(0)).unwrap().collect::<rusqlite::Result<Vec<_>>>().unwrap();
        assert_eq!(json!(saved), result["embeddingCache"], "{id} {run:?}: shared Hypa cache keys");
    }
}

#[tokio::test]
async fn experimental_hypa_v3_stop_during_search_reuses_the_summary_and_documents_on_retry() {
    let (cases, expected) = buffered_oracle(CASES, CAPTURE);
    let id = "hypav3-experimental-local-after-summary";
    let index = cases["cases"].as_array().unwrap().iter().position(|row| row["id"] == id).unwrap();
    assert_eq!(expected["cases"][index]["id"], id);
    compare_experimental_local(&cases["base"], &cases["cases"][index], &expected["cases"][index]["result"],
        &[LocalRun::Stop, LocalRun::Retry]).await;
}

#[tokio::test]
async fn memory_send_owner_matches_real_typescript_and_refuses_deferred_rows_before_reservation() {
    let (cases, expected) = buffered_oracle(CASES, CAPTURE);
    let entries = cases["cases"].as_array().unwrap();
    let observations = expected["cases"].as_array().unwrap();
    assert_eq!(entries.len(), 33);
    assert_eq!(observations.len(), entries.len());
    assert_eq!(entries.iter().filter(|entry| entry["nativeDecline"].is_null()).count(), 29);
    for (entry, observation) in entries.iter().zip(observations) {
        assert_eq!(entry["id"], observation["id"]);
        if entry["id"] == "hypav3-experimental-local-ranked" {
            compare_experimental_local(&cases["base"], entry, &observation["result"], &[LocalRun::Cold, LocalRun::Warm]).await;
        } else if matches!(entry["id"].as_str(), Some("hypav3-experimental-local-window-continue" | "hypav3-experimental-local-after-summary")) {
            compare_experimental_local(&cases["base"], entry, &observation["result"], &[LocalRun::Cold]).await;
        } else if entry["id"] == "hypav3-full-continue" {
            compare_full_continue(&cases["base"], entry, &observation["result"]).await;
        } else if entry["id"] == "hypav3-window-continue" {
            compare_window_continue(&cases["base"], entry, &observation["result"]).await;
        } else if entry["id"] == "supa-summary-ollama-fallback" {
            assert!(entry["nativeDecline"].is_null());
            compare_send(&cases["base"], entry, &observation["result"]).await;
            // Even an unsupported later target must decline before sending the summary to the first model.
            let mut unsupported = entry.clone();
            unsupported["preset"]["fallbackModels"]["memory"].as_array_mut().unwrap().push(json!("gpt4o"));
            unsupported["root"]["cipherChat"] = json!(true);
            let server = serve(Vec::new()).await;
            let harness = setup_database(database(&cases["base"], &unsupported, &server.origin));
            verify_refusal(&server, harness, "cipherChat", "unsupported second memory fallback");
        } else if entry["id"] == "decline-memory-model-separate" {
            // NovelAI can now be selected for memory. This history stays below the summary threshold.
            compare_send(&cases["base"], entry, &observation["result"]).await;
        } else if let Some(reason) = entry["nativeDecline"].as_str() {
            let server = serve(Vec::new()).await;
            let harness = setup_database(database(&cases["base"], entry, &server.origin));
            verify_refusal(&server, harness, reason, entry["id"].as_str().unwrap());
        } else if entry["id"] == "hanurai-remote-embedding" {
            compare_hanurai_send(&cases["base"], entry, &observation["result"]).await;
        } else if entry["id"] == "decline-memory-card-draws" {
            // A memory card that draws is admitted, and the send draws for itself: with the word TS drew, it matches TS.
            let server = serve(Vec::new()).await;
            let mut harness = setup_database(database(&cases["base"], entry, &server.origin));
            verify_admission(&mut harness, Ok(()), "memory card draws");
            let mut drawn = entry.clone();
            drawn["preset"]["promptTemplate"][1]["innerFormat"] = json!("amber memory: {{slot}}");
            compare_send(&cases["base"], &drawn, &observation["result"]).await;
        } else if entry["id"] == "hypav2-remote-embedding" {
            compare_hypav2_send(&cases["base"], entry, &observation["result"], false, false).await;
        } else {
            assert!(matches!(entry["mode"].as_str(), Some("supa" | "hypav3")));
            compare_send(&cases["base"], entry, &observation["result"]).await;
        }
    }
}

#[tokio::test]
async fn memory_send_plugin_summary_stop_and_stream_failure_never_dispatch_the_main_request() {
    use crate::native_generation::host_port::HostExchange;
    use std::time::Duration;

    let (cases, _) = buffered_oracle(CASES, CAPTURE);
    for (id, stop) in [("hypav3-summary-success", true), ("pp3-supa-provider", false)] {
        let entry = cases["cases"].as_array().unwrap().iter().find(|row| row["id"] == id).unwrap();
        let server = serve(Vec::new()).await;
        let mut db = database(&cases["base"], entry, &server.origin);
        db["botPresets"][0]["subModel"] = json!("pluginmodel:::synthetic");
        let mut harness = setup_database(db);
        let before = harness.messages();
        let mut provider = plugin_capture("provider");
        provider.replacer_before_request = 0;
        provider.replacer_after_request = 0;
        let ticket = reserve_plugins(&mut harness, provider);
        let port = Arc::<HostPort>::default();
        let preparing = preparing_plugins(&harness, &ticket, &port);
        let consumer = uuid::Uuid::new_v4();
        let next = port.exchange(consumer, true, None, None, Duration::from_secs(20)).await.unwrap();
        let HostExchange::Call { id: call_id, .. } = next else { panic!("{id}: {next:?}") };
        let call = &serde_json::to_value(next).unwrap()["call"];
        assert_eq!(call["kind"], "provider", "{id}");
        assert_eq!(call["preparing"], true, "{id}");
        assert_eq!(call["argument"]["mode"], "memory", "{id}");
        let ReadyPreparation::Existing(running) = harness.prepare(&ticket).await.unwrap() else { panic!("summary restarted") };
        assert_eq!(running.phase, Phase::Running);
        let phase = if stop {
            service::cancel_generation(&mut harness.store, &ticket).unwrap();
            let ReadyPreparation::Existing(status) = prepared(preparing).await.unwrap() else { panic!("Stop lost") };
            assert_eq!(status.phase, Phase::Cancelled);
            Phase::Cancelled
        } else {
            let open = json!({"ok":true,"value":{"kind":"open"}});
            let answer = serde_json::from_value(json!({"id":call_id,"index":0,"last":true,"text":open.to_string()})).unwrap();
            port.exchange(consumer, true, Some(call_id), Some(answer), Duration::ZERO).await.unwrap();
            let ReadyPreparation::Failed { status, error } = prepared(preparing).await.unwrap() else { panic!("accepted a streamed summary") };
            assert_eq!(error, PreparationError::Memory("SupaMemory: HTTP: [object ReadableStream]".into()));
            assert_eq!(status.phase, Phase::Failed);
            Phase::Failed
        };
        let ReadyPreparation::Existing(duplicate) = harness.prepare(&ticket).await.unwrap() else { panic!("summary replayed") };
        assert_eq!(duplicate.phase, phase);
        assert_eq!(harness.evidence(&ticket).dispatch, DispatchState::None);
        assert_eq!(harness.messages(), before);
        assert!(server.requests().is_empty());
    }
}

#[tokio::test]
async fn experimental_hypa_v3_refuses_unsupported_settings_before_reservation() {
    let (cases, _) = buffered_oracle(CASES, CAPTURE);
    let entry = cases["cases"].as_array().unwrap().iter().find(|row| row["id"] == "hypav3-experimental-summary-success").unwrap();
    for (field, value, reason) in [
        ("summarizationMaxConcurrent", json!(2), "memory"),
        ("summarizationRequestsPerMinute", json!(0), "memory"),
        ("similarMemoryRatio", json!(0.4), "memory-local-embedding"),
        ("summarizationModel", json!("distilbart"), "memory-local-summary"),
    ] {
        let server = serve(Vec::new()).await;
        let mut root = database(&cases["base"], entry, &server.origin);
        let settings = &mut root["hypaV3Presets"][0]["settings"];
        settings["recentMemoryRatio"] = json!(0.4);
        settings[field] = value;
        verify_refusal(&server, setup_database(root), reason, field);
    }
    for model in ["openai3small", "MiniLM"] {
        let server = serve(Vec::new()).await;
        let mut root = database(&cases["base"], entry, &server.origin);
        root["hypaModel"] = json!(model);
        let settings = &mut root["hypaV3Presets"][0]["settings"];
        settings["recentMemoryRatio"] = json!(0.4);
        settings["similarMemoryRatio"] = json!(0.4);
        if model == "MiniLM" {
            settings["embeddingRequestsPerMinute"] = json!(1);
            settings["embeddingMaxConcurrent"] = json!(2);
        }
        let mut harness = setup_database(root);
        let mut host = output_host(false);
        host.local_mini_lm = true;
        harness.intent.host = Some(host);
        verify_refusal(&server, harness, "memory", model);
    }
}

#[tokio::test]
async fn experimental_hypa_v3_limits_summary_starts_and_keeps_the_successful_prefix() {
    use crate::native_generation::preparation_owner::tests::gate_service_step;
    use tokio::time::{self, Duration};

    let (cases, expected) = buffered_oracle(CASES, CAPTURE);
    let id = "hypav3-experimental-partial-summary";
    let entry = cases["cases"].as_array().unwrap().iter().find(|row| row["id"] == id).unwrap();
    let observation = &expected["cases"].as_array().unwrap().iter().find(|row| row["id"] == id).unwrap()["result"];
    let steps = entry["steps"].as_array().unwrap();
    for cancel in [None, Some(CancelReason::User), Some(CancelReason::Authority)] {
        let release = Arc::new(Notify::new());
        let server = serve(vec![gated(&release, response(&steps[0])), response(&steps[1])]).await;
        let mut root = database(&cases["base"], entry, &server.origin);
        let settings = &mut root["hypaV3Presets"][0]["settings"];
        // Four single-message batches, with the same first two requests as the TS capture.
        settings["queryChatCount"] = json!(4);
        settings["extraSummarizationRatio"] = json!(0.9);
        settings["summarizationRequestsPerMinute"] = json!(1);
        let mut harness = setup_database(root);
        let (page, updates_rx) = tokio::sync::watch::channel(None);
        if cancel == Some(CancelReason::Authority) {
            harness.host.ban_updates = Some((updates_rx, Arc::default()));
        }
        let (progress, mut updates) = tokio::sync::mpsc::unbounded_channel();
        harness.host = harness.host.with_hypa_progress(Arc::new(move |queued| { let _ = progress.send(queued); }));
        let ticket = harness.reserve();
        let started = time::Instant::now();
        let task = harness.preparing(&ticket);
        server.seen().await;
        let (_, control) = preparation_observer(&harness, &ticket);
        let (_gate, resumed, proceed) = gate_service_step(&control, 0, true);
        release.notify_one();
        resumed.await.unwrap();

        // Advance only the inter-request wait on the virtual clock, keeping loopback I/O on real time.
        time::pause();
        proceed.send(()).unwrap();
        assert_eq!(updates.try_recv().unwrap(), Some(owner::HypaProgress::Summary(3)), "three queued summaries after the first start");
        assert!(time::timeout(Duration::from_secs(30), updates.recv()).await.is_err(), "second summary started outside its rate window");
        assert_eq!(server.requests().len(), 1);
        if let Some(reason) = cancel {
            if reason == CancelReason::User {
                assert_eq!(service::cancel_generation(&mut harness.store, &ticket).unwrap().phase, Phase::Running);
            } else {
                drop(page);
            }
            assert_eq!(time::timeout(Duration::from_secs(5), updates.recv()).await.unwrap(), Some(None), "{reason:?} closes the queue during the wait");
        } else {
            assert_eq!(time::timeout(Duration::from_secs(35), updates.recv()).await.unwrap(), Some(Some(owner::HypaProgress::Summary(2))), "second summary starts after one minute");
            assert!(started.elapsed() >= Duration::from_secs(60), "second summary started outside its rate window");
        }
        time::resume();
        let result = prepared(task).await.unwrap();
        if let Some(reason) = cancel {
            assert!(matches!(result, ReadyPreparation::Existing(status) if status.phase == Phase::Cancelled));
            assert_eq!(harness.evidence(&ticket).cancel_decision, Some(reason));
        } else {
            assert!(matches!(result, ReadyPreparation::Failed { status, .. } if status.phase == Phase::Failed));
            assert_eq!(updates.try_recv().unwrap(), None, "failure closes the queue");
        }
        assert!(updates.try_recv().is_err());
        assert_eq!(harness.evidence(&ticket).dispatch, DispatchState::None);
        if cancel == Some(CancelReason::Authority) {
            assert_eq!(memory(&harness.conversation()), observation["before"], "page loss discards the pending prefix");
        } else {
            assert_eq!(memory(&harness.conversation()), observation["afterReloadStored"], "only the successful prefix is durable");
        }
        let count = if cancel.is_some() { 1 } else { 2 };
        verify_requests(&server.requests(), &observation["trace"].as_array().unwrap()[..count], &steps[..count], id);
    }
}

#[tokio::test]
async fn memory_send_hypav3_retains_the_summary_and_documents_on_similarity_failure_or_stop() {
    let (cases, expected) = buffered_oracle(CASES, CAPTURE);
    let id = "hypav3-summary-success";
    let entry = cases["cases"].as_array().unwrap().iter().find(|entry| entry["id"] == id).unwrap();
    let summary_result = &expected["cases"].as_array().unwrap().iter().find(|entry| entry["id"] == id).unwrap()["result"];
    let remote = cases["cases"].as_array().unwrap().iter()
        .find(|entry| entry["id"] == "hypav3-remote-similarity-picks-middle").unwrap();
    let remote_result = &expected["cases"].as_array().unwrap().iter()
        .find(|entry| entry["id"] == remote["id"]).unwrap()["result"];
    let summary_step = &entry["steps"][0];
    let mut documents = remote["steps"][0].clone();
    documents["vectors"] = json!([[1, 0]]);
    let query_failure = json!({"error":"Synthetic HypaV3 query failure."});
    for (stops, short_documents, blank_query) in [
        (false, false, false), (true, false, false), (false, true, false), (false, true, true),
    ] {
        let release = Arc::new(Notify::new());
        let held_query = if stops { Reply::HoldHeaders } else {
            gated(&release, response(&json!({"phase":"embedding", "status":503, "reply":query_failure})))
        };
        let mut summary = (*summary_step).clone();
        let replies = if short_documents {
            // Two distinct chunks, only the first of which the provider returns a vector for.
            summary["content"] = json!("Synthetic summary A.\n\nSynthetic summary B.");
            vec![response(&summary), gated(&release, response(&documents))]
        } else {
            vec![response(&summary), response(&documents), held_query]
        };
        let expected_requests = replies.len();
        let server = serve(replies).await;
        let mut database = database(&cases["base"], entry, &server.origin);
        database["hypaModel"] = remote["root"]["hypaModel"].clone();
        database["hypaCustomSettings"] = remote["root"]["hypaCustomSettings"].clone();
        database["hypaCustomSettings"]["url"] = json!(format!("{}/v1", server.origin));
        if blank_query {
            // Remove the last turn's 25 content tokens while keeping one summary necessary.
            let history = database["characters"][0]["chats"][0]["message"].as_array_mut().unwrap();
            history.last_mut().unwrap()["data"] = json!("");
            database["botPresets"][0]["maxContext"] = json!(255);
        }
        let settings = &mut database["hypaV3Presets"][0]["settings"];
        settings["recentMemoryRatio"] = json!(0);
        settings["similarMemoryRatio"] = json!(1);
        if blank_query {
            settings["queryChatCount"] = json!(1);
            settings["memoryTokensRatio"] = json!(0.22);
        }
        let mut harness = setup_database(database);
        let before = harness.conversation();
        let ticket = harness.reserve();
        assert!(server.requests().is_empty());
        let preparing = harness.preparing(&ticket);
        while server.requests().len() < expected_requests { server.seen().await; }
        let requests = server.requests();
        verify_requests(&requests[..1], &summary_result["trace"].as_array().unwrap()[..1], std::slice::from_ref(summary_step), id);
        let model = remote["root"]["hypaCustomSettings"]["model"].as_str().unwrap();
        assert_eq!(requests[1].path, "/v1/embeddings");
        let chunks = summary["content"].as_str().unwrap().split("\n\n").collect::<Vec<_>>();
        assert_eq!(serde_json::from_slice::<Value>(&requests[1].body).unwrap(), json!({"input":chunks, "model":model}));
        assert_eq!(harness.conversation(), before, "A summary is still provisional during similarity work");
        if !short_documents {
            verify_requests(&requests[2..], &remote_result["trace"].as_array().unwrap()[1..2],
                &remote["steps"].as_array().unwrap()[1..2], id);
            assert_eq!(harness.store.device_store().unwrap().hypa_embedding_usage().unwrap(), (1, 8),
                "completed document cache is already durable");
        }
        assert_eq!(harness.evidence(&ticket).dispatch, DispatchState::None);
        if stops {
            assert_eq!(service::cancel_generation(&mut harness.store, &ticket).unwrap().phase, Phase::Running);
        } else {
            release.notify_one();
        }
        let expected_phase = if stops { Phase::Cancelled } else { Phase::Failed };
        match prepared(preparing).await.unwrap() {
            ReadyPreparation::Existing(status) if stops => {
                assert_eq!(status.phase, expected_phase);
                assert!(status.preparation_error.is_none(), "Stop is silent");
            }
            ReadyPreparation::Failed { status, error } if !stops => {
                assert_eq!(status.phase, expected_phase);
                assert_eq!(status.preparation_error, Some(PreparationError::MemoryFailed));
                let diagnostic = if short_documents { "Embedding response has no vector for a summary chunk".into() }
                    else { query_failure.to_string() };
                assert_eq!(error, PreparationError::Memory(format!("[HypaV3] Similarity search failed: Error: {diagnostic}")));
            }
            other => panic!("unexpected V3 similarity outcome: {other:?}"),
        }
        assert_eq!(server.requests().len(), expected_requests, "No subsequent query or primary may be dispatched");
        assert_eq!(harness.evidence(&ticket).dispatch, DispatchState::None);
        let mut reopened = PersistentStore::open(harness.directory.path()).unwrap();
        let restored = stored_conversation(&reopened, "conversation");
        let mut summaries = summary_result["afterReloadStored"]["hypaV3Data"]["value"]["summaries"].clone();
        summaries[0]["text"] = summary["content"].clone();
        assert_eq!(restored["hypaV3Data"], json!({"summaries":summaries}));
        assert_eq!(restored["lastMemory"], before["lastMemory"]);
        assert_eq!(restored["message"], before["message"]);
        assert_eq!(reopened.device_store().unwrap().hypa_embedding_usage().unwrap(), (1, 8));
        assert_eq!(service::resolve_owner(&mut reopened, &ticket).unwrap().phase, expected_phase);
    }
}

const VOYAGE_KEY: &str = "synthetic-voyage-token";

fn voyage_reply(vectors: &Value) -> Reply {
    let groups = vectors.as_array().unwrap().iter().map(|vector| json!({"data":[{"embedding":vector}]})).collect::<Vec<_>>();
    response(&json!({"phase":"embedding","reply":{"data":groups}}))
}

fn voyage_step(step: &Value) -> Reply {
    if step["phase"] == "embedding" { voyage_reply(&step["vectors"]) } else { response(step) }
}

fn verify_voyage_groups(request: &loopback::Request, model: &str, purpose: &str, groups: &[Value]) {
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/v1/contextualizedembeddings");
    assert!(request.header("authorization") == Some(format!("Bearer {VOYAGE_KEY}").as_str()), "expected the trimmed Voyage credential");
    let body = json!({"model":model,"inputs":groups,"input_type":purpose});
    assert!(request.body == body.to_string().as_bytes(), "expected Voyage {purpose} groups");
}

fn verify_voyage(request: &loopback::Request, model: &str, input: &Value) {
    let (purpose, groups) = match input.as_array() {
        Some(items) => ("document", items.iter().map(|item| json!([item])).collect::<Vec<_>>()),
        None => ("query", vec![json!([input])]),
    };
    verify_voyage_groups(request, model, purpose, &groups);
}

// Replay the ordinary memory oracles with the same vectors, changing only the embedding protocol.
#[tokio::test]
async fn memory_send_voyage_routes_singleton_memory_and_reuses_documents() {
    let (cases, expected) = buffered_oracle(CASES, CAPTURE);
    for (id, saved, model) in [
        ("hanurai-remote-embedding", "voyageContext3", "voyage-context-3"),
        ("hypav2-remote-embedding", "voyageContext4", "voyage-context-4"),
        ("legacy-hypa-ranked-stored-resume", "voyageContext3", "voyage-context-3"),
    ] {
        let entry = cases["cases"].as_array().unwrap().iter().find(|row| row["id"] == id).unwrap();
        let observation = &expected["cases"].as_array().unwrap().iter().find(|row| row["id"] == id).unwrap()["result"];
        let steps = entry["steps"].as_array().unwrap();
        let trace = observation["trace"].as_array().unwrap();
        let hanurai = entry["root"]["hanuraiEnable"] == true;
        let mut replies = steps.iter().map(voyage_step).collect::<Vec<_>>();
        if hanurai { replies.extend(steps[1..].iter().map(voyage_step)); }
        let server = serve(replies).await;
        let mut db = if hanurai { hanurai_database(&cases["base"], entry, &server.origin) }
            else { database(&cases["base"], entry, &server.origin) };
        db["hypaModel"] = json!(saved);
        db["voyageApiKey"] = json!(format!("\u{00a0}{VOYAGE_KEY}\u{feff}"));
        db["supaMemoryKey"] = json!("synthetic-other-token");
        let mut harness = setup_database(db);
        for (chat, offset) in [("conversation", 0), ("warm", 1)] {
            if offset == 1 && !hanurai { break; }
            let start = server.requests().len();
            let ticket = harness.reserve_in(chat);
            let ReadyPreparation::Ready(ready) = prepare_completion(&harness, &ticket, &server).await
                else { panic!("{id}: expected Voyage retrieval"); };
            assert_eq!(phase(&finish(harness.execute(ready)).await), Phase::Completed);
            let requests = server.requests();
            assert_eq!(requests.len() - start, steps.len() - offset);
            for (request, recorded) in requests[start..].iter().zip(&trace[offset..]) {
                let body = recorded["body"].as_str().unwrap();
                if recorded["phase"] == "embedding" {
                    verify_voyage(request, model, &serde_json::from_str::<Value>(body).unwrap()["input"]);
                } else {
                    assert!(request.header("authorization").is_none() && request.body == body.as_bytes(), "{id}: Ollama wire");
                }
            }
            assert_eq!(memory(&stored_conversation(&harness.store, chat)), observation["afterReloadStored"]);
            assert!(!journal(&harness.store).contains(VOYAGE_KEY));
        }
    }
}

#[tokio::test]
async fn memory_send_voyage_rejects_missing_credentials_and_redacts_failures() {
    let (cases, _) = buffered_oracle(CASES, CAPTURE);
    let entries = cases["cases"].as_array().unwrap();
    let mut unused = entries.iter().find(|row| row["id"] == "legacy-hypa-ranked-stored-resume").unwrap().clone();
    unused["preset"]["maxContext"] = cases["base"]["preset"]["maxContext"].clone();
    unused["root"]["hypaModel"] = json!("voyageContext3");
    let idle = serve(vec![response(unused["steps"].as_array().unwrap().last().unwrap())]).await;
    let mut harness = setup_database(database(&cases["base"], &unused, &idle.origin));
    let ticket = harness.reserve();
    let ReadyPreparation::Ready(ready) = prepare_completion(&harness, &ticket, &idle).await
        else { panic!("under-limit memory needs no key") };
    assert!(idle.requests().is_empty() && harness.cache_opens() == 0);
    assert_eq!(phase(&finish(harness.execute(ready)).await), Phase::Completed);

    let entry = entries.iter().find(|row| row["id"] == "hanurai-remote-embedding").unwrap();
    let echo = format!("Bearer {VOYAGE_KEY}");
    for (key, status, body) in [
        (" \t", 503, json!({"error":echo})),
        (VOYAGE_KEY, 503, json!({"error":echo})),
        (VOYAGE_KEY, 200, json!({"data":[{"data":[{"embedding":echo}]}]})),
    ] {
        let server = serve(vec![response(&json!({"phase":"embedding","status":status,"reply":body}))]).await;
        let mut db = hanurai_database(&cases["base"], entry, &server.origin);
        db["hypaModel"] = json!("voyageContext4");
        db["voyageApiKey"] = json!(key);
        db["supaMemoryKey"] = json!("synthetic-other-token");
        let mut harness = setup_database(db);
        let ticket = harness.reserve();
        let ReadyPreparation::Failed { error: PreparationError::Memory(message), status } = prepare_completion(&harness, &ticket, &server).await
            else { panic!("expected a memory failure"); };
        let duplicate = prepare_completion(&harness, &ticket, &server).await;
        assert!(matches!(duplicate, ReadyPreparation::Existing(previous) if previous.phase == Phase::Failed));
        assert_eq!(server.requests().len(), usize::from(!key.trim().is_empty()), "no fallback credential or replay");
        if key.trim().is_empty() { assert!(message.contains("Voyage API Key")); }
        assert_eq!(status.phase, Phase::Failed);
        assert!(!message.contains(VOYAGE_KEY) && !journal(&harness.store).contains(VOYAGE_KEY));
        assert_eq!(harness.evidence(&ticket).dispatch, DispatchState::None);
        assert_eq!(harness.store.device_store().unwrap().hypa_embedding_usage().unwrap(), (0, 0));
    }
}

#[tokio::test]
async fn lua_voyage_http_failure_exposes_a_redacted_error_message() {
    use crate::native_generation::{preparation_owner, trigger_similarity};
    use crate::native_script::lua_thread::HostAnswer;
    let (cases, _) = buffered_oracle(CASES, CAPTURE);
    let server = serve(vec![response(&json!({"phase":"embedding","status":503,"reply":{"error":VOYAGE_KEY}}))]).await;
    let mut db = database(&cases["base"], &json!({}), &server.origin);
    db["hypaModel"] = json!("voyageContext4");
    db["voyageApiKey"] = json!(VOYAGE_KEY);
    let mut harness = setup_database(db);
    let snapshot = harness.store.generation_preparation_snapshot(&harness.intent).unwrap();
    let cache = harness.access.memory_cache().unwrap();
    let operation = preparation_owner::admit(Arc::new(())).unwrap();
    let text = |s: &str| risunest_ir::Text::from_str(s, operation.budget()).unwrap();
    let search = trigger_similarity::lua(&snapshot, text("q"), vec![text("a")], &operation,
        Some(cache), OwnerLimits::production().transport, None);
    let answer = OPENAI_MEMORY_LOOPBACK.scope(url::Url::parse(&server.origin).unwrap(), search).await.unwrap();
    assert_eq!(server.requests().len(), 1);
    let HostAnswer::SimilarityError(message) = answer else { panic!("a Lua catch handler must be able to read error.message") };
    assert_eq!(message.as_unicode(), Some("voyage-http"));
}

#[tokio::test]
async fn memory_send_voyage_trigger_uses_its_own_key() {
    let (cases, _) = buffered_oracle(CASES, CAPTURE);
    let server = serve(vec![voyage_reply(&json!([[1,0],[0,1]])), voyage_reply(&json!([[0,1]])),
        response(&json!({"phase":"main","content":"Synthetic response."}))]).await;
    let mut db = database(&cases["base"], &json!({}), &server.origin);
    db["hypaModel"] = json!("voyageContext4");
    db["voyageApiKey"] = json!(VOYAGE_KEY);
    db["supaMemoryKey"] = json!("synthetic-other-token");
    let character = &mut db["characters"][0];
    character["supaMemory"] = json!(false);
    character["lowLevelAccess"] = json!(true);
    character["triggerscript"] = json!([{"comment":"","type":"start","conditions":[],"effect":[{"type":"v2CheckSimilarity",
        "source":"q","sourceType":"value","value":"a§b","valueType":"value","outputVar":"sim","indent":0}]}]);
    let mut harness = setup_database(db);
    let ticket = harness.reserve();
    let result = prepare_completion(&harness, &ticket, &server).await;
    assert_eq!(server.requests().len(), 2, "trigger must receive its Voyage credential");
    let ReadyPreparation::Ready(ready) = result else { panic!("expected the ranked trigger output") };
    assert_eq!(phase(&finish(harness.execute(ready)).await), Phase::Completed);
    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    verify_voyage(&requests[0], "voyage-context-4", &json!(["a","b"]));
    verify_voyage(&requests[1], "voyage-context-4", &json!("q"));
    assert_eq!(harness.conversation()["scriptstate"]["$sim"], "b§a");
}

#[tokio::test]
async fn memory_send_voyage_v3_groups_summary_chunks_and_reuses_documents() {
    let (cases, expected) = buffered_oracle(CASES, CAPTURE);
    let id = "hypav3-remote-similarity-picks-middle";
    let entry = cases["cases"].as_array().unwrap().iter().find(|row| row["id"] == id).unwrap();
    let observation = &expected["cases"].as_array().unwrap().iter().find(|row| row["id"] == id).unwrap()["result"];
    let steps = entry["steps"].as_array().unwrap();
    let trace = observation["trace"].as_array().unwrap();
    // Each summary splits into three chunks. The shared middle sentence gets a different vector per context.
    let groups = entry["conversation"]["hypaV3Data"]["summaries"].as_array().unwrap().iter()
        .map(|summary| json!(summary["text"].as_str().unwrap().split(". ").collect::<Vec<_>>())).collect::<Vec<_>>();
    let data = steps[0]["vectors"].as_array().unwrap().iter()
        .map(|vector| json!({"data":[{"embedding":vector},{"embedding":vector},{"embedding":vector}]})).collect::<Vec<_>>();
    let mut replies = vec![response(&json!({"phase":"embedding","reply":{"data":data}}))];
    for _ in 0..2 { replies.extend(steps[1..].iter().map(voyage_step)); }
    let server = serve(replies).await;
    let mut db = hanurai_database(&cases["base"], entry, &server.origin);
    db["hypaModel"] = json!("voyageContext3");
    db["voyageApiKey"] = json!(VOYAGE_KEY);
    db["hypaV3Presets"][0]["settings"]["summaryChunkSeparator"] = json!(r"\.\s+");
    let mut harness = setup_database(db);
    verify_admission(&mut harness, Ok(()), id);
    for chat in ["conversation", "warm"] {
        let start = server.requests().len();
        let ticket = harness.reserve_in(chat);
        let ReadyPreparation::Ready(ready) = prepare_completion(&harness, &ticket, &server).await
            else { panic!("expected grouped Voyage retrieval"); };
        assert_eq!(phase(&finish(harness.execute(ready)).await), Phase::Completed);
        let requests = server.requests();
        let mut sent = requests[start..].iter();
        if chat == "conversation" {
            verify_voyage_groups(sent.next().expect("documents"), "voyage-context-3", "document", &groups);
        }
        let main = steps.len() - 1;
        for recorded in &trace[1..main] {
            let body: Value = serde_json::from_str(recorded["body"].as_str().unwrap()).unwrap();
            verify_voyage(sent.next().expect("query"), "voyage-context-3", &body["input"]);
        }
        verify_requests(sent.as_slice(), &trace[main..], &steps[main..], id);
        assert_eq!(memory(&stored_conversation(&harness.store, chat)), observation["afterReloadStored"]);
        assert_eq!(harness.store.device_store().unwrap().hypa_embedding_usage().unwrap(), (9, 72));
        assert!(!journal(&harness.store).contains(VOYAGE_KEY));
    }
}

#[tokio::test]
async fn memory_send_voyage_v3_needs_no_key_without_ranking() {
    let (cases, expected) = buffered_oracle(CASES, CAPTURE);
    let entries = cases["cases"].as_array().unwrap();
    let id = "hypav3-similarity-off-random-fill";
    let mut unranked = entries.iter().find(|row| row["id"] == id).unwrap().clone();
    unranked["root"]["hypaModel"] = json!("voyageContext4");
    let recorded = expected["cases"].as_array().unwrap().iter().find(|row| row["id"] == id).unwrap();
    compare_send(&cases["base"], &unranked, &recorded["result"]).await;
}

#[tokio::test]
async fn memory_send_hypav2_keeps_completed_cache_writes_during_stop_and_query_failure() {
    let (cases, expected) = buffered_oracle(CASES, CAPTURE);
    let id = "hypav2-remote-embedding";
    let entry = cases["cases"].as_array().unwrap().iter().find(|entry| entry["id"] == id).unwrap();
    let observation = &expected["cases"].as_array().unwrap().iter().find(|entry| entry["id"] == id).unwrap()["result"];
    for (fails, stops) in [(false, true), (true, false), (true, true)] {
        compare_hypav2_send(&cases["base"], entry, observation, fails, stops).await;
    }
}

#[tokio::test]
async fn memory_send_hypav2_uses_legacy_completions_then_remote_embeddings() {
    let (cases, expected) = buffered_oracle(CASES, CAPTURE);
    let id = "hypav2-remote-embedding";
    let mut entry = cases["cases"].as_array().unwrap().iter().find(|entry| entry["id"] == id).unwrap().clone();
    let mut observation = expected["cases"].as_array().unwrap().iter().find(|entry| entry["id"] == id).unwrap()["result"].clone();
    let summary: Value = serde_json::from_str(observation["trace"][0]["body"].as_str().unwrap()).unwrap();
    let text = summary["messages"][0]["content"].as_str().unwrap();
    let instruction = summary["messages"][1]["content"].as_str().unwrap();
    let body = json!({
        "model":"gpt-3.5-turbo-instruct", "prompt":format!("{text}\n\n{instruction}\n\nOutput:"),
        "max_tokens":600, "temperature":0
    });
    entry["root"]["supaModelType"] = json!("instruct35");
    entry["steps"][0] = json!({"phase":"completions", "reply":{"choices":[{"text":entry["steps"][0]["content"]}]}});
    let headers = observation["trace"][1]["headers"].clone();
    let trace = &mut observation["trace"][0];
    trace["phase"] = json!("completions");
    trace["url"] = json!("https://api.openai.com/v1/completions");
    trace["headers"] = headers;
    trace["body"] = json!(body.to_string());
    compare_hypav2_send(&cases["base"], &entry, &observation, false, false).await;
}

// HypaV2 without documents queries the recent chats without summarizing. The summary policy is checked all the same,
// so a local summarizer or an unsupported memory fallback refuses the send before reservation.
#[tokio::test]
async fn memory_send_hypav2_with_no_documents_queries_without_summarizing_or_a_cache() {
    let (cases, expected) = buffered_oracle(CASES, CAPTURE);
    let id = "hypav2-remote-embedding";
    let mut entry = cases["cases"].as_array().unwrap().iter().find(|entry| entry["id"] == id).unwrap().clone();
    let observation = &expected["cases"].as_array().unwrap().iter().find(|entry| entry["id"] == id).unwrap()["result"];
    entry["preset"]["maxContext"] = cases["base"]["preset"]["maxContext"].clone();
    entry["preset"]["fallbackModels"] = cases["base"]["preset"]["fallbackModels"].clone();
    let refuse = serve(Vec::new()).await;
    let mut local = entry.clone();
    local["root"]["supaModelType"] = json!("distilbart");
    verify_refusal(&refuse, setup_database(database(&cases["base"], &local, &refuse.origin)), "memory-local-summary", id);
    let mut fallback = entry.clone();
    fallback["preset"]["fallbackModels"]["memory"] = json!(["gpt4o"]);
    fallback["root"]["cipherChat"] = json!(true);
    verify_refusal(&refuse, setup_database(database(&cases["base"], &fallback, &refuse.origin)), "cipherChat", id);
    let steps = &entry["steps"].as_array().unwrap()[2..];
    let server = serve(steps.iter().map(response).collect()).await;
    let mut harness = setup_database(database(&cases["base"], &entry, &server.origin));
    let before = harness.conversation();
    verify_admission(&mut harness, Ok(()), id);
    let ticket = harness.reserve();
    let origin = url::Url::parse(&server.origin).unwrap();
    let ReadyPreparation::Ready(ready) = OPENAI_MEMORY_LOOPBACK.scope(origin, harness.prepare(&ticket)).await.unwrap()
        else { panic!("HypaV2 only needs the configured embedding provider"); };
    verify_requests(&server.requests(), &observation["trace"].as_array().unwrap()[2..5], &steps[..3], id);
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Completed);
    assert_labeled_output_row(&harness, &ticket, &execution, observation["output"]["data"].as_str().unwrap(),
        "Ollama Local synthetic-memory-model");
    let requests = server.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[3].path, "/api/chat");
    let after = harness.conversation();
    assert_eq!(after["hypaV2Data"], json!({"lastMainChunkID":0,"chunks":[],"mainChunks":[]}));
    assert_eq!(after["lastMemory"], before["lastMemory"]);
    assert_eq!(harness.cache_opens(), 0);
    assert_eq!(harness.store.device_store().unwrap().hypa_embedding_usage().unwrap(), (0, 0));
}

#[tokio::test]
async fn memory_send_hanurai_keeps_the_document_cache_when_a_query_fails_or_send_is_stopped() {
    let (cases, expected) = buffered_oracle(CASES, CAPTURE);
    let id = "hanurai-remote-embedding";
    let entry = cases["cases"].as_array().unwrap().iter().find(|entry| entry["id"] == id).unwrap();
    let observation = &expected["cases"].as_array().unwrap().iter().find(|entry| entry["id"] == id).unwrap()["result"];
    let steps = entry["steps"].as_array().unwrap();
    let trace = observation["trace"].as_array().unwrap();
    let key = entry["root"]["hypaCustomSettings"]["key"].as_str().unwrap();
    let query_failure = json!({"error":format!("Synthetic Hanurai query failure. {key}")});
    for stops in [false, true] {
        let release = Arc::new(Notify::new());
        let first_query = if stops { response(&steps[1]) } else {
            response(&json!({"phase":"embedding", "status":503, "reply":query_failure}))
        };
        let mut replies = vec![response(&steps[0]), gated(&release, first_query)];
        if stops { replies.extend(steps[2..4].iter().map(response)); }
        let server = serve(replies).await;
        let mut database = hanurai_database(&cases["base"], entry, &server.origin);
        if !stops { database["hypaCustomSettings"]["key"] = json!(format!("\u{00a0}{key}\u{feff}")); }
        let mut harness = setup_database(database);
        let before = harness.conversation();
        let ticket = harness.reserve();
        assert_eq!(harness.cache_opens(), 0);
        let preparing = harness.preparing(&ticket);
        while server.requests().len() < 2 { server.seen().await; }
        let cache = harness.store.device_store().unwrap();
        let device_revision = cache.revision().unwrap();
        assert_eq!(cache.hypa_embedding_usage().unwrap(), (6, 72));
        assert_eq!(harness.cache_opens(), 2);
        if stops {
            assert_eq!(service::cancel_generation(&mut harness.store, &ticket).unwrap().phase, Phase::Running);
            assert_eq!(harness.evidence(&ticket).cancel_decision, Some(CancelReason::User));
            assert!(!preparing.is_finished(), "Hanurai finishes its queries after user Stop");
        }
        release.notify_one();
        let result = prepared(preparing).await.unwrap();
        let (expected_phase, request_count) = if stops {
            let ReadyPreparation::Existing(status) = result else { panic!("Hanurai must settle the recorded Stop") };
            assert_eq!(status.phase, Phase::Cancelled);
            (Phase::Cancelled, 4)
        } else {
            let ReadyPreparation::Failed { status, error } = result else { panic!("Hanurai must report the query failure") };
            assert_eq!(status.phase, Phase::Failed);
            assert_eq!(status.preparation_error, Some(PreparationError::MemoryFailed));
            assert!(error == PreparationError::Memory(json!({"error":"Synthetic Hanurai query failure. [redacted]"}).to_string()),
                "Hanurai reports a useful query error with its credential redacted");
            (Phase::Failed, 2)
        };
        assert_eq!(harness.evidence(&ticket).dispatch, DispatchState::None);
        assert_eq!(harness.cache_opens(), 2, "queries neither read nor write device entries");
        let mut reopened = PersistentStore::open(harness.directory.path()).unwrap();
        if !stops { assert!(!journal(&reopened).contains(key), "The wire credential never enters the Send journal"); }
        assert_eq!(reopened.device_store().unwrap().revision().unwrap(), device_revision);
        assert_eq!(reopened.device_store().unwrap().hypa_embedding_usage().unwrap(), (6, 72));
        assert_eq!(stored_conversation(&reopened, "conversation"), before);
        assert_eq!(service::resolve_owner(&mut reopened, &ticket).unwrap().phase, expected_phase);
        let ReadyPreparation::Existing(duplicate) = harness.prepare(&ticket).await.unwrap() else { panic!("duplicate executes") };
        assert_eq!(duplicate.phase, expected_phase);
        verify_requests(&server.requests(), &trace[..request_count], &steps[..request_count], id);
    }
}

#[tokio::test]
async fn memory_send_hanurai_uses_the_captured_context_limit_message() {
    const LABEL: &str = "에러: 요청에 필요한 최소 토큰이 최대 토큰보다 큽니다.";
    const RESERVE: u64 = 5000;
    let (cases, expected) = buffered_oracle(CASES, CAPTURE);
    let id = "hanurai-remote-embedding";
    let entry = cases["cases"].as_array().unwrap().iter().find(|entry| entry["id"] == id).unwrap();
    let observation = &expected["cases"].as_array().unwrap().iter().find(|entry| entry["id"] == id).unwrap()["result"];
    let steps = &entry["steps"].as_array().unwrap()[..4];
    let server = serve(steps.iter().map(response).collect()).await;
    let mut database = hanurai_database(&cases["base"], entry, &server.origin);
    database["hanuraiTokens"] = json!(RESERVE);
    let mut harness = setup_database(database);
    let mut host = serde_json::to_value(output_host(false)).unwrap();
    host["hanuraiContextLimitError"] = json!(LABEL);
    harness.intent.host = Some(serde_json::from_value(host).unwrap());
    let before = harness.conversation();
    let ticket = harness.reserve();
    let ReadyPreparation::Failed { status, error: PreparationError::Memory(message) } =
        prepared(harness.preparing(&ticket)).await.unwrap() else { panic!("Hanurai cannot fit the configured reserve") };
    let required = message.strip_prefix(&format!("{LABEL}\n\nRequired Tokens: ")).unwrap().parse::<u64>().unwrap();
    assert!(required >= RESERVE);
    assert_eq!(status.phase, Phase::Failed);
    assert_eq!(status.preparation_error, Some(PreparationError::MemoryFailed));
    assert_eq!(harness.evidence(&ticket).dispatch, DispatchState::None);
    assert_eq!(harness.conversation(), before);
    assert_eq!(harness.store.device_store().unwrap().hypa_embedding_usage().unwrap(), (6, 72));
    verify_requests(&server.requests(), &observation["trace"].as_array().unwrap()[..4], steps, id);
}

#[tokio::test]
async fn memory_send_keeps_partial_hypa_v3_after_a_non_text_summary_reply() {
    let (cases, expected) = buffered_oracle(CASES, CAPTURE);
    let id = "hypav3-partial-summary-retained";
    let mut entry = cases["cases"].as_array().unwrap().iter().find(|entry| entry["id"] == id).unwrap().clone();
    let mut observation = expected["cases"].as_array().unwrap().iter().find(|entry| entry["id"] == id).unwrap()["result"].clone();
    entry["id"] = json!("hypav3-partial-summary-after-non-text-response");
    entry["steps"][1] = json!({"phase":"summary", "content":[1,null]});
    // Native rejects the malformed reply with a fixed diagnostic and keeps the earlier summary.
    observation["alerts"][0] = json!("[HypaV3] Summarization failed: Error: Invalid Ollama summary response (message.content must be text)");
    compare_send(&cases["base"], &entry, &observation).await;
}

#[tokio::test]
async fn memory_send_hypa_v3_accepts_fractional_counts_and_counts_below_their_minimum() {
    let (cases, expected) = buffered_oracle(CASES, CAPTURE);
    // 3.5 summarizes the same four messages and keeps the same three as the captured settings.
    for (id, batch, query) in [("hypav3-summary-success", 3.5, 3.5), ("hypav3-under-limit", 0.0, -1.0)] {
        let mut entry = cases["cases"].as_array().unwrap().iter().find(|entry| entry["id"] == id).unwrap().clone();
        let observation = &expected["cases"].as_array().unwrap().iter().find(|entry| entry["id"] == id).unwrap()["result"];
        let settings = &mut entry["root"]["hypaV3Presets"][0]["settings"];
        settings["maxChatsPerSummary"] = json!(batch);
        settings["queryChatCount"] = json!(query);
        compare_send(&cases["base"], &entry, observation).await;
    }
}

#[tokio::test]
async fn memory_send_uses_the_separate_echo_summary_before_primary_dispatch() {
    let (cases, expected) = buffered_oracle(CASES, CAPTURE);
    let id = "supa-summary-success";
    let entry = cases["cases"].as_array().unwrap().iter().find(|entry| entry["id"] == id).unwrap();
    let observation = &expected["cases"].as_array().unwrap().iter().find(|entry| entry["id"] == id).unwrap()["result"];
    let server = serve(vec![response(&entry["steps"][1])]).await;
    let mut settings = database(&cases["base"], entry, &server.origin);
    settings["botPresets"][0]["seperateModelsForAxModels"] = json!(true);
    settings["botPresets"][0]["seperateModels"] = json!({"memory":"echo_model","emotion":"","translate":"","otherAx":""});
    settings["echoMessage"] = entry["steps"][0]["content"].clone();
    settings["echoDelay"] = json!(0);
    let mut harness = setup_database(settings);
    verify_admission(&mut harness, Ok(()), "separate Echo summary");
    let ticket = harness.reserve();
    let ReadyPreparation::Ready(ready) = harness.prepare(&ticket).await.unwrap()
        else { panic!("Echo summary failed") };
    assert!(server.requests().is_empty(), "Echo does not contact the primary provider");
    assert_eq!(memory(&harness.conversation()), observation["trace"][1]["jsonMemory"]);
    let execution = finish(harness.execute(ready)).await;
    assert_labeled_output_row(&harness, &ticket, &execution, observation["output"]["data"].as_str().unwrap(),
        "Ollama Local synthetic-memory-model");
    verify_requests(&server.requests(), &observation["trace"].as_array().unwrap()[1..], &entry["steps"].as_array().unwrap()[1..], id);
    let reopened = PersistentStore::open(harness.directory.path()).unwrap();
    let restored = reopened.read_conversation("character", "conversation", None).unwrap().unwrap().value;
    assert_eq!(memory(&restored), observation["afterReloadStored"]);
}

#[tokio::test]
async fn memory_send_crossing_the_summary_threshold_refuses_unused_unsupported_services() {
    let (cases, _) = buffered_oracle(CASES, CAPTURE);
    for (id, reason) in [("decline-memory-model-separate", "cipherChat"),
        ("decline-local-summary-distilbart", "memory-local-summary"), ("decline-local-summary-hypav3", "memory-local-summary")] {
        let mut entry = cases["cases"].as_array().unwrap().iter().find(|entry| entry["id"] == id).unwrap().clone();
        entry["preset"]["maxContext"] = json!(280);
        if id == "decline-memory-model-separate" {
            entry["preset"]["seperateModels"]["memory"] = json!("gpt4o");
            entry["root"]["cipherChat"] = json!(true);
        }
        let server = serve(Vec::new()).await;
        let harness = setup_database(database(&cases["base"], &entry, &server.origin));
        verify_refusal(&server, harness, reason, id);
    }
}

#[tokio::test]
async fn memory_send_lost_variables_reply_resolves_the_same_summary_without_redispatch() {
    let (cases, expected) = buffered_oracle(CASES, CAPTURE);
    let id = "supa-summary-success";
    let entry = cases["cases"].as_array().unwrap().iter().find(|entry| entry["id"] == id).unwrap();
    let observation = &expected["cases"].as_array().unwrap().iter().find(|entry| entry["id"] == id).unwrap()["result"];
    let server = serve(vec![response(&entry["steps"][0])]).await;
    let mut harness = setup_database(database(&cases["base"], entry, &server.origin));
    let ticket = harness.reserve();
    // Reserve, begin and normalize as usual, then lose the Variables reply after the store commits.
    harness.faults(vec![None, None, Some(Fault::LoseReply)]);
    assert!(prepared(harness.preparing(&ticket)).await.is_err());
    assert!(harness.evidence(&ticket).status.pending_commit);
    assert_eq!(harness.messages().len(), harness.message_count);
    let revision = harness.store.revision().unwrap();
    let receipts = stored_effect_receipts(&harness);
    assert_eq!(service::resolve_owner(&mut harness.store, &ticket).unwrap().phase, Phase::Interrupted);
    assert_eq!(memory(&harness.conversation()), observation["afterReloadStored"]);
    let ReadyPreparation::Existing(duplicate) = harness.prepare(&ticket).await.unwrap() else { panic!("duplicate must not summarize") };
    assert_eq!(duplicate.phase, Phase::Interrupted);
    assert_eq!(harness.store.revision().unwrap(), revision);
    assert_eq!(stored_effect_receipts(&harness), receipts);
    assert_eq!(server.requests().len(), 1);
    assert_eq!(server.requests()[0].body, observation["trace"][0]["body"].as_str().unwrap().as_bytes());
}

#[tokio::test]
async fn memory_send_legacy_hypa_qualifies_its_summary_always_and_retrieval_only_when_needed() {
    let (cases, _) = buffered_oracle(CASES, CAPTURE);
    let id = "legacy-hypa-ranked-stored-resume";
    let mut entry = cases["cases"].as_array().unwrap().iter().find(|entry| entry["id"] == id).unwrap().clone();
    let refuse = serve(Vec::new()).await;
    let mut remote = database(&cases["base"], &entry, &refuse.origin);
    remote["hypaCustomSettings"]["url"] = json!(format!("{}/v1", refuse.origin));
    // Without the renderer the run fails only when it reaches ranking, before any request.
    let mut local = remote.clone();
    local["hypaModel"] = json!("MiniLM");
    verify_run_failure(&refuse, setup_database(local), "memory-local-embedding", id).await;
    let mut unsupported_summary = remote.clone();
    unsupported_summary["botPresets"][0]["subModel"] = json!("gpt4o");
    unsupported_summary["cipherChat"] = json!(true);
    verify_refusal(&refuse, setup_database(unsupported_summary), "cipherChat", id);
    let mut hooks = setup_database(remote);
    let stamp = i64::try_from(now_millis()).unwrap();
    let mut host = HostCapture::new(vec![(stamp - 400 * 86_400_000, 0)], stamp + 86_400_000);
    host.plugins = Some(crate::native_generation::cbs::PluginCapture {
        settled: true, replacer_after_request: 1, ..Default::default()
    });
    hooks.intent.host = Some(host);
    let snapshot = hooks.store.generation_preparation_snapshot(&hooks.intent).unwrap();
    assert!(admit_ollama(&snapshot).unwrap().page_calls, "{id}");

    entry["preset"]["maxContext"] = cases["base"]["preset"]["maxContext"].clone();
    entry["root"]["hypaModel"] = json!("MiniLM");
    // Under the limit the send neither summarizes nor retrieves: the embedding model goes unchecked, the summary model
    // does not.
    let mut under_limit_summary = entry.clone();
    under_limit_summary["preset"]["subModel"] = json!("gpt4o");
    under_limit_summary["root"]["cipherChat"] = json!(true);
    verify_refusal(&refuse, setup_database(database(&cases["base"], &under_limit_summary, &refuse.origin)), "cipherChat", id);
    let mut renderer = HostCapture::new(vec![(stamp - 400 * 86_400_000, 0)], stamp + 86_400_000);
    renderer.local_mini_lm = true;
    for host in [None, Some(renderer)] {
        verify_legacy_hypa_under_limit(&cases["base"], &entry, host).await;
    }
}

#[tokio::test]
async fn memory_send_reports_a_saved_record_it_cannot_read_and_keeps_it() {
    let (cases, _) = buffered_oracle(CASES, CAPTURE);
    let entry = cases["cases"].as_array().unwrap().iter().find(|entry| entry["id"] == "legacy-hypa-ranked-stored-resume").unwrap();
    let server = serve(Vec::new()).await;
    let mut root = database(&cases["base"], entry, &server.origin);
    root["characters"][0]["chats"][0]["supaMemoryData"] = json!("hypa:\n[{");
    let mut harness = setup_database(root);
    let ticket = harness.reserve();
    let ReadyPreparation::Failed { error, status } = harness.prepare(&ticket).await.unwrap() else { panic!("the record cannot be read") };
    assert_eq!(error, PreparationError::Memory("The saved memory of this chat could not be read.".into()));
    assert_eq!((status.phase, status.preparation_error), (Phase::Failed, Some(PreparationError::MemoryFailed)));
    assert_eq!(harness.conversation()["supaMemoryData"], "hypa:\n[{");
    assert!(server.requests().is_empty());
}

async fn verify_legacy_hypa_under_limit(base: &Value, entry: &Value, host: Option<HostCapture>) {
    use crate::native_generation::inputs::LocalEmbedding;
    let main = entry["steps"].as_array().unwrap().last().unwrap();
    let server = serve(vec![response(main)]).await;
    let mut harness = setup_database(database(base, entry, &server.origin));
    harness.intent.host = host;
    let before = harness.conversation();
    let snapshot = harness.store.generation_preparation_snapshot(&harness.intent).unwrap();
    assert_eq!(admit_ollama(&snapshot).unwrap().local_embedding, harness.intent.host.as_ref().map(|_| LocalEmbedding::FinishOnStop),
        "under-limit MiniLM remains available when the page offers it");
    let device_revision = harness.store.device_store().unwrap().revision().unwrap();
    let ticket = harness.reserve();
    let ReadyPreparation::Ready(ready) = harness.prepare(&ticket).await.unwrap() else { panic!("under-limit Send is ready") };
    assert!(server.requests().is_empty(), "unused memory providers never receive a request");
    assert_eq!(harness.cache_opens(), 0);
    assert_eq!(harness.store.device_store().unwrap().revision().unwrap(), device_revision);
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Completed);
    assert_eq!(memory(&harness.conversation()), memory(&before));
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/api/chat");
    let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert!(!body["messages"].as_array().unwrap().iter().any(|message|
        message["content"].as_str().is_some_and(|content| content.contains("<Previous Conversation>"))),
        "under-limit Send leaves the saved Hypa records out of the prompt");
}

#[tokio::test]
async fn memory_send_legacy_hypa_keeps_documents_and_honors_stop_when_a_query_fails() {
    let (cases, expected) = buffered_oracle(CASES, CAPTURE);
    let id = "legacy-hypa-ranked-stored-resume";
    let entry = cases["cases"].as_array().unwrap().iter().find(|entry| entry["id"] == id).unwrap();
    let result = &expected["cases"].as_array().unwrap().iter().find(|entry| entry["id"] == id).unwrap()["result"];
    let steps = &entry["steps"].as_array().unwrap()[..2];
    let trace = &result["trace"].as_array().unwrap()[..2];
    let query_error = json!({"error":"Synthetic legacy Hypa query failure."});
    for stops in [false, true] {
        let release = Arc::new(Notify::new());
        let server = serve(vec![response(&steps[0]), gated(&release,
            response(&json!({"phase":"embedding", "status":503, "reply":query_error})))])
            .await;
        let mut database = database(&cases["base"], entry, &server.origin);
        database["hypaCustomSettings"]["url"] = json!(format!("{}/v1", server.origin));
        let mut harness = setup_database(database);
        let before = harness.conversation();
        let ticket = harness.reserve();
        let preparing = harness.preparing(&ticket);
        while server.requests().len() < steps.len() { server.seen().await; }
        assert_eq!(harness.store.device_store().unwrap().hypa_embedding_usage().unwrap(), (4, 32));
        assert_eq!(harness.conversation(), before);
        assert_eq!(harness.evidence(&ticket).dispatch, DispatchState::None);
        if stops {
            assert_eq!(service::cancel_generation(&mut harness.store, &ticket).unwrap().phase, Phase::Running);
            assert_eq!(harness.evidence(&ticket).cancel_decision, Some(CancelReason::User));
            assert!(!preparing.is_finished(), "Legacy Hypa waits for the held query after Stop");
        }
        release.notify_one();
        let expected_phase = if stops { Phase::Cancelled } else { Phase::Failed };
        match prepared(preparing).await.unwrap() {
            ReadyPreparation::Existing(status) if stops => {
                assert_eq!(status.phase, expected_phase);
                assert!(status.preparation_error.is_none(), "Stop suppresses the thrown embedding error");
            }
            ReadyPreparation::Failed { status, error } if !stops => {
                assert_eq!(status.phase, expected_phase);
                assert_eq!(status.preparation_error, Some(PreparationError::MemoryFailed));
                assert_eq!(error, PreparationError::Memory(query_error.to_string()));
            }
            other => panic!("unexpected legacy Hypa query outcome: {other:?}"),
        }
        assert_eq!(harness.evidence(&ticket).dispatch, DispatchState::None);
        let mut reopened = PersistentStore::open(harness.directory.path()).unwrap();
        assert_eq!(stored_conversation(&reopened, "conversation"), before);
        assert_eq!(reopened.device_store().unwrap().hypa_embedding_usage().unwrap(), (4, 32));
        assert_eq!(service::resolve_owner(&mut reopened, &ticket).unwrap().phase, expected_phase);
        verify_requests(&server.requests(), trace, steps, id);
    }
}

#[tokio::test]
async fn memory_send_hypav3_defers_the_summary_schema_only_with_complete_history() {
    use crate::native_generation::inputs::{HistoryWindowRequest, SendMode};

    let (cases, expected) = buffered_oracle(CASES, CAPTURE);
    let id = "hypav3-under-limit";
    let mut entry = cases["cases"].as_array().unwrap().iter().find(|row| row["id"] == id).unwrap().clone();
    let observation = &expected["cases"].as_array().unwrap().iter().find(|row| row["id"] == id).unwrap()["result"];
    let server = serve(Vec::new()).await;
    // The rendered line has no type. Below the threshold only the Ollama primary should run.
    entry["preset"] = json!({"subModel":"reverse_proxy","customAPIFormat":0,"customProxyRequestModel":"synthetic-summary",
        "forceReplaceUrl":format!("{}/v1/chat/completions", server.origin),"jsonSchemaEnabled":true,
        "jsonSchema":"interface Summary {\n    {{char}}\n}"});
    compare_send(&cases["base"], &entry, observation).await;
    assert!(server.requests().is_empty());

    entry["preset"]["maxContext"] = json!(160);
    entry["preset"]["jsonSchema"] = json!("interface Summary {\n    answer: string; // {{char}}\n}");
    for mode in [SendMode::Ordinary, SendMode::Continue { used_continue_tokens: 0 }] {
        let mut harness = setup_database(database(&cases["base"], &entry, &server.origin));
        harness.intent.mode = mode;
        verify_admission(&mut harness, Ok(()), &format!("HypaV3 complete history {mode:?}"));
        harness.intent.history_window = Some(HistoryWindowRequest { multiplier: 1.0 });
        verify_reservation_refusal(&server, harness, "jsonSchema", &format!("HypaV3 window {mode:?}"));
    }
}

#[tokio::test]
async fn memory_send_renders_the_stored_schema_for_the_summary_and_saves_only_the_selected_text() {
    use crate::native_generation::anthropic_transport::tests::completion;

    let (cases, expected) = buffered_oracle(CASES, CAPTURE);
    for (id, format) in [("supa-summary-success", 0), ("supa-summary-success", 2), ("hypav3-summary-success", 5)] {
        let entry = cases["cases"].as_array().unwrap().iter().find(|entry| entry["id"] == id).unwrap();
        let observation = &expected["cases"].as_array().unwrap().iter().find(|entry| entry["id"] == id).unwrap()["result"];
        let steps = entry["steps"].as_array().unwrap();
        let content = json!({"summary":steps[0]["content"]}).to_string();
        let reply = match format {
            0 => json!({"choices":[{"message":{"role":"assistant","content":content}}]}),
            2 => completion(&content),
            5 => json!({"candidates":[{"content":{"parts":[{"text":content}]}}]}),
            _ => unreachable!(),
        };
        let proxy = serve(vec![Reply::Respond { status: "200 OK", body: serde_json::to_vec(&reply).unwrap() }]).await;
        let ollama = serve(vec![response(&steps[1])]).await;
        let mut settings = database(&cases["base"], entry, &ollama.origin);
        settings["autofillRequestUrl"] = json!(false);
        settings["characters"][0]["chats"][0]["scriptstate"]["$field"] = json!("summary");
        let preset = &mut settings["botPresets"][0];
        preset["subModel"] = json!("reverse_proxy");
        preset["customAPIFormat"] = json!(format);
        preset["customProxyRequestModel"] = json!("synthetic-summary");
        preset["forceReplaceUrl"] = json!(format!("{}/summary", proxy.origin));
        preset["proxyKey"] = json!("synthetic-summary-key");
        preset["jsonSchemaEnabled"] = json!(true);
        preset["strictJsonSchema"] = json!(true);
        // Buffered Claude takes the extraction key from jsonSchema, with extractJson as its switch.
        let (schema, key) = if format == 2 { ("{{getvar::field}}", "enabled") }
            else { ("interface Summary {\n    {{getvar::field}}: string;\n}", "{{getvar::field}}") };
        preset["jsonSchema"] = json!(schema);
        preset["extractJson"] = json!(key);
        let mut harness = setup_database(settings);
        verify_admission(&mut harness, Ok(()), id);
        let ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let requests = proxy.requests();
        assert_eq!(requests.len(), 1, "{id}: format {format}");
        let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
        if format == 0 {
            assert_eq!(requests[0].header("authorization"), Some("Bearer synthetic-summary-key"));
            assert_eq!(body["response_format"], json!({"type":"json_schema","json_schema":{
                "name":"format","strict":true,"schema":{"$schema":"https://json-schema.org/draft/2020-12/schema",
                    "type":"object","additionalProperties":false,"properties":{"summary":{"type":"string"}},"required":["summary"]}
            }}));
        } else if format == 2 {
            assert_eq!(requests[0].header("x-api-key"), Some("synthetic-summary-key"));
        } else if format == 5 {
            assert_eq!(requests[0].path, "/summary/models/synthetic-summary:generateContent?key=synthetic-summary-key");
            assert_eq!(body["generation_config"]["response_schema"], json!({
                "type":"object","properties":{"summary":{"type":"string"}},"required":["summary"]
            }));
        }
        assert_eq!(memory(&harness.conversation()), observation["trace"][1]["jsonMemory"], "{id}: format {format}");
        assert!(ollama.requests().is_empty());
        let execution = finish(harness.execute(ready)).await;
        assert_labeled_output_row(&harness, &ticket, &execution, steps[1]["content"].as_str().unwrap(),
            "Ollama Local synthetic-memory-model");
        verify_requests(&ollama.requests(), &observation["trace"].as_array().unwrap()[1..], &steps[1..], id);
        harness.store = PersistentStore::open(harness.directory.path()).unwrap();
        assert_eq!(memory(&harness.conversation()), observation["afterReloadStored"], "{id}: format {format}");
    }
}

#[tokio::test]
async fn memory_send_keeps_the_buffered_summary_separate_from_each_primary_transport() {
    use crate::native_generation::anthropic_transport::tests::completion;

    let (cases, _) = buffered_oracle(CASES, CAPTURE);
    let entry = cases["cases"].as_array().unwrap().iter().find(|entry| entry["id"] == "supa-summary-success").unwrap();
    let output = entry["steps"][1]["content"].as_str().unwrap();
    let summary_text = entry["steps"][0]["content"].as_str().unwrap();
    for stream in [true, false] {
        let release = Arc::new(Notify::new());
        let mut replies = vec![gated(&release, response(&entry["steps"][0]))];
        if stream {
            replies.push(Reply::Stream(vec![(stream_line(&json!({"message":{"content":output},"done":true})), None)]));
        }
        let ollama = serve(replies).await;
        let anthropic = if stream { None } else {
            Some(serve(vec![Reply::Respond { status: "200 OK", body: serde_json::to_vec(&completion(output)).unwrap() }]).await)
        };
        let mut database = database(&cases["base"], entry, &ollama.origin);
        database["ollamaThinkingMode"] = json!("low");
        database["useStreaming"] = json!(stream);
        if let Some(anthropic) = &anthropic {
            database["autofillRequestUrl"] = json!(false);
            database["customTokenizer"] = json!("cl100k_base");
            let preset = &mut database["botPresets"][0];
            preset["aiModel"] = json!("reverse_proxy");
            preset["customAPIFormat"] = json!(2);
            preset["customProxyRequestModel"] = json!("synthetic-proxy-claude");
            preset["forceReplaceUrl"] = json!(format!("{}/fixture/custom", anthropic.origin));
        }
        let primary = anthropic.as_ref().unwrap_or(&ollama);
        let mut harness = setup_database(database);
        verify_admission(&mut harness, Ok(()), "independent primary transport");
        let ticket = harness.reserve();
        assert!(ollama.requests().is_empty() && primary.requests().is_empty());
        let preparing = harness.preparing(&ticket);
        ollama.seen().await;
        let requests = ollama.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!((&*requests[0].method, &*requests[0].path), ("POST", "/api/chat"));
        let summary: Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(summary["stream"], false);
        assert_eq!(summary["think"], "low");
        assert_eq!(summary["model"], "synthetic-memory-model");
        assert_eq!(summary["messages"][1]["content"], cases["base"]["root"]["supaMemoryPrompt"]);
        assert_eq!(harness.evidence(&ticket).dispatch, DispatchState::None);
        if !stream { assert!(primary.requests().is_empty()); }
        release.notify_one();
        let ReadyPreparation::Ready(ready) = prepared(preparing).await.unwrap() else { panic!("primary must be ready after the summary") };
        let execution = finish(harness.execute(ready)).await;
        assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
        assert_eq!(ollama.requests().len(), if stream { 2 } else { 1 });
        let requests = primary.requests();
        assert_eq!(requests.len(), if stream { 2 } else { 1 });
        let request = requests.last().unwrap();
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, if stream { "/api/chat" } else { "/fixture/custom" });
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body["model"], if stream { "synthetic-memory-model" } else { "synthetic-proxy-claude" });
        assert_eq!(body.get("stream").and_then(Value::as_bool).unwrap_or(false), stream);
        assert!(std::str::from_utf8(&request.body).unwrap().contains(summary_text));
        assert!(harness.conversation()["supaMemoryData"].as_str().unwrap().contains(summary_text));
        let model_label = if stream { "Ollama Local synthetic-memory-model" } else { "custom-synthetic-proxy-claude" };
        assert_labeled_output_row(&harness, &ticket, &execution, output, model_label);
    }

    // A compatible sub-model takes the summary on its own provider before the Ollama primary sends.
    let ollama = serve(vec![response(&entry["steps"][1])]).await;
    let proxy = serve(vec![Reply::Respond { status: "200 OK", body: serde_json::to_vec(&completion(summary_text)).unwrap() }]).await;
    let mut database = database(&cases["base"], entry, &ollama.origin);
    database["autofillRequestUrl"] = json!(false);
    let preset = &mut database["botPresets"][0];
    preset["subModel"] = json!("reverse_proxy");
    preset["customAPIFormat"] = json!(2);
    preset["customProxyRequestModel"] = json!("synthetic-proxy-claude");
    preset["forceReplaceUrl"] = json!(format!("{}/fixture/custom", proxy.origin));
    let mut harness = setup_database(database);
    verify_admission(&mut harness, Ok(()), "compatible summary");
    let ticket = harness.reserve();
    let preparation = prepared(harness.preparing(&ticket)).await;
    let requests = proxy.requests();
    assert_eq!(requests.len(), 1, "{preparation:?}");
    assert_eq!((&*requests[0].method, &*requests[0].path), ("POST", "/fixture/custom"));
    let summary: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(summary["model"], "synthetic-proxy-claude");
    assert!(!summary.get("stream").and_then(Value::as_bool).unwrap_or(false));
    let prompt = cases["base"]["root"]["supaMemoryPrompt"].as_str().unwrap();
    assert!(std::str::from_utf8(&requests[0].body).unwrap().contains(prompt));
    assert!(ollama.requests().is_empty());
    let ReadyPreparation::Ready(ready) = preparation.unwrap() else { panic!("primary must be ready after the summary") };
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    let requests = ollama.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!((&*requests[0].method, &*requests[0].path), ("POST", "/api/chat"));
    assert!(std::str::from_utf8(&requests[0].body).unwrap().contains(summary_text));
    assert_eq!(proxy.requests().len(), 1);
    assert!(harness.conversation()["supaMemoryData"].as_str().unwrap().contains(summary_text));
    assert_labeled_output_row(&harness, &ticket, &execution, output, "Ollama Local synthetic-memory-model");
}

#[tokio::test]
async fn memory_send_stores_numeric_last_memory_and_reloads_its_header_as_text() {
    let (cases, _) = buffered_oracle(CASES, CAPTURE);
    let entry = cases["cases"].as_array().unwrap().iter().find(|entry| entry["id"] == "supa-summary-success").unwrap();
    let server = serve(entry["steps"].as_array().unwrap().iter().map(response).collect()).await;
    let mut database = database(&cases["base"], entry, &server.origin);
    let rows = database["characters"][0]["chats"][0]["message"].as_array_mut().unwrap();
    let boundary = rows.iter_mut().find(|row| row["chatId"] == "memory-message-3").unwrap();
    boundary["chatId"] = json!(9);
    let original = rows.clone();
    let mut harness = setup_database(database);

    let ticket = harness.reserve();
    let ReadyPreparation::Ready(ready) = prepared(harness.preparing(&ticket)).await.unwrap() else { panic!("first send must summarize") };
    assert_eq!(phase(&finish(harness.execute(ready)).await), Phase::Completed);
    harness.store = PersistentStore::open(harness.directory.path()).unwrap();
    let reopened = harness.conversation();
    assert_eq!(reopened["lastMemory"], json!(9));
    assert_eq!(reopened["supaMemoryData"], "9\nSynthetic summary A.");
    assert_eq!(&reopened["message"].as_array().unwrap()[..original.len()], original.as_slice());

    let second = harness.reserve();
    let ReadyPreparation::Failed { status, error } = prepared(harness.preparing(&second)).await.unwrap()
        else { panic!("the stored text header cannot match the numeric message ID") };
    assert_eq!(status.phase, Phase::Failed);
    assert_eq!(error, PreparationError::Memory("SupaMemory: chat ID not found".into()));
    assert_eq!(harness.evidence(&second).dispatch, DispatchState::None);
    assert_eq!(server.requests().len(), 2, "second send made no request");
    assert_eq!(harness.conversation(), reopened);
}

#[tokio::test]
async fn a_script_added_during_http_keeps_a_summary_window_reply_as_received() {
    let release = Arc::new(Notify::new());
    let server = serve(vec![gated(&release, reply(r#""seed""#, None))]).await;
    let mut harness = output_harness(&server.origin, &json!({
        "root":{"hypaV3":true,"supaModelType":"subModel","hypaV3Settings":{"summarizationModel":"subModel","memoryTokensRatio":0.2,
            "recentMemoryRatio":1,"similarMemoryRatio":0,"queryChatCount":2,"preserveOrphanedMemory":false}},
        "preset":{"subModel":"ollama-hosted"},
        "character":{"supaMemory":true},
        "conversation":{"hypaV3Data":{"summaries":[{"text":"Summary.","chatMemos":["first","older"],"isImportant":false}]}},
        "messages":[{"role":"user","data":"First","chatId":"first"},{"role":"char","data":"Earlier reply","chatId":"older"},
            {"role":"user","data":"Next","chatId":"next"},{"role":"char","data":"Recent","chatId":"recent"},
            {"role":"user","data":"Question","chatId":"question"}],
    }));
    harness.intent.host.as_mut().unwrap().summary_aware_total = Some(harness.message_count);
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let body: Value = serde_json::from_str(&journal(&harness.store)).unwrap();
    assert_eq!(body["journal"]["records"][ticket.sequence.0.to_string()]["preparation"]["window"]["start"], 2);
    let task = harness.execute(ready);
    server.seen().await;
    let mut preset = harness.store.read_preset("preset-a", None).unwrap().unwrap().value;
    preset["regex"] = json!([output_rule("seed", "late")]);
    harness.commit(WorkingSetCommit { replace_presets: Some(vec![preset]), ..Default::default() });
    release.notify_one();
    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Failed);
    assert_eq!(harness.evidence(&ticket).failure, failure("unsupported-output", Some("memory"), Some("output")));
    assert_output_row(&harness, &ticket, &execution, "seed");
    assert_eq!(server.requests().len(), 1);
}
