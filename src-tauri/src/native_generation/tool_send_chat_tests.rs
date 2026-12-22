use super::{
    buffered_oracle, buffered_oracle_database, finish, loopback::Server, owner, phase, serve, service, setup_database, CancelReason, Command,
    DispatchState, Harness, Phase, PersistentStore, ReadyOllama, Reply, Ticket, RESTART_ROOT, RESTART_TEST, RESTART_TICKET,
};
use risunest_ir::rng::Tape;
use serde_json::{json, Value};

fn chat_reply(message: Value) -> Reply {
    Reply::Respond { status: "200 OK", body: serde_json::to_vec(&json!({ "choices": [{ "message": message }] })).unwrap() }
}

const ROLLED: &str = "Rolled 2d6: 5 (Details: 2d6: [4, 1] = 5)";

fn dice_call() -> Value {
    json!({ "id": "call_1", "type": "function", "function": { "name": "rollDice", "arguments": "{\"notation\":\"2d6\"}" } })
}

fn dice_call_reply() -> Reply { chat_reply(json!({ "role": "assistant", "content": "Let me roll.", "tool_calls": [dice_call()] })) }

fn oracle() -> (Value, Value) {
    buffered_oracle(
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/tool-send-chat/send.cases.json"),
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/tool-send-chat/send.expected.json"),
    )
}

fn database(first: &Value, result: &Value, origin: &str) -> Value {
    let mut db = buffered_oracle_database(first, result, origin);
    if result["remote"].is_object() {
        let url = &mut db["modules"][0]["mcp"]["url"];
        assert_eq!(*url, "{origin}/mcp");
        *url = json!(format!("{origin}/mcp"));
    }
    db
}

fn case(id: &str) -> (Value, Value) {
    let (_, oracle) = oracle();
    let cases = oracle["cases"].as_array().unwrap();
    let result = &cases.iter().find(|row| row["id"] == id).unwrap()["result"];
    (cases[0]["result"].clone(), result.clone())
}

async fn prepare(harness: &mut Harness, origin: &str) -> ReadyOllama {
    let mut ready = harness.ready().await;
    ready.set_openai_direct_test_url(format!("{origin}/v1/chat/completions"));
    ready.attach_tools_with(crate::native_mcp::tests::standard().as_ref().clone(), Box::new(Tape::new(vec![0.5, 0.0, 0.5, 0.0])));
    ready
}

async fn dice_send(origin: &str) -> (Harness, ReadyOllama) {
    dice_send_with_schema(origin, false).await
}

async fn dice_send_with_schema(origin: &str, schema: bool) -> (Harness, ReadyOllama) {
    let (first, dice) = case("dice");
    let mut db = database(&first, &dice, origin);
    db.as_object_mut().unwrap().remove("rememberToolUsage");
    if schema {
        let preset = &mut db["botPresets"][0];
        preset["jsonSchemaEnabled"] = json!(true);
        preset["jsonSchema"] = json!(r#"{"type":"object","properties":{"answer":{"type":"string"}}}"#);
        preset["extractJson"] = json!("answer");
    }
    let mut harness = setup_database(db);
    let ready = prepare(&mut harness, origin).await;
    (harness, ready)
}

fn rpc(result: Value) -> Reply {
    Reply::Respond { status: "200 OK", body: serde_json::to_vec(&json!({"jsonrpc":"2.0","result":result})).unwrap() }
}

fn mcp_reply(method: &str, remote: &Value) -> Reply {
    match method {
        "initialize" => rpc(json!({"protocolVersion":"2025-03-26","capabilities":{"tools":{}},"serverInfo":{"name":"Synthetic","version":"1"}})),
        "notifications/initialized" => rpc(Value::Null),
        "tools/list" => rpc(json!({"tools":remote["tools"]})),
        "tools/call" => rpc(json!({"content":remote["content"]})),
        _ => panic!("unexpected MCP method {method}"),
    }
}

fn replies(result: &Value) -> Vec<Reply> {
    let mut chat = result["replies"].as_array().unwrap().iter();
    result["events"].as_array().unwrap().iter().map(|event| match event.as_str().unwrap() {
        "chat" => match chat.next() {
            Some(reply) => super::openai_oracle_reply(&json!({"kind":"json","status":reply["status"],"body":reply["body"]})),
            None => Reply::HoldHeaders,
        },
        method => mcp_reply(method, &result["remote"]),
    }).collect()
}

async fn intercept(port: &super::super::host_port::HostPort, rounds: &[Value]) {
    use super::super::host_port::HostExchange;
    use std::time::Duration;

    let consumer = uuid::Uuid::new_v4();
    let mut next = HostExchange::Idle;
    for round in rounds {
        if matches!(next, HostExchange::Idle) {
            next = port.exchange(consumer, true, None, None, Duration::from_secs(20)).await.unwrap();
        }
        let HostExchange::Call { id, .. } = next else { panic!("missing tool interceptor round: {next:?}") };
        let call = &serde_json::to_value(&next).unwrap()["call"];
        assert_eq!(call["kind"], "toolRoundIntercepter");
        assert_eq!(call["label"], round["label"]);
        assert_eq!(call["body"], round["body"], "interceptor input");
        let answer = serde_json::from_value(json!({"id":id,"index":0,"last":true,"text":round["answer"]})).unwrap();
        next = port.exchange(consumer, true, Some(id), Some(answer), Duration::ZERO).await.unwrap();
    }
    assert!(matches!(next, HostExchange::Idle), "{next:?}");
}

fn assert_exchanges(server: &Server, result: &Value, id: &str) {
    let mut events = Vec::new();
    let mut bodies = Vec::new();
    for request in server.requests() {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(request.method, "POST", "{id}");
        if request.path == "/mcp" {
            assert_eq!(request.header("authorization"), None, "{id}");
            events.push(body["method"].clone());
            if body["method"] == "tools/call" {
                assert_eq!(body["params"], json!({"name":"lookup","arguments":{"query":"cats"}}), "{id}");
            }
        } else {
            assert_eq!(request.path, "/v1/chat/completions", "{id}");
            assert_eq!(request.header("authorization"), Some("Bearer synthetic-tool-send-chat-key"), "{id}");
            events.push(json!("chat"));
            bodies.push(body);
        }
    }
    assert_eq!(json!(events), result["events"], "{id}: tool and provider order");
    assert_eq!(json!(bodies), result["requests"], "{id}: provider bodies");
}

async fn replay(definition: &Value, first: &Value, result: &Value) {
    use super::super::{cbs::PluginCapture, host_port::HostPort};
    use std::sync::Arc;

    let id = definition["id"].as_str().unwrap();
    let server = serve(replies(result)).await;
    let mut harness = setup_database(database(first, result, &server.origin));
    let rounds = result["rounds"].as_array().unwrap();
    let port = Arc::<HostPort>::default();
    if !rounds.is_empty() {
        let mut capture = super::output_host(false);
        capture.plugins = Some(PluginCapture { settled: true, body_intercepters: 1, ..Default::default() });
        harness.intent.host = Some(capture);
    }
    let before = harness.messages();
    let mut ready = prepare(&mut harness, &server.origin).await;
    assert!(server.requests().is_empty(), "{id}: listing during preparation");
    ready.attach_host_port(|| Some(port.clone()));
    let ticket = ready.ticket().clone();
    let task = harness.execute(ready);
    intercept(&port, rounds).await;
    let stopped = definition["stop"] == true;
    if stopped {
        follow_up_sent(&server).await;
        service::cancel_generation(&mut harness.store, &ticket).unwrap();
    }
    let execution = finish(task).await;
    assert_exchanges(&server, result, id);
    let expected = if stopped { Phase::Cancelled } else if result["text"].is_string() { Phase::Completed } else { Phase::Failed };
    assert_eq!(phase(&execution), expected, "{id}: {execution:?}");
    if let Some(returned) = result["returned"].as_bool() {
        assert_eq!(expected == Phase::Completed, returned, "{id}: send result");
    }
    let mut reopened = harness.store.open_native_job_store().unwrap();
    assert_eq!(service::resolve_owner(&mut reopened, &ticket).unwrap().phase, expected, "{id}");
    let chat = reopened.read_conversation("character", "conversation", None).unwrap().unwrap().value;
    let rows = chat["message"].as_array().unwrap();
    assert_eq!(&rows[..before.len()], before.as_slice(), "{id}");
    assert_eq!(rows.len(), before.len() + usize::from(expected == Phase::Completed), "{id}");
    if let Some(text) = result["text"].as_str() {
        assert_eq!(rows.last().unwrap()["data"], text, "{id}");
        assert_eq!(execution.output.as_ref().unwrap().output_hash, risunest_sync_wire::hash(text.as_bytes()), "{id}");
    } else {
        assert!(execution.output.is_none(), "{id}");
    }
    assert_eq!(chat.get("toolCalls").cloned().unwrap_or_else(|| json!({})), result["toolCalls"], "{id}: reloaded records");
    let mut alerts = execution.tool_alerts;
    if let Some(diagnostic) = execution.diagnostic {
        if id == "multigen" {
            assert_eq!(diagnostic.failure.category, "decode", "multi-choice conflict");
            assert_eq!(diagnostic.failure.detail.as_deref(), Some("multi-gen-tools"));
            assert_eq!(diagnostic.prefix, None);
        } else if id == "listing-error" {
            assert_eq!(diagnostic.failure.category, "sdk", "listing diagnostic");
        }
        let message = String::from_utf16_lossy(diagnostic.message.as_deref().unwrap_or_default());
        let prefix = match diagnostic.prefix {
            Some("httpError") => result["httpError"].as_str().unwrap(),
            None => "",
            Some(other) => panic!("unexpected error prefix {other}"),
        };
        alerts.push(format!("{prefix}{message}"));
    }
    if let Some(thrown) = result["thrown"].as_str() {
        assert_eq!(alerts, [thrown], "{id}: listing failure");
    } else {
        assert_eq!(json!(alerts), result["alerts"], "{id}: alerts");
    }
}

async fn replay_cases(ids: &[&str]) {
    let (definitions, oracle) = oracle();
    let recordings = oracle["cases"].as_array().unwrap();
    for id in ids {
        let index = definitions["cases"].as_array().unwrap().iter().position(|case| case["id"] == *id).unwrap();
        assert_eq!(recordings[index]["id"], *id);
        replay(&definitions["cases"][index], &recordings[0]["result"], &recordings[index]["result"]).await;
    }
}

#[tokio::test]
async fn buffered_chat_tool_rounds_match_typescript() {
    replay_cases(&["dice", "remote", "retry", "partial", "failed", "cancelled"]).await;
}

#[tokio::test]
async fn malformed_tool_names_match_typescript() { replay_cases(&["malformed"]).await; }

#[tokio::test]
async fn listing_errors_match_typescript() { replay_cases(&["listing-error"]).await; }

#[tokio::test]
async fn multi_choice_tool_errors_match_typescript() { replay_cases(&["multigen"]).await; }

#[tokio::test]
async fn tool_round_interceptors_match_typescript() { replay_cases(&["interceptor"]).await; }

#[tokio::test]
async fn empty_listing_or_failed_handshake_still_sends_without_tools() {
    let (first, remote) = case("remote");
    for (failed, multiple) in [(true, false), (false, true)] {
        let mut script: Vec<Reply> = if failed { vec![rpc(json!({}))] } else {
            ["initialize", "notifications/initialized", "tools/list"].map(|method| mcp_reply(method, &json!({"tools":[]}))).into()
        };
        let listed = script.len();
        let unsolicited = json!({"role":"assistant","content":"Unrequested.","tool_calls":[dice_call()]});
        script.push(chat_reply(unsolicited.clone()));
        let choices = ["First choice.", "Second choice."].map(|content| json!({"message":{"role":"assistant","content":content}}));
        script.push(if multiple { super::openai_oracle_reply(&json!({"kind":"json","body":{"choices":choices}})) }
            else { chat_reply(choices[0]["message"].clone()) });
        let server = serve(script).await;
        let mut db = database(&first, &remote, &server.origin);
        if multiple { db["genTime"] = json!(2); }
        let mut harness = setup_database(db);
        let ready = prepare(&mut harness, &server.origin).await;
        let execution = finish(harness.execute(ready)).await;
        assert_eq!(phase(&execution), Phase::Completed, "failed handshake {failed}: {execution:?}");
        let requests = server.requests();
        assert_eq!(requests.len(), listed + 2);
        let mut body: Value = serde_json::from_slice(&requests[listed].body).unwrap();
        assert!(body.get("tools").is_none());
        if multiple { assert_eq!(body["n"], 2); }
        body["messages"].as_array_mut().unwrap().push(unsolicited);
        let follow_up: Value = serde_json::from_slice(&requests[listed + 1].body).unwrap();
        assert_eq!(follow_up, body, "an empty list skips the call without a tool message");
        let rows = harness.messages();
        let row = rows.last().unwrap();
        if multiple {
            assert_eq!(row["data"], "First choice.");
            let variants = row["responseVariants"]["candidates"].as_array().unwrap();
            assert_eq!(variants.len(), 2);
            assert_eq!(variants[1]["messages"][0]["data"], "Second choice.");
        } else {
            assert_eq!(row["data"], "Unrequested.\n\n\n\nFirst choice.");
        }
    }
}

#[tokio::test]
async fn a_remote_tool_over_the_text_limit_fails_before_another_request() {
    let (first, mut remote) = case("remote");
    let mut limits = super::OwnerLimits::production();
    limits.compat.max_text_units = 8192;
    remote["remote"]["content"][0]["text"] = json!("x".repeat(limits.compat.max_text_units + 1));
    let server = serve(replies(&remote)).await;
    let mut db = database(&first, &remote, &server.origin);
    db["requestRetrys"] = json!(2);
    let mut harness = setup_database(db);
    let original = harness.messages();
    let ready = prepare(&mut harness, &server.origin).await;
    let ticket = ready.ticket().clone();
    let execution = finish(harness.execute_with(ready, limits)).await;
    assert_eq!(phase(&execution), Phase::Failed, "remote tool limit: {execution:?}");
    assert_eq!(harness.evidence(&ticket).failure, super::failure("limit", Some("text-units"), None));
    let requests = server.requests();
    assert_eq!(requests.len(), remote["events"].as_array().unwrap().len() - 1);
    let last: Value = serde_json::from_slice(&requests.last().unwrap().body).unwrap();
    assert_eq!(last["method"], "tools/call");
    assert_eq!(harness.messages(), original);
    assert!(harness.conversation()["toolCalls"].get("call_remote").is_none());
}

#[tokio::test]
async fn a_limit_after_a_call_preserves_completed_records_without_replaying_the_send() {
    let server = serve(vec![dice_call_reply(), chat_reply(json!({"role":"assistant","content":"You rolled 5."}))]).await;
    let (first, expected) = case("dice");
    let mut db = database(&first, &expected, &server.origin);
    db["requestRetrys"] = json!(2);
    let mut harness = setup_database(db);
    let original = harness.messages();
    let ready = prepare(&mut harness, &server.origin).await;
    let ticket = ready.ticket().clone();
    let mut limits = super::OwnerLimits::production();
    limits.transport.max_output_bytes = 8;
    let execution = finish(harness.execute_with(ready, limits)).await;
    assert_eq!(phase(&execution), Phase::Failed, "{execution:?}");
    assert_eq!(harness.evidence(&ticket).failure, super::failure("limit", Some("formatted-output-bytes"), None));
    assert!(execution.output.is_none());
    assert_eq!(harness.messages(), original);
    assert_eq!(server.requests().len(), 2);
    assert_eq!(harness.conversation()["toolCalls"], expected["toolCalls"], "records after output limit");
}

#[tokio::test]
async fn charset_retry_after_tool_follow_up_keeps_one_remote_call() {
    retry_after_tool_follow_up(ToolRetry::Plain).await;
}

#[tokio::test]
async fn charset_retry_rejects_a_repeated_tool_call_and_keeps_the_first_record() {
    retry_after_tool_follow_up(ToolRetry::RepeatCall).await;
}

#[tokio::test]
async fn charset_retry_after_tool_checks_only_the_extracted_answer() {
    retry_after_tool_follow_up(ToolRetry::Schema).await;
}

enum ToolRetry { Plain, RepeatCall, Schema }

async fn retry_after_tool_follow_up(mode: ToolRetry) {
    let (first, remote) = case("remote");
    let mut script = replies(&remote);
    // Only the extracted answer contains Hangul on the first attempt, only the discarded field on retry.
    let rejected = if matches!(mode, ToolRetry::Schema) { r#"{"answer":"\uac70\uc808","note":"OK"}"# } else { "거절" };
    *script.last_mut().unwrap() = chat_reply(json!({"role":"assistant","content":rejected}));
    let retry = match mode {
        ToolRetry::Plain => json!({"role":"assistant","content":"Accepted."}),
        ToolRetry::RepeatCall => remote["replies"][0]["body"]["choices"][0]["message"].clone(),
        ToolRetry::Schema => json!({"role":"assistant","content":r#"{"answer":"Accepted.","note":"거절"}"#}),
    };
    script.push(chat_reply(retry));
    let server = serve(script).await;
    let mut db = database(&first, &remote, &server.origin);
    let schema = json!({
        "type":"object", "properties":{"answer":{"type":"string"},"note":{"type":"string"}},
        "required":["answer","note"], "additionalProperties":false,
    });
    if matches!(mode, ToolRetry::Schema) {
        let preset = &mut db["botPresets"][0];
        preset["jsonSchemaEnabled"] = json!(true);
        preset["strictJsonSchema"] = json!(true);
        preset["jsonSchema"] = json!(schema.to_string());
        preset["extractJson"] = json!("answer");
    }
    db["banCharacterset"] = json!(["Hang"]);
    db["requestRetrys"] = json!(0);
    let mut harness = setup_database(db);
    let before = harness.messages();
    let ready = prepare(&mut harness, &server.origin).await;
    let ticket = ready.ticket().clone();
    let execution = finish(harness.execute(ready)).await;
    let requests = server.requests();
    let events = remote["events"].as_array().unwrap();
    assert_eq!(requests.len(), events.len() + 1, "charset tool retry must use the original prompt");
    let mut expected = remote.clone();
    expected["events"].as_array_mut().unwrap().push(json!("chat"));
    expected["requests"].as_array_mut().unwrap().push(remote["requests"][0].clone());
    if matches!(mode, ToolRetry::Schema) {
        let format = json!({"type":"json_schema","json_schema":{"name":"format","strict":true,"schema":schema}});
        for body in expected["requests"].as_array_mut().unwrap() {
            body["response_format"] = format.clone();
        }
    }
    assert_exchanges(&server, &expected, "charset retry after tool");
    assert_eq!(harness.store.generation_execution(&ticket).unwrap().unwrap().dispatch_attempts, 2);
    assert_eq!(harness.conversation()["toolCalls"], remote["toolCalls"]);
    let rows = harness.messages();
    if matches!(mode, ToolRetry::RepeatCall) {
        assert_eq!(phase(&execution), Phase::Failed, "{execution:?}");
        let diagnostic = execution.diagnostic.as_ref().unwrap();
        assert_eq!(diagnostic.failure.category, "decode");
        assert_eq!(diagnostic.failure.detail.as_deref(), Some("unsupported-reply"));
        assert!(execution.output.is_none());
        assert_eq!(rows, before);
    } else {
        assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
        assert_eq!(&rows[..before.len()], before);
        assert_eq!(rows.len(), before.len() + 1);
        assert_eq!(rows.last().unwrap()["data"], "Accepted.");
    }
}

#[tokio::test]
async fn disabling_tool_history_keeps_the_call_on_the_wire_only() {
    let server = serve(vec![dice_call_reply(), chat_reply(json!({"role":"assistant","content":"You rolled 5."}))]).await;
    let (first, dice) = case("dice");
    let mut db = database(&first, &dice, &server.origin);
    db["rememberToolUsage"] = json!(false);
    let mut harness = setup_database(db);
    let before = harness.conversation()["toolCalls"].clone();
    let ready = prepare(&mut harness, &server.origin).await;
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    let follow_up: Value = serde_json::from_slice(&server.requests()[1].body).unwrap();
    assert_eq!(follow_up["messages"].as_array().unwrap().last().unwrap()["content"], ROLLED);
    assert_eq!(harness.conversation()["toolCalls"], before, "disabled tool history");
    let data = harness.messages().last().unwrap()["data"].as_str().unwrap().to_owned();
    assert!(!data.contains("<tool_call>") && data.ends_with("You rolled 5."), "{data}");
}

#[cfg(desktop)]
mod stdio {
    use super::*;

    const ENTRY: &str = r#"stdio:{"command":"node","args":["synthetic.js"],"env":{"SYNTHETIC":"private-value"}}"#;

    // Replay the same provider exchange as the HTTP peer, or the dice exchange when the user denies the local entry.
    async fn send(approve: bool) {
        let id = if approve { "remote" } else { "dice" };
        let (first, mut expected) = case(id);
        expected["events"].as_array_mut().unwrap().retain(|event| event == "chat");
        let server = serve(replies(&expected)).await;
        let mut db = database(&first, &expected, &server.origin);
        if approve {
            db["modules"][0]["mcp"]["url"] = json!(ENTRY);
        } else {
            db["modules"].as_array_mut().unwrap().insert(0, json!({"id":"local","name":"Local","lorebook":[],"mcp":{"url":ENTRY}}));
            db["enabledModules"].as_array_mut().unwrap().insert(0, json!("local"));
        }
        let (registry, log) = crate::native_mcp::tests::stdio(approve, false, &expected["remote"]);
        let mut harness = setup_database(db);
        let mut ready = harness.ready().await;
        ready.set_openai_direct_test_url(format!("{}/v1/chat/completions", server.origin));
        ready.attach_tools_with(registry.as_ref().clone(), Box::new(Tape::new(vec![0.5, 0.0, 0.5, 0.0])));
        let execution = finish(harness.execute(ready)).await;
        registry.reset();
        assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
        assert_eq!(log.approvals(), [ENTRY]);
        assert_eq!(log.launches(), usize::from(approve));
        if approve {
            assert_eq!(log.calls(), [json!({"name":"lookup","arguments":{"query":"cats"}})]);
        }
        assert_exchanges(&server, &expected, id);
        let reopened = harness.store.open_native_job_store().unwrap();
        let chat = reopened.read_conversation("character", "conversation", None).unwrap().unwrap().value;
        assert_eq!(chat["message"].as_array().unwrap().last().unwrap()["data"], expected["text"]);
        assert_eq!(chat["toolCalls"], expected["toolCalls"]);
    }

    #[tokio::test]
    async fn stdio_send_keeps_the_call_and_follow_up() { send(true).await; }

    #[tokio::test]
    async fn stdio_refusal_skips_only_the_denied_entry() { send(false).await; }

    #[tokio::test]
    async fn stdio_start_failure_ends_send_before_provider_dispatch() {
        let (first, remote) = case("remote");
        for (entry, launches, reason) in [
            (ENTRY, 1, "Could not start MCP command."),
            ("stdio:{}", 0, "MCP JSON does not contain a valid URL"),
        ] {
            let server = serve(vec![]).await;
            let mut db = database(&first, &remote, &server.origin);
            db["modules"][0]["mcp"]["url"] = json!(entry);
            let (registry, log) = crate::native_mcp::tests::stdio(true, true, &remote["remote"]);
            let mut harness = setup_database(db);
            let before = harness.messages();
            let mut ready = harness.ready().await;
            ready.set_openai_direct_test_url(format!("{}/v1/chat/completions", server.origin));
            ready.attach_tools(registry.as_ref().clone());
            let execution = finish(harness.execute(ready)).await;
            registry.reset();
            assert_eq!(phase(&execution), Phase::Failed, "{execution:?}");
            assert!(server.requests().is_empty());
            assert_eq!(log.launches(), launches);
            assert_eq!(harness.messages(), before);
            let diagnostic = execution.diagnostic.unwrap();
            assert_eq!(diagnostic.failure.category, "sdk");
            let message = String::from_utf16_lossy(diagnostic.message.as_deref().unwrap());
            assert!(message.starts_with(&format!("Error: Failed to initialize stdio MCP: Error: {reason}")), "{message}");
            assert!(!message.contains("private-value") && !message.contains("synthetic.js"));
        }
    }
}

// A page reset drops the client after the peer has seen its call.
#[tokio::test]
async fn a_lost_mcp_call_is_not_reissued() {
    let (first, remote) = case("remote");
    let mut script = replies(&remote);
    let index = remote["events"].as_array().unwrap().iter().position(|event| event == "tools/call").unwrap();
    script[index] = Reply::HoldHeaders;
    let server = serve(script).await;
    let mut harness = setup_database(database(&first, &remote, &server.origin));
    let registry = crate::native_mcp::tests::standard();
    let mut ready = harness.ready().await;
    ready.set_openai_direct_test_url(format!("{}/v1/chat/completions", server.origin));
    ready.attach_tools(registry.as_ref().clone());
    let task = harness.execute(ready);
    while server.requests().len() <= index { server.seen().await; }
    registry.reset();
    let execution = finish(task).await;
    let requests = server.requests();
    assert_eq!(requests.len(), index + 2, "a lost MCP call was replayed");
    let follow_up: Value = serde_json::from_slice(&requests[index + 1].body).unwrap();
    assert_eq!(follow_up["messages"].as_array().unwrap().last().unwrap()["content"], "Tool call failed with error: Error: MCP client stopped");
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    assert!(harness.conversation()["toolCalls"].get("call_remote").is_none());
}

// Hold the final editoutput hook to observe the alert through the same live status command the page polls.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_failed_follow_up_alert_precedes_output() {
    use super::super::{commands, host_port::HostExchange};
    use crate::persistent_store::PersistentStoreState;
    use tauri::Manager;

    let (first, partial) = case("partial");
    let server = serve(replies(&partial)).await;
    let harness = setup_database(database(&first, &partial, &server.origin));
    let app = crate::test_app::mock_app();
    let registry = crate::native_mcp::tests::standard();
    app.manage(registry.as_ref().clone());
    app.manage(PersistentStoreState::with_test_store(harness.store.open_native_job_store().unwrap()));
    app.manage(commands::OpenAiTestUrl(format!("{}/v1/chat/completions", server.origin)));
    commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let target = &harness.intent.target;
    let request = serde_json::from_value(json!({
        "characterId":"character","conversationId":"conversation","effectivePresetId":"preset-a",
        "expectedRevision":target.expected_revision,"libraryIdentity":target.library_identity,"bindingAuthority":target.binding_authority,
        "intent":{"kind":"ordinary"},
        "host":{"timeZone":{"transitions":[[0,0]],"end":8_640_000_000_000_000_i64},"regexExcluded":false,
            "plugins":{"settled":true,"editProcess":0,"editOutput":1,"replacerBeforeRequest":0,
                "replacerAfterRequest":0,"chatOutput":0,"bodyIntercepters":0}}
    })).unwrap();
    let handle = || app.handle().clone();
    let reservation = commands::reserve(handle(), request).await.unwrap();
    let commands::Reservation::Ticket { ticket, .. } = reservation else { panic!("{reservation:?}") };
    let task = tokio::spawn(commands::execute(handle(), ticket.clone()));
    let consumer = uuid::Uuid::new_v4().to_string();
    let exchange = |holding, answer, wait| commands::host_exchange(handle(), ticket.clone(), consumer.clone(), true, holding, answer, wait);
    let call = exchange(None, None, Some(25_000)).await.unwrap();
    let HostExchange::Call { id, .. } = call else { panic!("missing output hook: {call:?}") };
    let live = commands::status(handle(), ticket.clone(), None).await.unwrap();
    let answer = serde_json::from_value(json!({"id":id,"index":0,"last":true,"text":r#"{"ok":true}"#})).unwrap();
    exchange(Some(id), Some(answer), None).await.unwrap();
    task.await.unwrap().unwrap();
    let terminal = tokio::time::timeout(std::time::Duration::from_secs(60), async {
        loop {
            let status = commands::status(handle(), ticket.clone(), Some(1000)).await.unwrap();
            if status.phase.terminal() { break status; }
        }
    }).await.unwrap();
    assert_eq!(live.phase, Phase::Running);
    assert_eq!(json!(live.tool_alerts), partial["alerts"], "live tool alert");
    assert_eq!(terminal.tool_alerts, live.tool_alerts);
    assert_eq!(terminal.phase, Phase::Completed, "{terminal:?}");
    assert_eq!(harness.messages().last().unwrap()["data"], partial["text"]);
}

// Waits until the follow-up request of the first round reached the server.
async fn follow_up_sent(server: &Server) {
    while server.requests().len() < 2 { server.seen().await; }
}

// A buffered Chat Completions send offers the listed dice tool, runs the call the reply asks for with the send's
// `Math.random`, sends the follow-up with the tool message, and stores the call in the chat's `toolCalls`.
#[tokio::test]
async fn a_buffered_chat_send_runs_a_dice_call_and_its_follow_up_and_keeps_the_record() {
    let call = dice_call();
    let server = serve(vec![dice_call_reply(), chat_reply(json!({ "role": "assistant", "content": "You rolled 5." }))]).await;
    let (harness, ready) = dice_send(&server.origin).await;
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let first: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(first["tools"].as_array().map(Vec::len), Some(1));
    assert_eq!(first["tools"][0]["type"], "function");
    assert_eq!(first["tools"][0]["function"]["name"], "rollDice");
    let follow_up: Value = serde_json::from_slice(&requests[1].body).unwrap();
    let sent = first["messages"].as_array().unwrap();
    let messages = follow_up["messages"].as_array().unwrap();
    assert_eq!(&messages[..sent.len()], sent.as_slice());
    assert_eq!(&messages[sent.len()..], &[
        json!({ "role": "assistant", "content": "Let me roll.", "tool_calls": [call] }),
        json!({ "role": "tool", "content": ROLLED, "tool_call_id": "call_1" }),
    ]);
    assert_eq!(follow_up["tools"], first["tools"]);

    let row = harness.messages().last().unwrap().clone();
    let data = row["data"].as_str().unwrap();
    assert!(data.starts_with("Let me roll.\n\n<tool_call>call_1\u{f100}rollDice</tool_call>\n\n"), "{data:?}");
    assert!(data.ends_with("You rolled 5."), "{data:?}");
    assert_eq!(harness.conversation()["toolCalls"], json!({ "call_1": {
        "call": { "id": "call_1", "name": "rollDice", "arg": "{\"notation\":\"2d6\"}" },
        "response": [{ "type": "text", "text": ROLLED }],
    } }));
}

#[tokio::test]
async fn schema_tool_round_keeps_wire_messages_and_extracts_each_reply() {
    let first = r#"{"answer":"Rolling."}"#;
    let server = serve(vec![
        chat_reply(json!({"role":"assistant","content":first,"tool_calls":[dice_call()]})),
        chat_reply(json!({"role":"assistant","content":r#"{"answer":"Five."}"#})),
    ]).await;
    let (harness, ready) = dice_send_with_schema(&server.origin, true).await;
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let initial: Value = serde_json::from_slice(&requests[0].body).unwrap();
    let follow_up: Value = serde_json::from_slice(&requests[1].body).unwrap();
    assert_eq!(initial["response_format"]["type"], "json_schema");
    assert_eq!(follow_up["response_format"], initial["response_format"]);
    let messages = follow_up["messages"].as_array().unwrap();
    assert_eq!(messages[messages.len() - 2]["content"], first);
    assert_eq!(messages.last().unwrap()["content"], ROLLED);
    assert_eq!(harness.messages().last().unwrap()["data"], "Rolling.\n\n<tool_call>call_1\u{f100}rollDice</tool_call>\n\n\n\nFive.");
}

// A Stop while the follow-up is in flight drops it: the send ends Cancelled with no row, and the follow-up was a claim
// inside the first attempt, not a retry.
#[tokio::test]
async fn a_stop_during_the_follow_up_drops_it_and_ends_the_send_cancelled() {
    let server = serve(vec![dice_call_reply(), Reply::HoldHeaders]).await;
    let (harness, ready) = dice_send(&server.origin).await;
    let ticket = ready.ticket().clone();
    let original = harness.messages();
    let task = harness.execute(ready);
    follow_up_sent(&server).await;
    assert!(matches!(owner::signal(&owner::scope(&harness.store).unwrap(), &ticket, CancelReason::User), owner::Presence::Live));
    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Cancelled, "{execution:?}");
    assert_eq!(harness.messages(), original);
    assert_eq!(server.requests().len(), 2);
    let stored = harness.store.generation_execution(&ticket).unwrap().unwrap();
    assert_eq!(stored.dispatch_attempts, 1);
    assert_eq!(stored.dispatch_id, execution.dispatch_id);
    assert_eq!(harness.conversation()["toolCalls"]["call_1"]["response"][0]["text"], ROLLED, "records after Stop");
}

// D7: a send whose process dies after its tool ran, while the follow-up is in flight, recovers Interrupted as other
// owned sends do; nothing runs the tool or sends again.
#[tokio::test]
async fn a_send_killed_between_a_call_and_its_follow_up_recovers_interrupted_without_running_again() {
    let test = "a_send_killed_between_a_call_and_its_follow_up_recovers_interrupted_without_running_again";
    if std::env::var(RESTART_TEST).ok().as_deref() == Some(test) {
        let root = std::path::PathBuf::from(std::env::var_os(RESTART_ROOT).expect("child store path"));
        let ticket: Ticket = serde_json::from_str(&std::env::var(RESTART_TICKET).unwrap()).unwrap();
        let mut store = PersistentStore::open(&root).unwrap();
        assert_eq!(service::resolve_owner(&mut store, &ticket).unwrap().phase, Phase::Interrupted);
        return;
    }
    let server = serve(vec![dice_call_reply(), Reply::HoldHeaders]).await;
    let (harness, ready) = dice_send(&server.origin).await;
    let ticket = ready.ticket().clone();
    let original = harness.messages();
    let task = harness.execute(ready);
    follow_up_sent(&server).await;
    // The process loses its owner after the follow-up left; dropping it performs no store work.
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    let module = module_path!().split_once("::").unwrap().1;
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &format!("{module}::{test}"), "--nocapture"])
        .env(RESTART_TEST, test).env(RESTART_ROOT, harness.directory.path()).env(RESTART_TICKET, serde_json::to_string(&ticket).unwrap())
        .status().expect("start isolated Rust test process");
    assert!(status.success(), "restarted process failed: {status}");
    let evidence = harness.evidence(&ticket);
    assert_eq!((evidence.status.phase.clone(), evidence.dispatch), (Phase::Interrupted, DispatchState::Uncertain));
    assert_eq!((server.requests().len(), harness.messages()), (2, original));
}
