//! Module triggers and the trigger stages of a send.
use super::loopback::{serve, Reply};
use super::{finish, gated, output_harness, phase, reply};
use crate::{native_generation::{operation::Phase, owner}, persistent_store::generation::CancelReason};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::Notify;

/// Stop ends the model request of an output trigger. The reply and what the trigger wrote before the request stay.
#[tokio::test]
async fn stop_ends_the_model_request_of_an_output_trigger() {
    let release = Arc::new(Notify::new());
    let server = serve(vec![gated(&release, reply(r#""Reply.""#, None)), Reply::HoldHeaders]).await;
    let set = |name: &str, value: &str| json!({"type":"setvar","operator":"=","var":name,"value":value});
    let mut harness = output_harness(&server.origin, &json!({"character":{"lowLevelAccess":true,"triggerscript":[{"comment":"","type":"output",
        "conditions":[],"effect":[set("before", "kept"), {"type":"v2RunLLM","value":"Describe {{lastmessage}}","valueType":"value","model":"model",
        "outputVar":"answer","indent":0}, set("after", "never")]}]}}));
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let task = harness.execute(ready);
    server.seen().await;
    release.notify_one();
    server.seen().await;
    let asked: Value = serde_json::from_slice(&server.requests()[1].body).unwrap();
    assert_eq!(asked["messages"][0]["content"], "Describe Reply.");
    assert!(matches!(owner::signal(&owner::scope(&harness.store).unwrap(), &ticket, CancelReason::User), owner::Presence::Live));
    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Cancelled, "{:?}", execution.diagnostic);
    let stored = harness.conversation();
    assert_eq!(stored["message"].as_array().unwrap().last().unwrap()["data"], "Reply.");
    let state = &stored["scriptstate"];
    assert_eq!((&state["$before"], state.get("$answer"), state.get("$after")), (&json!("kept"), None, None));
    assert_eq!(server.requests().len(), 2);
}

/// The error of the model ends the trigger and is what the send shows. The reply and the earlier writes stay.
#[tokio::test]
async fn an_output_trigger_whose_model_throws_shows_the_reason() {
    let refused = Reply::Respond { status: "404 Not Found", body: json!({"error":"synthetic model not found"}).to_string().into_bytes() };
    let server = serve(vec![reply(r#""Reply.""#, None), refused]).await;
    let set = |name: &str, value: &str| json!({"type":"setvar","operator":"=","var":name,"value":value});
    let mut harness = output_harness(&server.origin, &json!({"character":{"lowLevelAccess":true,"triggerscript":[{"comment":"","type":"output",
        "conditions":[],"effect":[set("before", "kept"), {"type":"v2RunLLM","value":"Rewrite.","valueType":"value","model":"model",
        "outputVar":"answer","indent":0}, set("after", "never")]}]}}));
    let ready = harness.ready().await;
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Failed);
    let shown = execution.diagnostic.unwrap();
    assert_eq!((shown.failure.category.as_str(), shown.message.as_deref().map(String::from_utf16_lossy).as_deref()),
        ("sdk", Some("synthetic model not found")));
    let stored = harness.conversation();
    assert_eq!(stored["message"].as_array().unwrap().last().unwrap()["data"], "Reply.");
    let state = &stored["scriptstate"];
    assert_eq!((&state["$before"], state.get("$answer"), state.get("$after")), (&json!("kept"), None, None));
    assert_eq!(server.requests().len(), 2);
}
