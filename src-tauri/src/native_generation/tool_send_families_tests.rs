use super::{
    buffered_oracle, buffered_oracle_database, finish, loopback::Server, openai_oracle_reply, output_host, phase,
    serve, service, setup_database, CancelReason, Harness, Phase, Reply, Ticket, UnitKey,
};
use super::super::{cbs::PluginCapture, commands, host_port::{HostExchange, HostPort}};
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};

fn oracle() -> (Value, Value) {
    buffered_oracle(
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/tool-send-families/send.cases.json"),
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/tool-send-families/send.expected.json"),
    )
}

fn stream_oracle() -> (Value, Value) {
    buffered_oracle(
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/tool-send-stream/send.cases.json"),
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/tool-send-stream/send.expected.json"),
    )
}

fn reply(value: &Value) -> Reply {
    if let Some(body) = value["body"].as_str() {
        assert_eq!(value["status"], 200);
        let steps = if body.is_empty() { Vec::new() } else { vec![(body.as_bytes().to_vec(), None)] };
        return Reply::EventStream { content_type: Some("text/event-stream"), steps, interrupted: false };
    }
    openai_oracle_reply(&json!({"kind":"json","status":value["status"],"body":value["body"]}))
}

async fn intercept(port: &HostPort, rounds: &[Value], id: &str) {
    let consumer = uuid::Uuid::new_v4();
    let mut next = HostExchange::Idle;
    for (index, round) in rounds.iter().enumerate() {
        if matches!(next, HostExchange::Idle) {
            next = port.exchange(consumer, true, None, None, Duration::from_secs(20)).await.unwrap();
        }
        let HostExchange::Call { id: call_id, .. } = next else { panic!("{id}: missing round {index}: {next:?}") };
        let call = &serde_json::to_value(&next).unwrap()["call"];
        let kind = if round["label"] == "anthropic_http" { "toolRoundIntercepter" } else { "bodyIntercepter" };
        assert_eq!(call["kind"], kind, "{id}: round {index}");
        assert_eq!(call["label"], round["label"], "{id}: round {index}");
        assert_eq!(call["body"], round["body"], "{id}: interceptor input {index}");
        let answer = serde_json::from_value(json!({"id":call_id,"index":0,"last":true,"text":round["answer"]})).unwrap();
        next = port.exchange(consumer, true, Some(call_id), Some(answer), Duration::ZERO).await.unwrap();
    }
    assert!(matches!(next, HostExchange::Idle), "{id}: {next:?}");
}

fn assert_wire(server: &Server, family: &str, expected: &[Value], id: &str, streaming: bool) {
    let requests = server.requests();
    assert_eq!(requests.len(), expected.len(), "{id}: provider requests including retries");
    for (index, (request, body)) in requests.iter().zip(expected).enumerate() {
        assert_eq!(request.method, "POST", "{id}");
        if streaming { assert_eq!(request.header("content-type"), Some("application/json"), "{id}"); }
        match family {
            "gemini" if streaming => assert_eq!(request.path, "/v1beta/models/gemini-flash-latest:streamGenerateContent?key=synthetic-tool-families-key&alt=sse", "{id}"),
            "gemini" => assert_eq!(request.path, "/v1beta/models/gemini-flash-latest:generateContent?key=synthetic-tool-families-key", "{id}"),
            "anthropic" => {
                assert_eq!(request.path, "/v1/messages", "{id}");
                assert_eq!(request.header("x-api-key"), Some("synthetic-tool-families-key"), "{id}");
            }
            "responses" => {
                assert_eq!(request.path, "/v1/responses", "{id}");
                assert_eq!(request.header("authorization"), Some("Bearer synthetic-tool-families-key"), "{id}");
            }
            _ => unreachable!(),
        }
        assert_eq!(&serde_json::from_slice::<Value>(&request.body).unwrap(), body, "{id}: provider body {index}");
    }
}

fn assert_reopened(harness: &Harness, ticket: &Ticket, before: &[Value], expected: Phase, records: &Value, text: Option<&str>, id: &str) {
    let mut store = harness.store.open_native_job_store().unwrap();
    let status = service::resolve_owner(&mut store, ticket).unwrap();
    assert_eq!(status.phase, expected, "{id}");
    assert_eq!(store.generation_execution(ticket).unwrap().unwrap().dispatch_attempts, 1, "{id}: a tool round stays in one attempt");
    let chat = store.read_conversation("character", "conversation", None).unwrap().unwrap().value;
    let rows = chat["message"].as_array().unwrap();
    assert_eq!(rows.len(), before.len() + usize::from(text.is_some()), "{id}: output rows");
    assert_eq!(&rows[..before.len()], before, "{id}: previous rows");
    if let Some(text) = text {
        let row = rows.last().unwrap();
        assert_eq!(row["role"], "char", "{id}");
        assert_eq!(row["chatId"], status.message_id, "{id}");
        assert_eq!(row["generationInfo"]["generationId"], status.message_id, "{id}");
        assert_eq!(row["data"], text, "{id}: assistant text");
    }
    assert_eq!(&chat["toolCalls"], records, "{id}: reloaded tool records");
}

async fn family_ready(harness: &mut Harness, family: &str, server: &Server, hooks: bool) -> (super::ReadyOllama, Arc<HostPort>) {
    if hooks {
        let mut capture = output_host(false);
        capture.plugins = Some(PluginCapture { settled: true, body_intercepters: 1, ..Default::default() });
        harness.intent.host = Some(capture);
    }
    let mut ready = harness.ready().await;
    let origin = &server.origin;
    match family {
        "gemini" => ready.set_gemini_test_origin(origin),
        "anthropic" => ready.set_anthropic_test_url(format!("{origin}/v1/messages")),
        "responses" => ready.set_openai_direct_test_url(format!("{origin}/v1/responses")),
        other => panic!("unexpected tool family {other}"),
    }
    // A repeated 1d1 call would otherwise return the same roll and overwrite the same record.
    let tape = risunest_ir::rng::Tape::new(vec![0.0]);
    ready.attach_tools_with(crate::native_mcp::tests::standard().as_ref().clone(), Box::new(tape));
    let port = Arc::<HostPort>::default();
    ready.attach_host_port(|| Some(port.clone()));
    (ready, port)
}

async fn replay(first: &Value, result: &Value, family: &str, id: &str, stop: bool) {
    let mut replies: Vec<_> = result["replies"].as_array().unwrap().iter().map(reply).collect();
    if stop {
        replies.truncate(1);
        replies.push(Reply::HoldHeaders);
    }
    let server = serve(replies).await;
    let database = buffered_oracle_database(first, result, &server.origin);
    let streaming = database["useStreaming"] == true;
    let mut harness = setup_database(database);
    let rounds = result["rounds"].as_array().unwrap();
    let before = harness.messages();
    let (ready, port) = family_ready(&mut harness, family, &server, !rounds.is_empty()).await;
    let ticket = ready.ticket().clone();
    let task = harness.execute(ready);
    intercept(&port, rounds, id).await;
    if stop {
        while server.requests().len() < 2 { server.seen().await; }
        service::cancel_generation(&mut harness.store, &ticket).unwrap();
    }
    let execution = finish(task).await;
    let requests = result["requests"].as_array().unwrap();
    assert_wire(&server, family, if stop { &requests[..2] } else { requests }, id, streaming);
    let text = if stop { None } else { result["text"].as_str() };
    let expected = if stop { Phase::Cancelled } else if text.is_some() { Phase::Completed } else { Phase::Failed };
    assert_eq!(phase(&execution), expected, "{id}: {execution:?}");
    if !stop { assert_eq!(expected == Phase::Completed, result["returned"].as_bool().unwrap(), "{id}: send result"); }
    assert_eq!(execution.output.as_ref().map(|receipt| receipt.output_hash.clone()), text.map(|s| risunest_sync_wire::hash(s.as_bytes())), "{id}");
    assert_reopened(&harness, &ticket, &before, expected, &result["toolCalls"], text, id);
    let mut alerts = execution.tool_alerts;
    if let Some(diagnostic) = execution.diagnostic {
        let prefix = match diagnostic.prefix {
            Some("httpError") => result["httpError"].as_str().unwrap(),
            None => "",
            Some(other) => panic!("unexpected error prefix {other}"),
        };
        let message = String::from_utf16_lossy(diagnostic.message.as_deref().unwrap_or_default());
        alerts.push(format!("{prefix}{message}"));
    }
    if stop { assert!(alerts.is_empty(), "{id}: {alerts:?}"); }
    else { assert_eq!(json!(alerts), result["alerts"], "{id}: alerts"); }
}

#[tokio::test]
async fn streamed_gemini_and_responses_tool_rounds_match_typescript() {
    let (definitions, oracle) = stream_oracle();
    let recordings = oracle["cases"].as_array().unwrap();
    let first = &recordings[0]["result"];
    for (case, record) in definitions["cases"].as_array().unwrap().iter().zip(recordings) {
        let id = case["id"].as_str().unwrap();
        let family = case["family"].as_str().unwrap();
        assert_eq!(record["id"], id);
        replay(first, &record["result"], family, id, false).await;
    }
}

#[tokio::test]
async fn streamed_gemini_lua_distinguishes_an_empty_tool_prefix_from_an_empty_follow_up() {
    commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let (_, oracle) = stream_oracle();
    let cases = oracle["cases"].as_array().unwrap();
    let call = json!({"functionCall":{"id":"call_1","name":"rollDice","args":{"notation":"1d1"}}});
    let frame = json!({"candidates":[{"content":{"role":"model","parts":[call]}}]});
    let code = r#"listenEdit("editOutput", function(id, value, meta)
        return value .. "[" .. getFullChat(id)[meta.index + 1].data .. "]"
    end)"#;
    // The first preview is empty before Lua. Only an accepted follow-up supplies another empty value.
    for (id, expected) in [("gemini-stream-empty", "[[]]"), ("gemini-stream-failure", "[]")] {
        let result = &cases.iter().find(|case| case["id"] == id).unwrap()["result"];
        let first = reply(&json!({"status":200,"body":format!("data: {frame}\n\n")}));
        let server = serve(vec![first, reply(&result["replies"][1])]).await;
        let mut database = buffered_oracle_database(&cases[0]["result"], result, &server.origin);
        database["rememberToolUsage"] = json!(false);
        database["characters"][0]["triggerscript"] = json!([{
            "type":"manual","comment":"","conditions":[],"effect":[{"type":"triggerlua","code":code}]
        }]);
        let mut harness = setup_database(database);
        harness.intent.host = Some(output_host(false));
        let before = harness.messages();
        let records = harness.conversation()["toolCalls"].clone();
        let (ready, _port) = family_ready(&mut harness, "gemini", &server, false).await;
        let ticket = ready.ticket().clone();
        let execution = finish(harness.execute(ready)).await;
        assert_eq!(phase(&execution), Phase::Completed, "{id}: {execution:?}");
        assert_reopened(&harness, &ticket, &before, Phase::Completed, &records, Some(expected), id);
    }
}

async fn replay_family(family: &str) {
    let (definitions, oracle) = oracle();
    let recordings = oracle["cases"].as_array().unwrap();
    for id in [family, &format!("{family}-failure")] {
        let index = definitions["cases"].as_array().unwrap().iter().position(|case| case["id"] == id).unwrap();
        assert_eq!(definitions["cases"][index]["family"], family);
        assert_eq!(recordings[index]["id"], id);
        let result = &recordings[index]["result"];
        replay(&recordings[0]["result"], result, family, id, false).await;
        if family != "responses" && id != family {
            replay(&recordings[0]["result"], result, family, id, true).await;
        }
    }
}

#[tokio::test]
async fn buffered_gemini_tool_rounds_match_typescript() { replay_family("gemini").await; }

#[tokio::test]
async fn buffered_anthropic_tool_rounds_match_typescript() { replay_family("anthropic").await; }

#[tokio::test]
async fn streamed_tool_header_retries_keep_the_same_call_and_answer() {
    let (_, oracle) = stream_oracle();
    let cases = oracle["cases"].as_array().unwrap();
    for family in ["gemini", "responses"] {
        let id = format!("{family}-stream");
        let mut result = cases.iter().find(|case| case["id"] == id).unwrap()["result"].clone();
        let first = &result["replies"][0];
        let call = if family == "responses" {
            // Split the echoed credential in the late function_call item across HTTP chunks.
            let body = first["body"].as_str().unwrap().replace("call_1", "call_1-synthetic-tool-families-key");
            let (head, tail) = body.split_at(body.find("families-key").unwrap());
            // Both interceptor JSON strings and the persisted marker reference the same call ID.
            result = serde_json::from_str(&result.to_string().replace("call_1", "call_1-[redacted]")).unwrap();
            Reply::EventStream { content_type: Some("text/event-stream"), interrupted: false,
                steps: vec![(head.as_bytes().to_vec(), None), (tail.as_bytes().to_vec(), None)] }
        } else {
            reply(first)
        };
        let busy = reply(&json!({"status":503,"body":{"error":{"message":"Synthetic busy."}}}));
        let server = serve(vec![call, busy, reply(&result["replies"][1])]).await;
        let mut database = buffered_oracle_database(&cases[0]["result"], &result, &server.origin);
        database["requestRetrys"] = json!(1);
        let mut harness = setup_database(database);
        let before = harness.messages();
        let (ready, port) = family_ready(&mut harness, family, &server, true).await;
        let ticket = ready.ticket().clone();
        let task = harness.execute(ready);
        let rounds = result["rounds"].as_array_mut().unwrap();
        rounds.insert(1, rounds[1].clone());
        intercept(&port, rounds, &id).await;
        let execution = finish(task).await;
        assert_eq!(phase(&execution), Phase::Completed, "{id}: {execution:?}");
        assert!(execution.diagnostic.is_none() && execution.tool_alerts.is_empty(), "{id}: {execution:?}");
        let requests = result["requests"].as_array_mut().unwrap();
        requests.insert(1, requests[1].clone());
        assert_wire(&server, family, requests, &id, true);
        let sent = server.requests();
        assert_eq!(sent[1].body, sent[2].body, "{id}: retry bytes");
        assert_reopened(&harness, &ticket, &before, Phase::Completed, &result["toolCalls"], result["text"].as_str(), &id);
    }
}

#[tokio::test]
async fn buffered_gemini_charset_retry_replays_only_the_overloaded_request() {
    let (_, captures) = oracle();
    let cases = captures["cases"].as_array().unwrap();
    let gemini = &cases.iter().find(|case| case["id"] == "gemini").unwrap()["result"];
    let replies = &gemini["replies"];
    let mut rejected = replies[2].clone();
    rejected["body"]["candidates"][0]["content"]["parts"][0]["text"] = json!("거절");
    let server = serve(vec![reply(&replies[0]), reply(&rejected), reply(&replies[1]), reply(&replies[2])]).await;
    let mut database = buffered_oracle_database(&cases[0]["result"], gemini, &server.origin);
    database["banCharacterset"] = json!(["Hang"]);
    database["requestRetrys"] = json!(0);
    database["antiServerOverloads"] = json!(true);
    let mut harness = setup_database(database);
    let mut capture = output_host(false);
    capture.plugins = Some(PluginCapture { settled: true, replacer_before_request: 1, ..Default::default() });
    harness.intent.host = Some(capture);
    let (ready, port) = family_ready(&mut harness, "gemini", &server, false).await;
    let task = harness.execute(ready);
    let consumer = uuid::Uuid::new_v4();
    for (sent, text) in [(0, "Roll."), (2, "Retry.")] {
        let call = port.exchange(consumer, true, None, None, Duration::from_secs(20)).await.unwrap();
        let HostExchange::Call { id, .. } = call else { panic!("missing Gemini beforeRequest: {call:?}") };
        assert_eq!(serde_json::to_value(&call).unwrap()["call"]["kind"], "replacerBeforeRequest");
        assert_eq!(server.requests().len(), sent);
        let result = json!({"ok":true,"value":[{"role":"user","content":text}]});
        let answer = serde_json::from_value(json!({"id":id,"index":0,"last":true,"text":result.to_string()})).unwrap();
        assert!(matches!(port.exchange(consumer, true, Some(id), Some(answer), Duration::ZERO).await.unwrap(), HostExchange::Idle));
    }
    let execution = tokio::select! {
        done = finish(task) => done,
        Ok(HostExchange::Call { .. }) = port.exchange(consumer, true, None, None, Duration::from_secs(60)) =>
            panic!("Gemini overload repeated beforeRequest"),
    };
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    let requests = server.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[2].path, requests[3].path);
    assert_eq!(requests[2].body, requests[3].body);
    let retry: Value = serde_json::from_slice(&requests[2].body).unwrap();
    assert_eq!(retry["contents"], json!([{"role":"user","parts":[{"text":"Retry."}]}]));
    assert_eq!(harness.conversation()["toolCalls"], gemini["toolCalls"]);
    assert_eq!(harness.messages().last().unwrap()["data"], replies[2]["body"]["candidates"][0]["content"]["parts"][0]["text"]);
}

#[tokio::test]
async fn buffered_anthropic_retries_truncated_json_only_before_a_tool_and_redacts_the_call() {
    const KEY: &str = "synthetic-claude-override";
    let (_, captures) = oracle();
    let cases = captures["cases"].as_array().unwrap();
    let claude = &cases.iter().find(|case| case["id"] == "anthropic").unwrap()["result"];
    let mut call = claude["replies"][0].clone();
    call["body"]["content"][0]["text"] = json!(format!("synthetic-route {KEY}"));
    call["body"]["content"][1]["input"]["notation"] = json!(format!("1d1 {KEY}"));

    for (retries, expected_status, count) in [(2, 502, 3), (0, 503, 1)] {
        let server = serve(vec![
            Reply::Respond { status: "503 Service Unavailable", body: br#"{"error":"#.to_vec() },
            reply(&call),
            Reply::Respond { status: "502 Bad Gateway", body: br#"{"error":"#.to_vec() },
        ]).await;
        let mut database = buffered_oracle_database(&cases[0]["result"], claude, &server.origin);
        database["requestRetrys"] = json!(retries);
        database["applyAdditionalParamsToAll"] = json!(true);
        database["additionalParams"] = json!([["header::x-api-key", KEY], ["header::x-route", "synthetic-route"]]);
        let mut harness = setup_database(database);
        let before = harness.messages();
        let mut ready = harness.ready().await;
        ready.set_anthropic_test_url(format!("{}/v1/messages", server.origin));
        ready.attach_tools(crate::native_mcp::tests::standard().as_ref().clone());
        let ticket = ready.ticket().clone();
        let execution = finish(harness.execute(ready)).await;
        let requests = server.requests();
        assert_eq!(requests.len(), count, "retries={retries}: {execution:?}");
        assert_eq!(phase(&execution), Phase::Failed);
        let diagnostic = execution.diagnostic.unwrap();
        let failure = diagnostic.failure;
        assert_eq!((failure.category.as_str(), failure.stage.as_deref(), failure.detail.as_deref(), failure.http_status),
            ("decode", Some("buffered-json"), Some("invalid-json"), Some(expected_status)));
        assert_eq!(String::from_utf16_lossy(&diagnostic.message.unwrap()), format!("HTTP {expected_status} returned invalid JSON"));
        assert_eq!(harness.messages(), before);
        if retries == 0 { continue; }

        assert_eq!(requests[0].body, requests[1].body);
        for request in &requests {
            assert_eq!(request.header("x-api-key"), Some(KEY));
            assert_eq!(request.header("x-route"), Some("synthetic-route"));
        }
        let body: Value = serde_json::from_slice(&requests[2].body).unwrap();
        let messages = body["messages"].as_array().unwrap();
        let blocks = &messages[messages.len() - 2]["content"];
        assert_eq!(blocks[0]["text"], "synthetic-route [redacted]");
        assert_eq!(blocks[1]["input"]["notation"], "1d1 [redacted]");
        let rolled = "Rolled 1d1 [redacted]: 1 (Details: 1d1: [1] = 1)";
        assert_eq!(messages.last().unwrap()["content"][0]["content"][0]["text"], rolled);

        let mut store = harness.store.open_native_job_store().unwrap();
        assert_eq!(store.generation_execution(&ticket).unwrap().unwrap().dispatch_attempts, 2);
        let chat = store.read_conversation("character", "conversation", None).unwrap().unwrap().value;
        let mut records = claude["toolCalls"].clone();
        records["call_1"]["call"]["arg"]["notation"] = json!("1d1 [redacted]");
        records["call_1"]["response"][0]["text"] = json!(rolled);
        assert_eq!(chat["toolCalls"], records);
    }
}

#[tokio::test]
async fn anthropic_resolves_implicit_risu_access_without_advertising_it() {
    anthropic_risu_access(false).await;
    anthropic_risu_access(true).await;
}

async fn anthropic_risu_access(explicit: bool) {
    let (_, captures) = oracle();
    let cases = captures["cases"].as_array().unwrap();
    let claude = &cases.iter().find(|case| case["id"] == "anthropic").unwrap()["result"];
    let listed = "risu-get-character-info";
    let name = if explicit { "stale-tool" } else { listed };
    let (response, answer) = if explicit {
        ("Tool stale-tool not found on any MCP", "Unavailable.")
    } else {
        ("Synthetic character", "Found.")
    };
    let mut call = claude["replies"][0].clone();
    call["body"]["content"][0]["text"] = json!("Looking up.");
    call["body"]["content"][1]["name"] = json!(name);
    call["body"]["content"][1]["input"] = json!({"id":""});
    let mut done = claude["replies"][1].clone();
    done["body"]["content"][0]["text"] = json!(answer);
    let server = serve(vec![reply(&call), reply(&done)]).await;
    let mut database = buffered_oracle_database(&cases[0]["result"], claude, &server.origin);
    if explicit {
        database["modules"][0]["mcp"]["url"] = json!("internal:risuai");
    } else {
        database["enabledModules"] = json!([]);
    }
    let mut harness = setup_database(database);
    let mut capture = output_host(false);
    capture.page_calls = true;
    harness.intent.host = Some(capture);
    let before = harness.messages();
    let mut ready = harness.ready().await;
    ready.set_anthropic_test_url(format!("{}/v1/messages", server.origin));
    ready.attach_tools(crate::native_mcp::tests::standard().as_ref().clone());
    let port = Arc::new(HostPort::for_page(Default::default()).with_mcp());
    ready.attach_host_port(|| Some(port.clone()));
    let ticket = ready.ticket().clone();
    let task = harness.execute(ready);
    let consumer = uuid::Uuid::new_v4();
    let result = json!([{"type":"text","text":response}]);
    let finished = finish(task);
    tokio::pin!(finished);
    let mut next = HostExchange::Idle;
    let execution = loop {
        if matches!(next, HostExchange::Idle) {
            next = tokio::select! {
                execution = &mut finished => break execution,
                reply = port.exchange(consumer, true, None, None, Duration::from_secs(20)) => reply.unwrap(),
            };
        }
        if matches!(next, HostExchange::Closed) { break finished.await; }
        let HostExchange::Call { id, .. } = next else { panic!("expected RisuAccess: {next:?}") };
        let request = &serde_json::to_value(&next).unwrap()["call"];
        assert_eq!(request["entry"], "internal:risuai");
        let value = match request["action"].as_str() {
            Some("initialize") => json!(true),
            Some("list") => json!([{"name":listed,"description":"Character info","inputSchema":{"type":"object"}}]),
            Some("call") if !explicit => {
                assert_eq!(request["name"], listed);
                assert_eq!(request["arguments"], json!({"id":""}));
                result.clone()
            }
            _ => panic!("unexpected RisuAccess action: {request:?}"),
        };
        let reply = json!({"ok":true,"value":value});
        let part = serde_json::from_value(json!({"id":id,"index":0,"last":true,"text":reply.to_string()})).unwrap();
        next = port.exchange(consumer, true, Some(id), Some(part), Duration::ZERO).await.unwrap();
    };
    assert_eq!(phase(&execution), Phase::Completed, "explicit={explicit}: {execution:?}");
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let first: Value = serde_json::from_slice(&requests[0].body).unwrap();
    if explicit {
        assert_eq!(first["tools"][0]["name"], listed);
    } else {
        assert!(first["tools"].as_array().is_none_or(Vec::is_empty), "implicit RisuAccess advertised");
    }
    let follow: Value = serde_json::from_slice(&requests[1].body).unwrap();
    let last = follow["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(last["content"][0]["tool_use_id"], "call_1");
    assert_eq!(last["content"][0]["content"], result);
    let records = json!({"call_1":{"call":{"id":"call_1","name":name,"arg":{"id":""}},"response":result}});
    let text = format!("<tool_call>call_1\u{f100}{name}</tool_call>\n\n{answer}");
    assert_reopened(&harness, &ticket, &before, Phase::Completed, &records, Some(&text), name);
}

#[tokio::test]
async fn anthropic_charset_retry_keeps_the_offer_without_repeating_the_tool() {
    let (_, captures) = oracle();
    let cases = captures["cases"].as_array().unwrap();
    let claude = &cases.iter().find(|case| case["id"] == "anthropic").unwrap()["result"];
    let mut rejected = claude["replies"][1].clone();
    rejected["body"]["content"][0]["text"] = json!("거절");
    for repeated in [false, true] {
        let retry = if repeated { 0 } else { 1 };
        let server = serve(vec![reply(&claude["replies"][0]), reply(&rejected), reply(&claude["replies"][retry])]).await;
        let mut database = buffered_oracle_database(&cases[0]["result"], claude, &server.origin);
        database["banCharacterset"] = json!(["Hang"]);
        database["requestRetrys"] = json!(0);
        let mut harness = setup_database(database);
        let before = harness.messages();
        let (ready, _) = family_ready(&mut harness, "anthropic", &server, false).await;
        let ticket = ready.ticket().clone();
        let execution = finish(harness.execute(ready)).await;
        let requests = server.requests();
        assert_eq!(requests.len(), 3, "repeated={repeated}: {execution:?}");
        assert_eq!(requests[2].body, requests[0].body, "retry must retain the original prompt and tools");
        let first: Value = serde_json::from_slice(&requests[0].body).unwrap();
        let retry: Value = serde_json::from_slice(&requests[2].body).unwrap();
        assert_eq!(first["tools"][0]["name"], "rollDice");
        assert_eq!(retry["tools"], first["tools"]);
        assert_eq!(retry["messages"], first["messages"]);
        assert_eq!(harness.store.generation_execution(&ticket).unwrap().unwrap().dispatch_attempts, 2);
        assert_eq!(harness.conversation()["toolCalls"], claude["toolCalls"]);
        if repeated {
            assert_eq!(phase(&execution), Phase::Failed, "{execution:?}");
            assert_eq!(execution.diagnostic.unwrap().failure.detail.as_deref(), Some("unexpected-tool-use"));
            assert_eq!(harness.messages(), before);
        } else {
            assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
            let messages = harness.messages();
            let answer = &messages.last().unwrap()["data"];
            assert_eq!(answer, &claude["replies"][1]["body"]["content"][0]["text"]);
            assert_eq!(answer, "You rolled 1.");
        }
    }
}

#[tokio::test]
async fn buffered_responses_tool_rounds_match_typescript() { replay_family("responses").await; }

#[tokio::test]
async fn responses_masks_echoed_authorization_before_interception_retry_and_history() {
    let (_, oracle) = oracle();
    let cases = oracle["cases"].as_array().unwrap();
    let mut result = cases.iter().find(|case| case["id"] == "responses").unwrap()["result"].clone();
    let output = &mut result["replies"][0]["body"]["output"];
    output[0]["content"][0]["text"] = json!("Let me roll. synthetic-tool-families-key");
    output[1]["arguments"] = json!(r#"{"notation":"1d1 synthetic\u002dtool-families-key"}"#);

    let args = r#"{"notation":"1d1 [redacted]"}"#;
    let rolled = "Rolled 1d1 [redacted]: 1 (Details: 1d1: [1] = 1)";
    let start = result["requests"][0]["input"].as_array().unwrap().len();
    for index in 1..result["requests"].as_array().unwrap().len() {
        let request = &mut result["requests"][index];
        request["input"][start]["content"][0]["text"] = json!("Let me roll. [redacted]");
        request["input"][start + 1]["arguments"] = json!(args);
        request["input"][start + 2]["output"] = json!(rolled);
        let answer = json!({"ok":true,"value":request}).to_string();
        let input = request["input"].clone();
        result["rounds"][index]["body"]["input"] = input;
        result["rounds"][index]["answer"] = json!(answer);
    }
    result["toolCalls"]["call_1"]["call"]["arg"] = json!(args);
    result["toolCalls"]["call_1"]["response"][0]["text"] = json!(rolled);
    result["text"] = json!("Let me roll. [redacted]\n\n<tool_call>call_1\u{f100}rollDice</tool_call>\n\n\n\nYou rolled 1.");
    replay(&cases[0]["result"], &result, "responses", "responses-auth-echo", false).await;
}

// Other provider cases contain isolated surrogates. Decode only the empty-tools exchange.
fn empty_case(bytes: &[u8]) -> Value {
    #[derive(serde::Deserialize)]
    struct Cases { cases: Vec<Box<serde_json::value::RawValue>> }
    #[derive(serde::Deserialize)]
    struct Id { id: String }
    let cases: Cases = serde_json::from_slice(bytes).unwrap();
    let row = cases.cases.iter().find(|row| serde_json::from_str::<Id>(row.get()).unwrap().id == "tools-empty").unwrap();
    serde_json::from_str(row.get()).unwrap()
}

async fn malformed_follow_up(family: &str, status: &'static str, expected_status: u16) {
    let (_, oracle) = oracle();
    let cases = oracle["cases"].as_array().unwrap();
    let id = format!("{family}-failure");
    let result = &cases.iter().find(|case| case["id"] == id).unwrap()["result"];
    let mut replies: Vec<_> = result["replies"].as_array().unwrap().iter().map(reply).collect();
    // Echo the wire credential where a JSON parser might quote only its first few characters.
    *replies.last_mut().unwrap() = Reply::Respond { status, body: b"synthetic-tool-families-key".to_vec() };
    let server = serve(replies).await;
    let mut harness = setup_database(buffered_oracle_database(&cases[0]["result"], result, &server.origin));
    let before = harness.messages();
    let (ready, _port) = family_ready(&mut harness, family, &server, false).await;
    let ticket = ready.ticket().clone();
    let execution = finish(harness.execute(ready)).await;
    assert_wire(&server, family, result["requests"].as_array().unwrap(), &id, false);
    assert_eq!(phase(&execution), Phase::Failed, "{id}: {execution:?}");
    let diagnostic = execution.diagnostic.unwrap();
    let failure = diagnostic.failure;
    assert_eq!((failure.category.as_str(), failure.stage.as_deref(), failure.http_status),
        ("decode", Some("buffered-json"), Some(expected_status)));
    let message = String::from_utf16_lossy(&diagnostic.message.unwrap());
    assert!(!message.is_empty());
    assert!(!message.contains("synthetic-"), "{id}: credential prefix in JSON diagnostic");
    assert_reopened(&harness, &ticket, &before, Phase::Failed, &result["toolCalls"], None, &id);
}

#[tokio::test]
async fn buffered_responses_invalid_json_keeps_the_credential_out_of_the_diagnostic() {
    malformed_follow_up("responses", "502 Bad Gateway", 502).await;
}

#[tokio::test]
async fn buffered_gemini_invalid_json_keeps_the_credential_out_of_the_diagnostic() {
    malformed_follow_up("gemini", "200 OK", 200).await;
}

#[tokio::test]
async fn buffered_gemini_follow_up_disconnect_has_no_http_status() {
    let (_, recordings) = oracle();
    let result = &recordings["cases"][0]["result"];
    // The loopback server closes the second request without returning headers.
    let server = serve(vec![reply(&result["replies"][0])]).await;
    let mut harness = setup_database(buffered_oracle_database(result, result, &server.origin));
    let before = harness.messages();
    let mut ready = harness.ready().await;
    ready.set_gemini_test_origin(&server.origin);
    ready.attach_tools(crate::native_mcp::tests::standard().as_ref().clone());
    let ticket = ready.ticket().clone();
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Failed, "{execution:?}");
    assert_eq!(server.requests().len(), 2);
    let failure = execution.diagnostic.unwrap().failure;
    assert_eq!(failure.http_status, None);
    assert_eq!(harness.evidence(&ticket).failure, Some(failure));
    assert_reopened(&harness, &ticket, &before, Phase::Failed, &result["toolCalls"], None, "gemini-disconnect");
}

#[tokio::test]
async fn buffered_gemini_answers_unknown_calls_without_selected_tools() {
    let mut case = empty_case(include_bytes!("../../../tests/fixtures/rust-core/providers/tools/google.cases.json"));
    let expected = &empty_case(include_bytes!("../../../tests/fixtures/rust-core/providers/tools/google.expected.json"))["result"];
    let sent = |index: usize| serde_json::from_str::<Value>(expected["trace"][index]["send"]["body"].as_str().unwrap()).unwrap();
    let initial = sent(0)["contents"].as_array().unwrap().len();
    let mut continued = sent(1);
    let (_, previews) = buffered_oracle(
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/previews/preview.cases.json"),
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/previews/preview.expected.json"),
    );
    let cases = previews["cases"].as_array().unwrap();
    let proxy = &cases.iter().find(|case| case["id"] == "gemini-reverse-proxy").unwrap()["result"];
    let key = proxy["database"]["preset"]["proxyKey"].as_str().unwrap();
    let bearer = "synthetic-gemini-bearer";
    let api_key = "synthetic-google-header";
    let trace = "synthetic-public-trace";
    case["replies"][0]["json"]["candidates"][0]["content"]["parts"][1]["functionCall"]["args"]["echo"] =
        json!([bearer, api_key, key, trace]);
    continued["contents"][initial]["parts"][1]["functionCall"]["args"]["echo"] =
        json!(["[redacted]", "[redacted]", "[redacted]", trace]);
    let extra = &continued["contents"].as_array().unwrap()[initial..];
    let replies = case["replies"].as_array().unwrap();
    let server = serve(replies.iter().map(|item| openai_oracle_reply(&json!({"kind":"json","body":item["json"]}))).collect()).await;
    let mut database = buffered_oracle_database(&cases[0]["result"], proxy, &server.origin);
    let declaration = json!([{"functionDeclarations":[{"name":"synthetic_lookup"}]}]);
    database["botPresets"][0]["forceReplaceUrl"] = json!(format!("{}/fixture/gemini", server.origin));
    let authorization = format!("Bearer {bearer}");
    database["additionalParams"] = json!([
        ["tools", format!("json::{declaration}")], ["header::Authorization", authorization],
        ["header::x-goog-api-key", api_key], ["header::X-Trace", trace]
    ]);
    let mut harness = setup_database(database);
    let before = harness.messages();
    let records = harness.conversation()["toolCalls"].clone();
    let mut ready = harness.ready().await;
    ready.set_gemini_test_origin(&server.origin);
    ready.attach_tools(crate::native_mcp::tests::standard().as_ref().clone());
    let ticket = ready.ticket().clone();
    let execution = finish(harness.execute(ready)).await;
    let requests = server.requests();
    assert_eq!(requests.len(), replies.len(), "empty Gemini session: {execution:?}");
    for request in &requests {
        assert!(request.path.ends_with(&format!("?key={key}")));
        assert_eq!(request.header("authorization"), Some(authorization.as_str()));
        assert_eq!(request.header("x-goog-api-key"), Some(api_key));
        assert_eq!(request.header("x-trace"), Some(trace));
    }
    let mut body = proxy["body"]["body"].clone();
    body["tools"] = declaration;
    assert_eq!(serde_json::from_slice::<Value>(&requests[0].body).unwrap(), body);
    body["contents"].as_array_mut().unwrap().extend_from_slice(extra);
    assert_eq!(serde_json::from_slice::<Value>(&requests[1].body).unwrap(), body);
    assert_eq!(requests[1].path, requests[0].path);
    let text = expected["outcome"]["result"].as_str().unwrap();
    assert_eq!(execution.output.unwrap().output_hash, risunest_sync_wire::hash(text.as_bytes()));
    assert_reopened(&harness, &ticket, &before, Phase::Completed, &records, Some(text), "tools-empty");
}

#[tokio::test]
async fn buffered_responses_answers_unknown_calls_without_selected_tools() {
    let case = empty_case(include_bytes!("../../../tests/fixtures/rust-core/providers/tools/responses.cases.json"));
    let expected = &empty_case(include_bytes!("../../../tests/fixtures/rust-core/providers/tools/responses.expected.json"))["result"];
    let sent = |index: usize| serde_json::from_str::<Value>(expected["trace"][index]["send"]["body"].as_str().unwrap()).unwrap();
    let initial = sent(0)["input"].as_array().unwrap().len();
    let continued = sent(1);
    let extra = &continued["input"].as_array().unwrap()[initial..];

    let (_, previews) = buffered_oracle(
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/previews/preview.cases.json"),
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/previews/preview.expected.json"),
    );
    let cases = previews["cases"].as_array().unwrap();
    let proxy = &cases.iter().find(|case| case["id"] == "reverse-proxy-responses").unwrap()["result"];
    for start in [0, 1] {
        let replies = &case["replies"].as_array().unwrap()[start..];
        let server = serve(replies.iter().map(|item| openai_oracle_reply(&json!({"kind":"json","body":item["json"]}))).collect()).await;
        let mut database = buffered_oracle_database(&cases[0]["result"], proxy, &server.origin);
        database["botPresets"][0]["forceReplaceUrl"] = json!(format!("risu::{}/v1?region=test", server.origin));
        let mut harness = setup_database(database);
        let before = harness.messages();
        let records = harness.conversation()["toolCalls"].clone();
        let mut ready = harness.ready().await;
        ready.attach_tools(crate::native_mcp::tests::standard().as_ref().clone());
        let ticket = ready.ticket().clone();
        let execution = finish(harness.execute(ready)).await;
        let requests = server.requests();
        assert_eq!(requests.len(), replies.len(), "empty Responses session, start {start}: {execution:?}");
        let mut body = proxy["body"]["body"].clone();
        assert!(body.get("tools").is_none());
        assert_eq!(serde_json::from_slice::<Value>(&requests[0].body).unwrap(), body);
        let text = if start == 0 {
            body["input"].as_array_mut().unwrap().extend_from_slice(extra);
            assert_eq!(serde_json::from_slice::<Value>(&requests[1].body).unwrap(), body);
            expected["outcome"]["result"].as_str().unwrap()
        } else {
            replies[0]["json"]["output"][0]["content"][0]["text"].as_str().unwrap()
        };
        assert_reopened(&harness, &ticket, &before, Phase::Completed, &records, Some(text), "tools-empty");
    }
}


#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_during_responses_follow_up_proves_the_record_without_an_output_row() {
    use crate::persistent_store::PersistentStoreState;
    use tauri::Manager;

    let (_, oracle) = oracle();
    let cases = oracle["cases"].as_array().unwrap();
    let result = &cases.iter().find(|case| case["id"] == "responses-failure").unwrap()["result"];
    let server = serve(vec![reply(&result["replies"][0]), Reply::HoldHeaders]).await;
    let harness = setup_database(buffered_oracle_database(&cases[0]["result"], result, &server.origin));
    let before = harness.messages();
    let app = crate::test_app::mock_app();
    app.manage(crate::native_mcp::tests::standard().as_ref().clone());
    app.manage(PersistentStoreState::with_test_store(harness.store.open_native_job_store().unwrap()));
    app.manage(commands::OpenAiTestUrl(format!("{}/v1/responses", server.origin)));
    commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let target = &harness.intent.target;
    let request = serde_json::from_value(json!({
        "characterId":"character","conversationId":"conversation","effectivePresetId":"preset-a",
        "expectedRevision":target.expected_revision,"libraryIdentity":target.library_identity,"bindingAuthority":target.binding_authority,
        "intent":{"kind":"ordinary"}
    })).unwrap();
    let handle = || app.handle().clone();
    let reservation = commands::reserve(handle(), request).await.unwrap();
    let commands::Reservation::Ticket { ticket, .. } = reservation else { panic!("{reservation:?}") };
    commands::execute(handle(), ticket.clone()).await.unwrap();
    while server.requests().len() < 2 { server.seen().await; }
    commands::cancel(handle(), ticket.clone(), CancelReason::User).await.unwrap();
    let terminal = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let status = commands::status(handle(), ticket.clone(), Some(1000)).await.unwrap();
            if status.phase.terminal() { break status; }
        }
    }).await.unwrap();
    assert_eq!(terminal.phase, Phase::Cancelled, "{terminal:?}");
    assert!(terminal.tool_alerts.is_empty());
    let proof = commands::proof(handle(), ticket.clone(), None).await.unwrap();
    let key = UnitKey::new(&["conversation", "character", "conversation", "toolCalls"]).unwrap();
    assert!(proof.affected_unit_keys.iter().any(|affected| affected == key.as_str()), "missing tool record in proof: {proof:?}");
    assert!(proof.output_message_id.is_none() && proof.receipts.output.is_none());
    assert_wire(&server, "responses", &result["requests"].as_array().unwrap()[..2], "stop", false);
    assert_reopened(&harness, &ticket, &before, Phase::Cancelled, &result["toolCalls"], None, "stop");
}

async fn held_stream_follow_up(family: &str, restart: Option<&str>) {
    let (_, oracle) = stream_oracle();
    let cases = oracle["cases"].as_array().unwrap();
    let id = format!("{family}-stream-failure");
    let result = &cases.iter().find(|case| case["id"] == id.as_str()).unwrap()["result"];
    // A rejected follow-up leaves the same text visible as pending headers, but raises an alert.
    let text = result["text"].as_str().unwrap();
    let server = serve(vec![reply(&result["replies"][0]), Reply::HoldHeaders]).await;
    let mut harness = setup_database(buffered_oracle_database(&cases[0]["result"], result, &server.origin));
    let before = harness.messages();
    let (ready, _port) = family_ready(&mut harness, family, &server, false).await;
    let ticket = ready.ticket().clone();
    let mut limits = super::OwnerLimits::production();
    if restart.is_some() { limits.stream_checkpoint_interval = Duration::from_millis(10); }
    let task = harness.execute_with(ready, limits);
    while server.requests().len() < 2 { server.seen().await; }
    let live = super::owner::stream_output(&super::owner::scope(&harness.store).unwrap(), &ticket).unwrap();
    assert_eq!(live.newest().as_deref(), Some(text), "{family}: before follow-up headers");

    let expected = if let Some(test) = restart {
        let (sequence, _, _) = live.checkpoint_snapshot().unwrap();
        assert_eq!(super::wait_for_partial(&harness.store, &ticket, sequence).await, text);
        super::interrupt_and_restart(module_path!(), test, &harness, &ticket, task).await;
        Phase::Interrupted
    } else {
        let stopped = service::cancel_generation(&mut harness.store, &ticket).unwrap();
        assert_eq!(stopped.checkpoint.0, 1, "{family}: Stop commits the visible reply");
        let execution = finish(task).await;
        assert_eq!(phase(&execution), Phase::Cancelled, "{family}: {execution:?}");
        assert!(execution.tool_alerts.is_empty() && execution.diagnostic.is_none(), "{family}: {execution:?}");
        assert_eq!(execution.output.unwrap().output_hash, risunest_sync_wire::hash(text.as_bytes()), "{family}");
        Phase::Cancelled
    };
    assert_reopened(&harness, &ticket, &before, expected, &result["toolCalls"], Some(text), &id);
    assert_wire(&server, family, result["requests"].as_array().unwrap(), &id, true);
}

#[tokio::test]
async fn streamed_tool_stop_keeps_the_visible_text_and_record_while_headers_are_pending() {
    for family in ["responses", "gemini"] { held_stream_follow_up(family, None).await; }
}

#[tokio::test]
async fn streamed_responses_recovers_the_checkpointed_tool_marker_and_record_after_restart() {
    let test = "streamed_responses_recovers_the_checkpointed_tool_marker_and_record_after_restart";
    if super::recover_interrupted_child(test) { return; }
    held_stream_follow_up("responses", Some(test)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn review_a_tool_round_beside_a_handler() {
    commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let (_, oracle) = stream_oracle();
    let cases = oracle["cases"].as_array().unwrap();
    let result = &cases.iter().find(|case| case["id"] == "gemini-stream-empty").unwrap()["result"];
    let event = |part: Value| format!("data: {}\n\n", json!({"candidates":[{"content":{"role":"model","parts":[part]}}]})).into_bytes();
    let later = |ms: u64| { let gate = Arc::new(tokio::sync::Notify::new());
        tokio::spawn({ let gate = gate.clone(); async move { tokio::time::sleep(Duration::from_millis(ms)).await; gate.notify_one(); } }); Some(gate) };
    let code = r#"listenEdit("editOutput", function(id, value) sleep(id, 900):await() return value .. " (edited)" end)"#;
    for stop in [None, Some(false), Some(true)] {
        let kind = Some("text/event-stream");
        let first = Reply::EventStream { content_type: kind, interrupted: false, steps: vec![(event(json!({"text":"Rolling."})), None),
            (event(json!({"functionCall":{"id":"call_1","name":"rollDice","args":{"notation":"1d1"}}})), later(400))] };
        let second = Reply::EventStream { content_type: kind, interrupted: false, steps: vec![(event(json!({"text":" Done."})), None)] };
        let server = serve(vec![first, second]).await;
        let mut database = buffered_oracle_database(&cases[0]["result"], result, &server.origin);
        database["rememberToolUsage"] = json!(false);
        database["characters"][0]["triggerscript"] = json!([{
            "type":"manual","comment":"","conditions":[],"effect":[{"type":"triggerlua","code":code}]}]);
        let mut harness = setup_database(database);
        harness.intent.host = Some(output_host(false));
        let (ready, _port) = family_ready(&mut harness, "gemini", &server, false).await;
        let ticket = ready.ticket().clone();
        let task = harness.execute(ready);
        server.seen().await;
        let live = super::owner::stream_output(&super::owner::scope(&harness.store).unwrap(), &ticket).unwrap();
        let page = super::review::screen(&live);
        let mut waited = Duration::ZERO;
        if let Some(on_screen) = stop {
            tokio::time::sleep(Duration::from_millis(650)).await;
            if !on_screen { page.abort(); }
            let pressed = std::time::Instant::now();
            live.stop(on_screen, super::owner::STREAM_STOP_LIMIT).await;
            waited = pressed.elapsed();
            service::cancel_generation(&mut harness.store, &ticket).unwrap();
        }
        let execution = finish(task).await;
        println!("REVIEW tools stop={stop:?}: waited {waited:?} requests {} {:?} {:?} stored={} seen={:?}", server.requests().len(), phase(&execution),
            execution.diagnostic.as_ref().map(|value| value.failure.clone()), super::review::stored(&harness), page.await.ok());
    }
}
