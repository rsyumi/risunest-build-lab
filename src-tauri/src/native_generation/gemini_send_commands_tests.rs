use super::{finish, journal, loopback, owner, phase, service, setup_database, wait_for_live_text,
    GenerationError, Phase, PreparationError, ReadyPreparation, Reply};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::Notify;

fn replay_reply(reply: &Value) -> Reply {
    let body = reply["body"].as_str().unwrap().as_bytes();
    if let Some(offsets) = reply["utf8ChunkEndOffsets"].as_array() {
        assert_eq!(reply["status"], 200);
        assert_eq!(reply["contentType"], "text/event-stream");
        let mut steps = Vec::new();
        let mut start = 0;
        for end in offsets.iter().map(|value| value.as_u64().unwrap() as usize).chain([body.len()]) {
            if end > start { steps.push((body[start..end].to_vec(), None)); }
            start = end;
        }
        if reply["held"] == true { steps.push((Vec::new(), Some(Arc::new(Notify::new())))); }
        Reply::EventStream { content_type: Some("text/event-stream"), steps, interrupted: false }
    } else {
        assert_eq!(reply["contentType"], "application/json");
        let status = match reply["status"].as_u64().unwrap() {
            200 => "200 OK",
            403 => "403 Forbidden",
            429 => "429 Too Many Requests",
            other => panic!("unexpected Gemini oracle reply status {other}"),
        };
        Reply::Respond { status, body: body.to_vec() }
    }
}

#[tokio::test]
#[ignore = "requires the fresh stock Gemini TypeScript Send capture"]
async fn live_gemini_send_matches_fresh_typescript_oracle() {
    let path = std::env::var_os("RISUNEST_STOCK_GEMINI_SEND_ORACLE").expect("fresh Gemini Send capture");
    let oracle: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(oracle["schema"], 1);
    let cases = oracle["cases"].as_array().unwrap();
    assert_eq!(cases.iter().map(|case| case["id"].as_str().unwrap()).collect::<Vec<_>>(), [
        "flash-latest-buffered", "flash-lite-latest-stream", "flash-latest-stop", "flash-lite-2.5-buffered",
        "flash-2.5-overload-stream", "flash-lite-latest-error", "flash-latest-count-api",
    ]);
    for case in cases {
        let id = case["id"].as_str().unwrap();
        let result = &case["result"];
        let db = &result["database"];
        let key = db["root"]["google"]["accessToken"].as_str().unwrap();
        assert!(key.starts_with("synthetic-"), "only synthetic credentials may be replayed");
        let mut database = db["root"].clone();
        database["botPresets"] = json!([db["preset"]]);
        database["characters"] = json!([db["character"]]);
        let mut harness = setup_database(database);
        let before = harness.messages();
        assert_eq!(json!(before), db["character"]["chats"][0]["message"], "{id}");
        let expected_requests = result["requests"].as_array().unwrap();
        if result["tokenizer"]["kind"] == "google-count-api" {
            assert!(result["tokenizer"]["counts"].as_array().is_some_and(|counts| !counts.is_empty()));
            assert_eq!(result["returned"], true);
            let revision = harness.store.revision().unwrap();
            assert!(matches!(service::reserve_ollama(&mut harness.store, &harness.intent),
                Err(GenerationError::Preparation(PreparationError::Unsupported(field))) if field == "tokenizer"));
            assert_eq!(harness.store.revision().unwrap(), revision);
            assert_eq!(harness.messages(), before);
            assert!(service::active_generations(&harness.store).unwrap().is_empty());
            continue;
        }
        assert_eq!(result["tokenizer"]["kind"], "gemma", "{id}");
        let server = loopback::serve(expected_requests.iter().map(|request| replay_reply(&request["reply"])).collect()).await;
        let ticket = service::reserve_ollama(&mut harness.store, &harness.intent)
            .unwrap_or_else(|error| panic!("{id}: admission failed: {error:?}"));
        let mut ready = match harness.prepare(&ticket).await {
            Ok(ReadyPreparation::Ready(ready)) => ready,
            other => panic!("{id}: preparation did not become ready: {other:?}"),
        };
        assert!(server.requests().is_empty(), "{id}: send dispatched before the owner accepted it");
        ready.set_gemini_test_origin(&server.origin);
        let running = harness.execute(ready);
        let stopped = result["stopped"] == true;
        let expected_output = &result["output"];
        if stopped {
            server.seen().await;
            let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket)
                .unwrap_or_else(|| panic!("{id}: owner did not publish a live stream after dispatch"));
            let expected_text = expected_output["text"].as_str().unwrap();
            wait_for_live_text(&live, |text| text == expected_text).await;
            service::cancel_generation(&mut harness.store, &ticket).unwrap();
            server.stream_closed().await;
        }
        let execution = finish(running).await;
        let requests = server.requests();
        assert_eq!(requests.len(), expected_requests.len(), "{id}: {execution:?}");
        for (request, expected) in requests.iter().zip(expected_requests) {
            let url = expected["url"].as_str().unwrap();
            let path = url.strip_prefix("https://generativelanguage.googleapis.com").unwrap();
            assert_eq!(request.path, path, "{id}");
            assert_eq!(Some(request.method.as_str()), expected["method"].as_str(), "{id}");
            assert_eq!(request.header("content-type"), expected["contentType"].as_str(), "{id}");
            assert_eq!(expected["authorization"], "", "{id}");
            assert_eq!(request.header("authorization"), None, "{id}");
            let actual_body: Value = serde_json::from_slice(&request.body).unwrap();
            let expected_body: Value = serde_json::from_str(expected["body"].as_str().unwrap()).unwrap();
            assert_eq!(actual_body, expected_body, "{id}");
        }
        let mut reopened = harness.store.open_native_job_store().unwrap();
        let status = service::resolve_owner(&mut reopened, &ticket).unwrap();
        assert_eq!(status.phase, phase(&execution), "{id}");
        let stored = reopened.read_conversation("character", "conversation", None).unwrap().unwrap().value;
        let rows = stored["message"].as_array().unwrap();
        assert_eq!(&rows[..before.len()], before.as_slice(), "{id}");
        if expected_output.is_null() {
            assert_eq!(phase(&execution), Phase::Failed, "{id}");
            assert!(execution.output.is_none(), "{id}");
            assert_eq!(rows.len(), before.len(), "{id}");
            let diagnostic = execution.diagnostic.as_ref().unwrap();
            let alerts = result["alerts"].as_array().unwrap();
            assert_eq!(alerts.len(), 1, "{id}");
            assert_eq!(alerts[0]["type"], "error", "{id}");
            let alert = alerts[0]["msg"].as_str().unwrap();
            let response_status = expected_requests.last().unwrap()["reply"]["status"].as_u64().unwrap() as u16;
            assert_eq!(diagnostic.failure.category, "http", "{id}");
            assert_eq!(diagnostic.failure.http_status, Some(response_status), "{id}");
            assert_eq!(diagnostic.prefix, None, "{id}");
            let safe_message = String::from_utf16_lossy(diagnostic.message.as_ref().unwrap());
            assert_eq!(safe_message, alert, "{id}");
        } else {
            assert_eq!(phase(&execution), if stopped { Phase::Cancelled } else { Phase::Completed }, "{id}");
            assert_eq!(rows.len(), before.len() + 1, "{id}");
            let row = rows.last().unwrap();
            assert_eq!(row["data"], expected_output["text"], "{id}");
            for field in ["role", "saying", "promptInfo"] {
                assert_eq!(row[field], expected_output[field], "{id}: {field}");
            }
            for field in ["model", "inputTokens", "outputTokens", "maxContext"] {
                assert_eq!(row["generationInfo"][field], expected_output["generationInfo"][field], "{id}: {field}");
            }
            assert_eq!(row["chatId"], status.message_id, "{id}");
            assert_eq!(row["generationInfo"]["generationId"], row["chatId"], "{id}");
            assert!(row["time"].is_u64(), "{id}");
            let receipt = execution.output.as_ref().expect("persisted response receipt");
            assert_eq!(receipt.output_hash, risunest_sync_wire::hash(row["data"].as_str().unwrap().as_bytes()), "{id}");
        }
        assert!(!journal(&reopened).contains(key), "{id}");
        assert!(!stored.to_string().contains(key), "{id}");
        assert!(!format!("{execution:?}").contains(key), "{id}");
    }
}
