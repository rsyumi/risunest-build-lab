use super::{
    finish, gated, loopback, owner,
    openai_send_oracle_support::replay_reply,
    phase, service, setup_database, wait_for_live_text, wait_for_partial, OwnerLimits, PersistentStore, Phase,
    ReadyPreparation, Reply, Ticket,
};
use crate::persistent_store::generation::{RerollAction, RerollDisposition};
use futures::FutureExt;
use serde_json::{json, Value};
use std::{panic::AssertUnwindSafe, process::Command, sync::Arc, time::Duration};
use tokio::sync::Notify;

const TEST: &str = "live_direct_reroll_matches_fresh_typescript_oracle";
const RESTART_ROOT: &str = "RISUNEST_DIRECT_REROLL_RESTART_ROOT";
const RESTART_TICKET: &str = "RISUNEST_DIRECT_REROLL_RESTART_TICKET";

fn replay(reply: &Value) -> Reply {
    if reply["contentType"] != "application/x-ndjson" { return replay_reply(reply); }
    let mut steps = vec![(reply["body"].as_str().unwrap().as_bytes().to_vec(), None)];
    if reply["held"] == true { steps.push((Vec::new(), Some(Arc::new(Notify::new())))); }
    Reply::Stream(steps)
}

fn assert_wire(request: &loopback::Request, expected: &Value, family: &str, id: &str) {
    assert_eq!(Some(request.method.as_str()), expected["method"].as_str(), "{id}");
    assert_eq!(Some(request.path.as_str()), expected["path"].as_str(), "{id}");
    // The Anthropic and Ollama transport tests pin those wires' browser headers, so only the content type and the
    // credential are compared for them.
    let compared: Option<&[&str]> = match family {
        "anthropic" => Some(&["content-type", "x-api-key"]),
        "ollama" | "ollama-cloud" => Some(&["content-type", "authorization"]),
        _ => None,
    };
    for (name, value) in expected["headers"].as_object().unwrap() {
        if compared.is_some_and(|names| !names.contains(&name.as_str())) { continue; }
        assert_eq!(request.header(name), value.as_str(), "{id}: header {name}");
    }
    let actual: Value = serde_json::from_slice(&request.body).unwrap();
    let expected_body: Value = serde_json::from_str(expected["body"].as_str().unwrap()).unwrap();
    assert_eq!(actual, expected_body, "{id}");
}

// The record the reply's row leaves, and the shape TS recovery reads from it.
fn assert_tracked(conversation: &Value, recovery: &Value, row: &Value, shape: &Value, id: &str) {
    let chat = row["chatId"].as_str().unwrap();
    let mut expected = recovery.clone();
    expected["firstOutput"] = json!({ "id": chat, "offset": 0 });
    expected["outputs"][chat] = row.clone();
    let stored = &conversation["rerollRecovery"];
    assert_eq!(stored, &expected, "{id}");
    assert_eq!(serde_json::to_string(&stored["outputs"][chat]).unwrap(), serde_json::to_string(row).unwrap(), "{id}");
    assert_eq!(&json!({ "startIndex": stored["startIndex"], "firstOutputOffset": 0, "outputCount": 1 }), shape, "{id}");
}

fn assert_rollback_available(store: &mut PersistentStore, ticket: &Ticket, id: &str) {
    let revision = store.revision().unwrap();
    let outcome = store.generation_finish_reroll(ticket, RerollAction::Recover, "2-reopened").unwrap();
    assert!(matches!(outcome, RerollDisposition::Released), "{id}");
    assert_eq!(store.revision().unwrap(), revision, "{id}: recovery must leave the wrapper's rollback intact");
}

fn assert_candidate(store: &mut PersistentStore, ticket: &Ticket, history: &[Value], row: &Value, case: &Value) {
    let id = &case["id"];
    let outcome = store.generation_finish_reroll(ticket, RerollAction::Commit, "1-live").unwrap();
    let RerollDisposition::Projected(receipt) = outcome else { panic!("{id}: expected a committed candidate"); };
    let reopened = store.open_native_job_store().unwrap();
    assert_eq!(reopened.revision().unwrap(), receipt.revision, "{id}");
    let conversation = reopened.read_conversation("character", "conversation", None).unwrap().unwrap().value;
    assert!(conversation.get("rerollRecovery").is_none(), "{id}");
    let rows = conversation["message"].as_array().unwrap();
    assert_eq!(rows.len(), history.len() + 1, "{id}");
    assert_eq!(&rows[..history.len()], history, "{id}");
    let visible = rows.last().unwrap();

    // The two runs mint their own candidate IDs and generation metadata. Both snapshots must
    // retain their own reply, with only the visible carrier's ID replaced by the old group ID.
    let expected = &case["candidate"];
    let mut variants = expected["responseVariants"].clone();
    assert_eq!(variants["selectedId"], variants["candidates"][2]["id"], "{id}");
    let snapshot = &variants["candidates"][2]["messages"][0];
    for field in ["data", "role", "saying"] {
        assert_eq!(snapshot[field], row[field], "{id}: {field}");
        assert_eq!(expected[field], snapshot[field], "{id}: visible {field}");
    }
    let selected = visible["responseVariants"]["selectedId"].as_str().unwrap();
    assert!(!selected.is_empty() && variants["candidates"].as_array().unwrap()[..2].iter().all(|choice| choice["id"] != selected), "{id}");
    variants["selectedId"] = json!(selected);
    variants["candidates"][2]["id"] = json!(selected);
    variants["candidates"][2]["messages"][0] = row.clone();
    let mut carrier = row.clone();
    carrier["chatId"] = expected["chatId"].clone();
    carrier["responseVariants"] = variants;
    assert_eq!(visible, &carrier, "{id}");
}

#[tokio::test]
#[ignore = "requires the fresh direct Reroll TypeScript capture"]
async fn live_direct_reroll_matches_fresh_typescript_oracle() {
    if let Some(root) = std::env::var_os(RESTART_ROOT) {
        // The next process start recovers what the killed stream checkpointed.
        let ticket: Ticket = serde_json::from_str(&std::env::var(RESTART_TICKET).unwrap()).unwrap();
        let mut store = PersistentStore::open(std::path::Path::new(&root)).unwrap();
        let status = service::resolve_owner(&mut store, &ticket).unwrap();
        assert_eq!((status.phase, status.checkpoint.0), (Phase::Interrupted, 1));
        assert_rollback_available(&mut store, &ticket, "restart");
        return;
    }
    let path = std::env::var_os("RISUNEST_DIRECT_REROLL_ORACLE")
        .expect("fresh direct Reroll capture");
    let oracle: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(oracle["schema"], 1);
    let cases = oracle["cases"].as_array().unwrap();
    assert_eq!(cases.iter().map(|case| case["id"].as_str().unwrap()).collect::<Vec<_>>(), [
        "chat-completions-replace", "chat-completions-stop", "responses-replace", "gemini-bound-replace", "prepared-ordinary",
        "chat-completions-stream-replace", "chat-completions-stream-stop", "chat-completions-stream-kill",
        "gemini-stream-replace", "anthropic-stream-replace", "ollama-stream-replace", "ollama-cloud-stream-replace",
    ]);

    let mut failed = Vec::new();
    for case in cases {
        // One failing case does not hide the others.
        if let Err(panic) = AssertUnwindSafe(replay_case(case)).catch_unwind().await {
            let message = panic.downcast_ref::<String>().map(String::as_str).or_else(|| panic.downcast_ref::<&str>().copied());
            eprintln!("direct reroll case failed: {}: {}", case["id"], message.unwrap_or(""));
            failed.push(case["id"].clone());
        }
    }
    assert!(failed.is_empty(), "failed cases: {failed:?}");
}

async fn replay_case(case: &Value) {
    let id = case["id"].as_str().unwrap();
    let family = case["family"].as_str().unwrap();
    let mode = case["mode"].as_str().unwrap();
    let streamed = case["streaming"] == true;
    let db = &case["database"];
    for key in [&db["root"]["openAIKey"], &db["root"]["google"]["accessToken"], &db["root"]["claudeAPIKey"], &db["root"]["ollamaApiKey"]] {
        assert!(key.as_str().is_none_or(|key| key.is_empty() || key.starts_with("synthetic-")), "only synthetic credentials may be replayed");
    }
    let active = &case["active"];
    let history = active["message"].as_array().unwrap();
    let recovery = &active["rerollRecovery"];
    if mode == "prepared" {
        // The page ends a leftover record before it reserves the send.
        assert!(recovery.is_null(), "{id}");
    } else {
        assert_eq!(recovery["phase"], "generating", "{id}");
        assert_eq!(recovery["startIndex"], history.len(), "{id}");
        assert_eq!(recovery["original"][0]["data"], "Original reply.", "{id}");
    }

    let expected_requests = case["requests"].as_array().unwrap();
    assert_eq!(expected_requests.len(), 1, "{id}");
    let expected = &expected_requests[0];
    let release = Arc::new(Notify::new());
    let server = loopback::serve(vec![gated(&release, replay(&expected["reply"]))]).await;

    // The renderer has already durably entered its generating checkpoint when it reserves the owner.
    let mut character = db["character"].clone();
    character["chats"][0] = active.clone();
    let mut database = db["root"].clone();
    if family == "ollama" { database["ollamaURL"] = json!(server.origin); }
    database["botPresets"] = db["presets"].clone();
    database["characters"] = json!([character]);
    let mut harness = setup_database(database);
    harness.intent.effective_preset_id = case["effectivePresetId"].as_str().unwrap().into();
    let ticket = service::reserve_ollama(&mut harness.store, &harness.intent)
        .unwrap_or_else(|error| panic!("{id}: admission failed: {error:?}"));
    if mode != "prepared" { harness.store.generation_bind_reroll(&ticket, "1-live").unwrap(); }
    let mut ready = match harness.prepare(&ticket).await {
        Ok(ReadyPreparation::Ready(ready)) => ready,
        other => panic!("{id}: preparation did not become ready: {other:?}"),
    };
    match family {
        "chat" => ready.set_openai_direct_test_url(format!("{}/v1/chat/completions", server.origin)),
        "responses" => ready.set_openai_direct_test_url(format!("{}/v1/responses", server.origin)),
        "gemini" => ready.set_gemini_test_origin(&server.origin),
        "anthropic" => ready.set_anthropic_test_url(format!("{}/v1/messages", server.origin)),
        "ollama-cloud" => ready.set_cloud_test_origin(&server.origin),
        "ollama" => {}
        _ => panic!("{id}: unexpected Reroll provider {family}"),
    }
    let mut limits = OwnerLimits::production();
    if mode == "kill" { limits.stream_checkpoint_interval = Duration::from_millis(10); }
    let running = harness.execute_with(ready, limits);
    server.seen().await;
    let waiting = harness.conversation();
    assert_eq!(&waiting["message"], &active["message"], "{id}");
    assert_eq!(&waiting["rerollRecovery"], recovery, "{id}");

    let output = &case["output"];
    let shape = &case["tracked"];
    if mode == "kill" {
        release.notify_one();
        assert_eq!(wait_for_partial(&harness.store, &ticket, 1).await, output["text"].as_str().unwrap(), "{id}");
        // The process loses its owner during the stream; dropping it performs no store work.
        running.abort();
        assert!(running.await.unwrap_err().is_cancelled(), "{id}");
        let module = module_path!().split_once("::").unwrap().1;
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", &format!("{module}::{TEST}"), "--nocapture"])
            .env(RESTART_ROOT, harness.directory.path()).env(RESTART_TICKET, serde_json::to_string(&ticket).unwrap())
            .status().expect("start isolated Rust test process");
        assert!(status.success(), "{id}: restarted process failed: {status}");
        let status = service::resolve_owner(&mut harness.store, &ticket).unwrap();
        assert_eq!((status.phase, status.checkpoint.0), (Phase::Interrupted, 1), "{id}");
        let requests = server.requests();
        assert_eq!(requests.len(), 1, "{id}");
        assert_wire(&requests[0], expected, family, id);
        let conversation = harness.conversation();
        let rows = conversation["message"].as_array().unwrap();
        assert_eq!(rows.len(), history.len() + 1, "{id}");
        assert_eq!(&rows[..history.len()], history.as_slice(), "{id}");
        let row = rows.last().unwrap();
        let killed = case["killed"]["message"].as_array().unwrap();
        assert_eq!(&killed[..history.len()], history.as_slice(), "{id}");
        let typescript = killed.last().unwrap();
        for field in ["role", "data", "saying"] { assert_eq!(row[field], typescript[field], "{id}: {field}"); }
        for field in ["model", "inputTokens", "outputTokens", "maxContext", "stopReason", "truncated", "tokenBreakdown"] {
            assert_eq!(row["generationInfo"][field], typescript["generationInfo"][field], "{id}: {field}");
        }
        assert_eq!(row["chatId"], status.message_id, "{id}");
        assert_tracked(&conversation, recovery, row, shape, id);
        return;
    }
    if mode == "stop" && !streamed {
        service::cancel_generation(&mut harness.store, &ticket).unwrap();
    } else if mode == "stop" {
        release.notify_one();
        let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket)
            .unwrap_or_else(|| panic!("{id}: owner did not publish a live stream after dispatch"));
        let partial = output["text"].as_str().unwrap();
        wait_for_live_text(&live, |text| text == partial).await;
        service::cancel_generation(&mut harness.store, &ticket).unwrap();
        server.stream_closed().await;
    } else {
        release.notify_one();
    }
    let execution = finish(running).await;
    let requests = server.requests();
    assert_eq!(requests.len(), 1, "{id}");
    assert_wire(&requests[0], expected, family, id);

    let mut reopened = harness.store.open_native_job_store().unwrap();
    let status = service::resolve_owner(&mut reopened, &ticket).unwrap();
    assert_eq!(status.phase, phase(&execution), "{id}");
    assert_eq!(status.phase, if mode == "stop" { Phase::Cancelled } else { Phase::Completed }, "{id}");
    let conversation = reopened.read_conversation("character", "conversation", None).unwrap().unwrap().value;
    let rows = conversation["message"].as_array().unwrap();
    assert_eq!(&rows[..history.len()], history.as_slice(), "{id}");
    if mode == "stop" && !streamed {
        assert_rollback_available(&mut reopened, &ticket, id);
        assert!(execution.output.is_none(), "{id}");
        assert_eq!(rows, history, "{id}");
        assert_eq!(&conversation["rerollRecovery"], recovery, "{id}");
        assert!(shape.is_null(), "{id}");
        return;
    }
    assert_eq!(rows.len(), history.len() + 1, "{id}");
    let row = rows.last().unwrap();
    assert_eq!(row["data"], output["text"], "{id}");
    for field in ["model", "inputTokens", "outputTokens", "maxContext", "stopReason", "truncated", "tokenBreakdown"] {
        assert_eq!(row["generationInfo"][field], output["generationInfo"][field], "{id}: {field}");
    }
    assert_eq!(row["chatId"], status.message_id, "{id}");
    if mode == "prepared" {
        assert_eq!(&conversation["rerollRecovery"], recovery, "{id}");
        assert!(shape.is_null(), "{id}");
    } else {
        assert_tracked(&conversation, recovery, row, shape, id);
    }
    if mode == "replace" {
        assert_candidate(&mut reopened, &ticket, history, row, case);
    } else {
        assert_rollback_available(&mut reopened, &ticket, id);
    }
    assert_eq!(server.requests().len(), 1, "{id}");
}
