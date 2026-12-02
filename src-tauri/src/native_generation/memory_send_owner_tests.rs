use super::*;
use crate::native_generation::{memory_http::COMPLETIONS_LOOPBACK, prepare::route_admission_host_requests};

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
    let mut character = base["character"].clone();
    let mut conversation = overlay(&base["conversation"], &entry["conversation"]);
    conversation["message"] = base["messages"].clone();
    character["chats"] = json!([conversation]);
    root["ollamaURL"] = json!(origin);
    root["characters"] = json!([character]);
    root["botPresets"] = json!([overlay(&base["preset"], &entry["preset"])]);
    root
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
        "summary" | "main" if !step["error"].is_null() => json!({"error":step["error"]}),
        "summary" | "main" => json!({
            "model":"synthetic-memory-model", "done":true, "message":{"role":"assistant", "content":step["content"]}
        }),
        phase => panic!("Unexpected native memory phase {phase}"),
    };
    Reply::Respond { status, body: serde_json::to_vec(&body).unwrap() }
}

// The production owner uses fresh entropy in admission. This fixture's equally sized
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
    assert_eq!(requests.len(), expected.len(), "{id}");
    assert_eq!(requests.len(), steps.len(), "{id}");
    for ((request, expected), step) in requests.iter().zip(expected).zip(steps) {
        let phase = step["phase"].as_str().unwrap();
        assert_eq!(expected["phase"], phase, "{id}");
        assert_eq!(request.method, "POST", "{id}: {phase}");
        assert_eq!(request.body, expected["body"].as_str().unwrap().as_bytes(), "{id}: exact {phase} bytes");
        if phase == "completions" {
            let endpoint = url::Url::parse(expected["url"].as_str().unwrap()).unwrap();
            assert_eq!(request.path, endpoint.path(), "{id}: {phase}");
            for header in expected["headers"].as_array().unwrap() {
                let name = header[0].as_str().unwrap().to_ascii_lowercase();
                assert_eq!(request.header(&name), header[1].as_str(), "{id}: {phase} {name}");
            }
        } else {
            assert_eq!(request.path, "/api/chat", "{id}: {phase}");
            assert_eq!(request.header("content-type"), Some("application/json"), "{id}: {phase}");
        }
    }
}

fn verify_admission(harness: &mut Harness, expected: Result<(), PreparationError>, id: &str) {
    let snapshot = harness.store.generation_preparation_snapshot(&harness.intent).unwrap();
    assert_eq!(route_admission_host_requests(&snapshot), (expected, 0), "{id}: no outbound host requests in admission");
}

fn verify_refusal(server: &loopback::Server, mut harness: Harness, name: &str, id: &str) {
    let expected = PreparationError::Unsupported(name.into());
    verify_admission(&mut harness, Err(expected.clone()), id);
    let revision = harness.store.revision().unwrap();
    let before = harness.conversation();
    let result = service::reserve_ollama(&mut harness.store, &harness.intent);
    assert!(matches!(result, Err(GenerationError::Preparation(error)) if error == expected), "{id}: {name}");
    assert!(service::active_generations(&harness.store).unwrap().is_empty(), "{id}");
    assert_eq!(harness.store.revision().unwrap(), revision, "{id}");
    assert_eq!(harness.conversation(), before, "{id}");
    assert!(server.requests().is_empty(), "{id}");
}

async fn prepare_completion(harness: &Harness, ticket: &Ticket, server: &loopback::Server) -> ReadyPreparation {
    let origin = url::Url::parse(&server.origin).unwrap();
    COMPLETIONS_LOOPBACK.scope(origin, harness.prepare(ticket)).await.unwrap()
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

async fn compare_send(base: &Value, entry: &Value, observation: &Value) {
    let id = entry["id"].as_str().unwrap();
    let expectation = entry["expected"].as_str().unwrap();
    let aborts_request = entry["mode"] == "hypav3" && expectation == "aborted";
    let mut observation = observation.clone();
    let steps = entry["steps"].as_array().unwrap();
    let release = Arc::new(Notify::new());
    let replies = steps.iter().map(|step| {
        if aborts_request && step["abort"] == true { return Reply::HoldHeaders; }
        let reply = response(step);
        if step["phase"] == "main" || step["abort"] == true { gated(&release, reply) } else { reply }
    }).collect();
    let server = serve(replies).await;
    let mut harness = setup_database(database(base, entry, &server.origin));
    let before = harness.conversation();
    assert_eq!(memory(&before), observation["before"], "{id}");
    verify_admission(&mut harness, Ok(()), id);
    let ticket = harness.reserve();
    assert!(server.requests().is_empty(), "{id}: reservation never sends");
    assert_eq!(harness.conversation(), before, "{id}: reservation never commits memory");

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
    } else {
        prepared(harness.preparing(&ticket)).await.unwrap()
    };

    let expected_phase = match result {
        ReadyPreparation::Ready(ready) => {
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
            assert_eq!(harness.messages(), before["message"].as_array().unwrap().clone(), "{id}: primary reply still held");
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
            assert_eq!(expectation, "memory-failure", "{id}");
            assert_eq!(status.phase, Phase::Failed, "{id}");
            assert_eq!(error, PreparationError::Memory(observation["alerts"][0].as_str().unwrap().into()), "{id}");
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
    assert_eq!(&rows[..harness.message_count], before["message"].as_array().unwrap(), "{id}");
    assert_eq!(after["futureConversation"], before["futureConversation"], "{id}");
    assert_eq!(memory(&after), observation["afterReloadStored"], "{id}");

    let mut reopened = PersistentStore::open(harness.directory.path()).unwrap();
    assert_eq!(service::resolve_owner(&mut reopened, &ticket).unwrap().phase, expected_phase, "{id}");
    let ReadyPreparation::Existing(duplicate) = harness.prepare(&ticket).await.unwrap() else { panic!("{id}: duplicate executes") };
    assert_eq!(duplicate.phase, expected_phase, "{id}");
    let restored = reopened.read_conversation("character", "conversation", None).unwrap().unwrap().value;
    assert_eq!(restored, after, "{id}: reopened store");
    verify_wire(&server, entry, &observation);
}

#[tokio::test]
async fn memory_send_owner_matches_real_typescript_and_refuses_deferred_rows_before_reservation() {
    let (cases, expected) = buffered_oracle(CASES, CAPTURE);
    let entries = cases["cases"].as_array().unwrap();
    let observations = expected["cases"].as_array().unwrap();
    assert_eq!(entries.len(), 22);
    assert_eq!(observations.len(), entries.len());
    assert_eq!(entries.iter().filter(|entry| entry["nativeDecline"].is_null()).count(), 16);
    for (entry, observation) in entries.iter().zip(observations) {
        assert_eq!(entry["id"], observation["id"]);
        if let Some(reason) = entry["nativeDecline"].as_str() {
            let server = serve(Vec::new()).await;
            let harness = setup_database(database(&cases["base"], entry, &server.origin));
            verify_refusal(&server, harness, reason, entry["id"].as_str().unwrap());
        } else {
            assert!(matches!(entry["mode"].as_str(), Some("supa" | "hypav3")));
            compare_send(&cases["base"], entry, &observation["result"]).await;
        }
    }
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
async fn memory_send_crossing_the_summary_threshold_refuses_unused_unsupported_services() {
    let (cases, _) = buffered_oracle(CASES, CAPTURE);
    for (id, reason) in [("decline-memory-model-separate", "memory-model"),
        ("decline-local-summary-distilbart", "memory-local-summary"), ("decline-local-summary-hypav3", "memory-local-summary")] {
        let mut entry = cases["cases"].as_array().unwrap().iter().find(|entry| entry["id"] == id).unwrap().clone();
        entry["preset"]["maxContext"] = json!(280);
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
async fn memory_send_does_not_require_the_default_auxiliary_model_until_it_summarizes() {
    let (cases, expected) = buffered_oracle(CASES, CAPTURE);
    let id = "decline-memory-model-separate";
    let mut entry = cases["cases"].as_array().unwrap().iter().find(|entry| entry["id"] == id).unwrap().clone();
    let observation = &expected["cases"].as_array().unwrap().iter().find(|entry| entry["id"] == id).unwrap()["result"];
    let mut base = cases["base"].clone();
    base["preset"].as_object_mut().unwrap().remove("subModel");
    entry["preset"] = json!({});
    compare_send(&base, &entry, observation).await;

    entry["preset"]["maxContext"] = json!(280);
    let server = serve(Vec::new()).await;
    let harness = setup_database(database(&base, &entry, &server.origin));
    verify_refusal(&server, harness, "memory-model", "default auxiliary model");
}

#[tokio::test]
async fn memory_send_keeps_the_buffered_ollama_summary_separate_from_each_primary_transport() {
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
