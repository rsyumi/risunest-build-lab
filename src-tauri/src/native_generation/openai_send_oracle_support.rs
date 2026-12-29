use super::{journal, loopback, phase, service, Harness, OwnerExecution, Phase, Reply, Ticket};
use serde_json::Value;
use std::sync::Arc;
use tokio::sync::Notify;

pub(super) fn replay_reply(reply: &Value) -> Reply {
    let body = reply["body"].as_str().unwrap().as_bytes().to_vec();
    match reply["contentType"].as_str().unwrap() {
        "application/json" => Reply::Respond { status: "200 OK", body },
        "text/event-stream" => {
            let mut steps = vec![(body, None)];
            if reply["held"] == true {
                steps.push((Vec::new(), Some(Arc::new(Notify::new()))));
            }
            Reply::EventStream { content_type: Some("text/event-stream"), steps, interrupted: false }
        }
        other => panic!("unexpected OpenAI-compatible oracle content type {other}"),
    }
}

pub(super) fn assert_request(request: &loopback::Request, expected: &Value, origin: &str, id: &str) {
    let path = expected["url"].as_str().unwrap().strip_prefix(origin).unwrap();
    assert_eq!(request.path, path, "{id}");
    assert_eq!(Some(request.method.as_str()), expected["method"].as_str(), "{id}");
    for (name, value) in expected["headers"].as_object().unwrap() {
        assert_eq!(request.header(name), value.as_str(), "{id}: header {name}");
    }
    let actual_body: Value = serde_json::from_slice(&request.body).unwrap();
    let expected_body: Value = serde_json::from_str(expected["body"].as_str().unwrap()).unwrap();
    assert_eq!(actual_body, expected_body, "{id}");
}

pub(super) fn assert_reopened_send(harness: &Harness, ticket: &Ticket, execution: &OwnerExecution, case: &Value, key: &str) {
    let id = case["id"].as_str().unwrap();
    let stopped = case["stopped"] == true;
    let expected_output = &case["output"];
    let before = case["database"]["character"]["chats"][0]["message"].as_array().unwrap();
    let mut reopened = harness.store.open_native_job_store().unwrap();
    let status = service::resolve_owner(&mut reopened, ticket).unwrap();
    assert_eq!(status.phase, phase(execution), "{id}");
    assert_eq!(phase(execution), if stopped { Phase::Cancelled } else { Phase::Completed }, "{id}");
    let stored = reopened.read_conversation("character", "conversation", None).unwrap().unwrap().value;
    let rows = stored["message"].as_array().unwrap();
    assert_eq!(rows.len(), before.len() + 1, "{id}");
    assert_eq!(&rows[..before.len()], before.as_slice(), "{id}");
    let row = rows.last().unwrap();
    assert_eq!(row["data"], expected_output["text"], "{id}");
    for field in ["role", "saying", "promptInfo"] {
        assert_eq!(row[field], expected_output[field], "{id}: {field}");
    }
    for field in ["model", "inputTokens", "outputTokens", "maxContext", "stopReason", "truncated", "tokenBreakdown"] {
        assert_eq!(row["generationInfo"][field], expected_output["generationInfo"][field], "{id}: {field}");
    }
    assert_eq!(row["chatId"], status.message_id, "{id}");
    assert_eq!(row["generationInfo"]["generationId"], row["chatId"], "{id}");
    assert!(row["time"].is_u64(), "{id}");
    let receipt = execution.output.as_ref().expect("persisted response receipt");
    assert_eq!(receipt.output_hash, risunest_sync_wire::hash(row["data"].as_str().unwrap().as_bytes()), "{id}");
    assert!(!journal(&reopened).contains(key), "{id}");
    assert!(!stored.to_string().contains(key), "{id}");
    assert!(!format!("{execution:?}").contains(key), "{id}");
}
