use super::{
    after_segment, begin_receive, buffered_oracle, buffered_oracle_database, finish, finish_receive, gated, loopback::Server, owner, phase, restart_during_receive, serve, service, setup_database, CancelReason, Command,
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

fn graphmem_database(origin: &str) -> Value {
    let (first, dice) = case("dice");
    let mut db = database(&first, &dice, origin);
    db["modules"][0]["mcp"]["url"] = json!("internal:graphmem");
    db["hypaModel"] = json!("custom");
    db["hypaCustomSettings"] = json!({"model":"synthetic-graph","key":"synthetic-embedding-key","url":""});
    db
}

// Same operations as the services oracle's write-twice-then-read, requested in a single assistant turn.
fn graphmem_calls(read: bool) -> Reply { chat_reply(graphmem_message(read)) }

fn graphmem_message(read: bool) -> Value {
    let call = |id: &str, name: &str, args: Value| json!({
        "id":id,"type":"function","function":{"name":name,"arguments":args.to_string()}
    });
    let mut calls = vec![
        call("write_a", "writeMemory", json!({"name":"A","summary":"first"})),
        call("write_b", "writeMemory", json!({"name":"B","summary":"second","connections":["A"]})),
    ];
    if read { calls.push(call("read", "readMemory", json!({"query":["A"]}))); }
    json!({"role":"assistant","content":"Updating memory.","tool_calls":calls})
}

fn graphmem_done() -> Reply { chat_reply(json!({"role":"assistant","content":"Updated."})) }

fn assert_graph(harness: &Harness, seed: Option<&str>) {
    assert_graph_value(&harness.conversation()["scriptstate"]["$graphmem_graph"], seed);
}

fn assert_graph_value(value: &Value, seed: Option<&str>) {
    let mut entries = Vec::new();
    if let Some(name) = seed { entries.push(json!({"name":name})); }
    entries.push(json!({"name":"A","summary":"first","connections":[]}));
    entries.push(json!({"name":"B","summary":"second","connections":["A"]}));
    let graph = value.as_str().and_then(|s| serde_json::from_str::<Value>(s).ok());
    assert_eq!(graph, Some(Value::Array(entries)), "saved graphmem");
}

/// What reading `A` returns where the search ranks the stored entry ahead of the two written ones.
fn graph_read(seed: Option<&str>) -> String {
    let mut entries: Vec<_> = seed.map(|name| format!("      {{\n        \"name\": \"{name}\"\n      }}")).into_iter().collect();
    entries.push("      {\n        \"name\": \"A\",\n        \"summary\": \"first\",\n        \"connections\": []\n      }".into());
    entries.push("      {\n        \"name\": \"B\",\n        \"summary\": \"second\",\n        \"connections\": [\n          \"A\"\n        ]\n      }".into());
    format!("[\n  {{\n    \"queryTerm\": \"A\",\n    \"entries\": [\n{}\n    ]\n  }}\n]", entries.join(",\n"))
}

fn assert_graph_follow_up(server: &Server, read: &str) {
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let first: Value = serde_json::from_slice(&requests[0].body).unwrap();
    let tools = first["tools"].as_array().unwrap();
    for name in ["writeMemory", "readMemory"] {
        assert!(tools.iter().any(|tool| tool["function"]["name"] == name), "missing {name}");
    }
    let follow: Value = serde_json::from_slice(&requests[1].body).unwrap();
    let messages = follow["messages"].as_array().unwrap();
    assert_eq!(&messages[messages.len() - 3..], &[
        json!({"role":"tool","tool_call_id":"write_a","content":"Memory entry \"A\" written successfully."}),
        json!({"role":"tool","tool_call_id":"write_b","content":"Memory entry \"B\" written successfully."}),
        json!({"role":"tool","tool_call_id":"read","content":read}),
    ]);
}

#[tokio::test]
async fn graphmem_writes_and_reads_in_one_round() {
    let server = serve(vec![graphmem_calls(true), graphmem_done()]).await;
    let vectors = |data: Value| Reply::Respond { status:"200 OK", body:json!({"data":data}).to_string().into_bytes() };
    let embeddings = serve(vec![
        vectors(json!([{"embedding":[1,0]},{"embedding":[0,1]}])), vectors(json!([{"embedding":[1,0]}])),
    ]).await;
    let mut db = graphmem_database(&server.origin);
    db["hypaCustomSettings"]["url"] = json!(format!("{}/v1", embeddings.origin));
    let mut harness = setup_database(db);
    let ready = prepare(&mut harness, &server.origin).await;
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    assert_graph(&harness, None);
    let bodies: Vec<Value> = embeddings.requests().iter().map(|request| {
        assert_eq!(request.path, "/v1/embeddings");
        assert_eq!(request.header("authorization"), Some("Bearer synthetic-embedding-key"));
        serde_json::from_slice(&request.body).unwrap()
    }).collect();
    assert_eq!(bodies, [json!({"input":["A","B"],"model":"synthetic-graph"}), json!({"input":"A","model":"synthetic-graph"})]);
    assert_graph_follow_up(&server, &graph_read(None));
}

/// The text TypeScript returned for a read whose names it could not embed.
fn graph_failure(id: &str) -> String {
    // Another case holds an isolated surrogate, which only a raw value carries.
    #[derive(serde::Deserialize)]
    struct Oracle<'a> { #[serde(borrow)] cases: Vec<Case<'a>> }
    #[derive(serde::Deserialize)]
    struct Case<'a> { id: &'a str, #[serde(borrow)] result: &'a serde_json::value::RawValue }
    let oracle: Oracle<'_> = serde_json::from_slice(include_bytes!("../../../tests/fixtures/rust-core/services/tools/graphmem.expected.json")).unwrap();
    let case = oracle.cases.iter().find(|case| case.id == id).unwrap();
    let result: Value = serde_json::from_str(case.result.get()).unwrap();
    let returned: Value = serde_json::from_str(result["ops"][0]["outcome"]["returned"].as_str().unwrap()).unwrap();
    returned[0]["text"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn graphmem_embedding_errors_reach_follow_up() {
    for (asked, model, recorded) in [
        (false, "custom", "fail-custom-no-url"), (false, "synthetic-unknown", "fail-unknown-model"), (true, "custom", "fail-status"),
    ] {
        // The provider can also fail after the tool ran. Its partial response still commits the graph.
        let follow = if asked { replies(&case("partial").1).pop().unwrap() } else { graphmem_done() };
        let server = serve(vec![graphmem_calls(true), follow]).await;
        let embeddings = serve(vec![Reply::Respond { status:"400 Bad Request", body:br#"{"error":"synthetic"}"#.to_vec() }]).await;
        let mut db = graphmem_database(&server.origin);
        db["hypaModel"] = json!(model);
        if asked { db["hypaCustomSettings"]["url"] = json!(embeddings.origin); }
        let mut harness = setup_database(db);
        let ready = prepare(&mut harness, &server.origin).await;
        let execution = finish(harness.execute(ready)).await;
        assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
        assert_graph(&harness, None);
        assert_eq!(embeddings.requests().len(), usize::from(asked));
        assert_graph_follow_up(&server, &graph_failure(recorded));
    }
}

async fn graphmem_minilm_send(retries: u8) -> (Server, Harness, ReadyOllama, std::sync::Arc<super::super::host_port::HostPort>) {
    use super::super::host_port::HostPort;
    use std::sync::Arc;

    let server = serve(vec![graphmem_calls(true), graphmem_done()]).await;
    let mut db = graphmem_database(&server.origin);
    db["requestRetrys"] = json!(retries);
    db["hypaModel"] = json!("MiniLM");
    db["characters"][0]["chats"][0]["scriptstate"]["$graphmem_graph"] = json!(r#"[{"name":"stored"}]"#);
    let mut harness = setup_database(db);
    let mut capture = super::output_host(false);
    capture.page_calls = true;
    harness.intent.host = Some(capture);
    let mut ready = prepare(&mut harness, &server.origin).await;
    let port = Arc::<HostPort>::default();
    ready.attach_host_port(|| Some(port.clone()));
    (server, harness, ready, port)
}

#[tokio::test]
async fn graphmem_minilm_page_loss_stops_follow_up() {
    use std::time::Duration;

    for reason in [CancelReason::Lifecycle, CancelReason::Authority] {
        let (server, mut harness, ready, port) = graphmem_minilm_send(1).await;
        let ticket = ready.ticket().clone();
        let task = harness.execute(ready);
        let pending = port.exchange(uuid::Uuid::new_v4(), true, None, None, Duration::from_secs(20)).await.unwrap();
        assert_eq!(serde_json::to_value(&pending).unwrap()["call"]["texts"], json!(["stored","A","B"]));
        if reason == CancelReason::Lifecycle {
            // A replacement document cannot finish the delivered embedding.
            port.exchange(uuid::Uuid::new_v4(), true, None, None, Duration::ZERO).await.unwrap();
        } else {
            service::cancel_generation_for(&mut harness.store, &ticket, reason).unwrap();
        }
        let execution = finish(task).await;
        assert_eq!(server.requests().len(), 1, "{reason:?} sent another provider request");
        assert_eq!(phase(&execution), Phase::Cancelled, "{execution:?}");
        assert_eq!(harness.store.generation_execution(&ticket).unwrap().unwrap().terminal,
            Some(crate::persistent_store::generation::TerminalDecision::Cancelled { reason }));
        assert_graph(&harness, Some("stored"));
        assert_graph_writes(&harness);
    }
}

fn assert_graph_writes(harness: &Harness) {
    let records = &harness.conversation()["toolCalls"];
    assert_eq!(records["write_a"]["response"][0]["text"], "Memory entry \"A\" written successfully.");
    assert_eq!(records["write_b"]["response"][0]["text"], "Memory entry \"B\" written successfully.");
    assert!(records.get("read").is_none());
}

#[tokio::test]
async fn graphmem_minilm_uses_page() {
    use super::super::host_port::HostExchange;
    use base64::{Engine, engine::general_purpose::STANDARD};
    use std::time::Duration;

    let (server, harness, ready, port) = graphmem_minilm_send(0).await;
    let task = harness.execute(ready);
    let consumer = uuid::Uuid::new_v4();
    let mut calls = Vec::new();
    let mut next = HostExchange::Idle;
    for _ in 0..2 {
        if matches!(next, HostExchange::Idle) {
            next = port.exchange(consumer, true, None, None, Duration::from_secs(20)).await.unwrap();
        }
        let HostExchange::Call { id, .. } = next else { panic!("expected MiniLM: {next:?}") };
        let call = serde_json::to_value(&next).unwrap()["call"].clone();
        let count = call["texts"].as_array().unwrap().len();
        let data = STANDARD.encode(1f32.to_le_bytes().repeat(count));
        let answer = json!({"ok":true,"value":{"dimensions":1,"data":data}});
        let part = serde_json::from_value(json!({"id":id,"index":0,"last":true,"text":answer.to_string()})).unwrap();
        calls.push(call);
        next = port.exchange(consumer, true, Some(id), Some(part), Duration::ZERO).await.unwrap();
    }
    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    assert_graph(&harness, Some("stored"));
    assert_eq!(calls, [
        json!({"kind":"embed","model":"MiniLM","texts":["stored","A","B"],"finishOnStop":true}),
        json!({"kind":"embed","model":"MiniLM","texts":["A"],"finishOnStop":true}),
    ]);
    assert_graph_follow_up(&server, &graph_read(Some("stored")));
}

#[tokio::test]
async fn graphmem_listener_can_clear_the_new_graph_before_completion_or_stop() {
    use super::plugin_editoutput::{answer, next_call, sampled};
    use super::super::{commands, host_port::HostPort};
    use std::sync::Arc;

    commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let code = r#"listenEdit("editOutput", function(id, value)
        local graph = getChatVar(id, "graphmem_graph")
        setChatVar(id, "graphmem_graph", "[]")
        return graph
    end)"#;
    // A receive can also refuse the listener's write until Stop or the end of the process, which leaves the graph to the reply.
    for (stop, held) in [(false, false), (true, false), (true, true), (false, true)] {
        let release = Arc::new(tokio::sync::Notify::new());
        let server = serve(vec![graphmem_calls(false), if held { gated(&release, graphmem_done()) } else { graphmem_done() }]).await;
        let mut db = graphmem_database(&server.origin);
        db["characters"][0]["chats"][0]["scriptstate"]["$graphmem_graph"] = json!("[]");
        db["characters"][0]["triggerscript"] = json!([{
            "type":"manual","comment":"","conditions":[],"effect":[{"type":"triggerlua","code":code}]
        }]);
        let mut harness = sampled(setup_database(db), 1, 0);
        let mut ready = prepare(&mut harness, &server.origin).await;
        let ticket = ready.ticket().clone();
        let port = Arc::<HostPort>::default();
        ready.attach_host_port(|| Some(port.clone()));
        let task = harness.execute(ready);
        if held {
            follow_up_sent(&server).await;
            let receive = begin_receive(&mut harness.store);
            let waiting = after_segment(&harness, 3);
            release.notify_one();
            waiting.await;
            if stop { service::cancel_generation(&mut harness.store, &ticket).unwrap(); }
            else { restart_during_receive(&mut harness.store, &ticket, &receive); }
            assert!(finish(task).await.result.is_err());
            if stop { finish_receive(&harness.store, &receive); }
            assert_eq!(service::resolve_owner(&mut harness.store, &ticket).unwrap().phase, if stop { Phase::Cancelled } else { Phase::Interrupted });
            assert_graph(&harness, None);
            assert_graph_writes(&harness);
            assert_graph_value(&harness.messages().last().unwrap()["data"], None);
            continue;
        }
        let consumer = uuid::Uuid::new_v4();
        let (id, call) = next_call(&port, consumer, &mut None).await;
        assert_graph_value(&call["text"], None);
        assert_graph_writes(&harness);
        assert_eq!(harness.conversation()["scriptstate"]["$graphmem_graph"], "[]");
        if stop {
            service::cancel_generation(&mut harness.store, &ticket).unwrap();
        } else {
            assert!(answer(&port, consumer, id, r#"{"ok":true,"value":"Updated."}"#).await.is_none());
        }
        let execution = finish(task).await;
        assert_eq!(phase(&execution), if stop { Phase::Cancelled } else { Phase::Completed }, "{execution:?}");
        assert_eq!(harness.conversation()["scriptstate"]["$graphmem_graph"], "[]");
        assert_graph_writes(&harness);
        assert_eq!(server.requests().len(), 2);
    }
}

fn graphmem_stream() -> Reply {
    let mut delta = graphmem_message(false);
    for (index, call) in delta["tool_calls"].as_array_mut().unwrap().iter_mut().enumerate() {
        call["index"] = json!(index);
    }
    let frame = json!({"choices":[{"index":0,"delta":delta}]});
    stream(&format!("data: {frame}\n\ndata: [DONE]\n\n"))
}

#[tokio::test]
async fn graphmem_stream_listener_sees_the_write_before_eof() {
    use std::{sync::Arc, time::Duration};

    super::super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let release = Arc::new(tokio::sync::Notify::new());
    // Hold the empty follow-up at its terminating chunk until the tool marker has been processed.
    let server = serve(vec![graphmem_stream(), Reply::EventStream {
        content_type: Some("text/event-stream"), steps: vec![(Vec::new(), Some(release.clone()))], interrupted: true,
    }]).await;
    let mut db = graphmem_database(&server.origin);
    db["useStreaming"] = json!(true);
    let card = &mut db["characters"][0];
    card["chats"][0]["scriptstate"]["$graphmem_graph"] = json!("[]");
    let code = r#"listenEdit("editOutput", function(id, value)
        local graph = getChatVar(id, "graphmem_graph")
        if value == "Updating memory." then return value .. " " .. graph end
        setChatVar(id, "previous", getChatData(id, -1))
        setChatVar(id, "observed", graph)
        setChatVar(id, "parsed", cbs("{{getvar::graphmem_graph}}"))
        return graph
    end)"#;
    card["triggerscript"] = json!([{
        "type":"manual","comment":"","conditions":[],"effect":[{"type":"triggerlua","code":code}]
    }]);
    let mut harness = setup_database(db);
    let ready = prepare(&mut harness, &server.origin).await;
    let ticket = ready.ticket().clone();
    let task = harness.execute(ready);
    follow_up_sent(&server).await;
    let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
    live.read(Some(0), Duration::ZERO, None).await;
    assert_eq!(live.newest().as_deref(), Some("Updating memory. []"));
    // Without a read the write waits for the listener with the text.
    live.wait_for_kept().await;
    live.read(Some(1), Duration::from_secs(20), None).await;
    let preview = live.newest().unwrap();
    assert_graph_value(&json!(preview.as_ref()), None);
    release.notify_one();
    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    assert_eq!(server.requests().len(), 2);
    let chat = harness.conversation();
    assert_eq!(chat["message"][harness.message_count]["data"], preview.as_ref());
    let state = &chat["scriptstate"];
    assert_eq!(state["$previous"], "Updating memory. []", "EOF reused the last listener result");
    assert_graph_value(&state["$graphmem_graph"], None);
    assert_eq!(state["$observed"], state["$graphmem_graph"]);
    assert_eq!(state["$parsed"], state["$graphmem_graph"]);
    assert_graph_writes(&harness);
}

#[tokio::test]
async fn no_tool_starts_between_the_last_pass_of_its_round_and_the_cancel_of_the_stop_that_waited_for_it() {
    use std::time::Duration;

    super::super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let server = serve(vec![graphmem_stream(), graphmem_done()]).await;
    let mut db = graphmem_database(&server.origin);
    db["useStreaming"] = json!(true);
    let card = &mut db["characters"][0];
    card["chats"][0]["scriptstate"]["$graphmem_graph"] = json!("[]");
    card["triggerscript"] = json!([{"type":"manual","comment":"","conditions":[],"effect":[{"type":"triggerlua","code":r#"
        listenEdit("editOutput", function(id, value)
            sleep(id, 200):await()
            return value .. " (edited)"
        end)"#}]}]);
    let mut harness = setup_database(db);
    let ready = prepare(&mut harness, &server.origin).await;
    let ticket = ready.ticket().clone();
    let task = harness.execute(ready);
    server.seen().await;
    let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
    live.wait_for_kept().await;
    live.stop(false, owner::STREAM_STOP_LIMIT).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!((server.requests().len(), task.is_finished()), (1, false));
    service::cancel_generation(&mut harness.store, &ticket).unwrap();
    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Cancelled, "{execution:?}");
    assert_eq!(server.requests().len(), 1);
    let chat = harness.conversation();
    assert_eq!(chat["message"][harness.message_count]["data"], "Updating memory. (edited)");
    assert_eq!((&chat["scriptstate"]["$graphmem_graph"], chat.get("toolCalls")), (&json!("[]"), None));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn graphmem_stream_plugin_patch_preserves_the_reply_and_records_on_completion_or_stop() {
    use super::super::{commands, host_port::HostExchange};

    for (replace, stop) in [(true, false), (true, true), (false, false)] {
        let follow = stream("data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Updated.\"}}]}\n\ndata: [DONE]\n\n");
        let server = serve(vec![graphmem_stream(), follow]).await;
        let mut db = graphmem_database(&server.origin);
        db["useStreaming"] = json!(true);
        db["characters"][0]["chats"][0]["scriptstate"]["$graphmem_graph"] = json!("[]");
        let harness = setup_database(db);
        let (app, ticket) = reserve_chat(&harness, &server, false).await;
        let handle = || app.handle().clone();
        let task = tokio::spawn(commands::execute(handle(), ticket.clone()));
        let consumer = uuid::Uuid::new_v4().to_string();
        let exchange = |holding, answer| commands::host_exchange(handle(), ticket.clone(), consumer.clone(), true, holding, answer, Some(25_000));
        let unchanged = |id| serde_json::from_value(json!({"id":id,"index":0,"last":true,"text":r#"{"ok":true}"#})).unwrap();

        // Chat flushes the first preview before running tools. Without a reader the next pass is EOF.
        let preview = exchange(None, None).await.unwrap();
        let HostExchange::Call { id, .. } = preview else { panic!("missing preview: {preview:?}") };
        let terminal = exchange(Some(id), Some(unchanged(id))).await.unwrap();
        let HostExchange::Call { id, .. } = terminal else { panic!("missing terminal editoutput: {terminal:?}") };
        let call = &serde_json::to_value(&terminal).unwrap()["call"];
        assert_eq!(call["mode"], "editoutput");
        assert_eq!(call["transient"]["data"], "Updating memory.");
        assert!(call["text"].as_str().unwrap().ends_with("Updated."), "{call}");

        let checkpoint = (replace && !stop).then(|| {
            let scope = owner::scope(&harness.store).unwrap();
            let lifecycle = harness.store.generation_execution(&ticket).unwrap().unwrap().lifecycle_id;
            let active = owner::request_patch_owner(&scope, &ticket, &lifecycle).unwrap();
            let live = owner::stream_output(&scope, &ticket).unwrap();
            let (sequence, output, graph) = live.checkpoint_snapshot().unwrap();
            let graph = graph.expect("pending GraphMem writes");
            let mut store = harness.store.open_native_job_store().unwrap();
            // A periodic checkpoint may already have saved this preview before the tool ran.
            store.generation_save_stream_partial(&active, &lifecycle, sequence + 1, &output, Some(&graph)).unwrap();
            let saved = store.generation_stream_partial(&ticket).unwrap().unwrap();
            assert_eq!(saved.1, "Updating memory.");
            (store, active, lifecycle, sequence, output, graph, saved)
        });
        let plugin_graph = r#"[{"name":"plugin"}]"#;
        let mut variables = harness.conversation()["scriptstate"].clone();
        assert_eq!(variables["$graphmem_graph"], "[]");
        if replace { variables["$graphmem_graph"] = json!(plugin_graph); }
        else { variables["$other"] = json!("plugin"); }
        let patch = serde_json::from_value(json!({"requestId":uuid::Uuid::new_v4().to_string(),"expectedRevision":harness.store.revision().unwrap(),
            "characterId":"character","conversationId":"conversation","conversations":[],
            "unitMutations":[{"type":"set","key":r#"["conversation","character","conversation","scriptstate"]"#,"value":variables}]})).unwrap();
        commands::request_patch(handle(), ticket.clone(), consumer.clone(), id, patch).await.unwrap();
        assert_eq!(harness.conversation()["scriptstate"], variables);
        if let Some((mut store, active, lifecycle, sequence, output, graph, saved)) = checkpoint {
            // An in-flight snapshot captured before the plugin receipt cannot restore the retired graph.
            assert!(!store.generation_save_stream_partial(&active, &lifecycle, sequence + 2, &output, Some(&graph)).unwrap());
            assert_eq!(store.generation_stream_partial(&ticket).unwrap(), Some(saved));
        }
        if stop {
            commands::cancel(handle(), ticket.clone(), CancelReason::User).await.unwrap();
        } else {
            assert!(matches!(exchange(Some(id), Some(unchanged(id))).await.unwrap(), HostExchange::Closed));
        }
        task.await.unwrap().unwrap();
        let status = terminal_status(&app, &ticket).await;
        assert_eq!(status.phase, if stop { Phase::Cancelled } else { Phase::Completed }, "{status:?}");
        let chat = harness.conversation();
        assert_eq!(&chat["message"][harness.message_count]["data"], if stop { &call["transient"]["data"] } else { &call["text"] });
        if replace { assert_eq!(chat["scriptstate"]["$graphmem_graph"], plugin_graph); }
        else {
            assert_graph(&harness, None);
            assert_eq!(chat["scriptstate"]["$other"], "plugin");
        }
        assert_graph_writes(&harness);
        assert_eq!(server.requests().len(), 2);
    }
}

#[tokio::test]
async fn graphmem_rejected_chat_follow_up_keeps_the_tool_write_and_first_preview() {
    super::super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    // Chat publishes no tool marker when the follow-up stream is refused.
    let rejected = Reply::Respond { status: "400 Bad Request", body: br#"{"error":"rejected"}"#.to_vec() };
    let server = serve(vec![graphmem_stream(), rejected]).await;
    let mut db = graphmem_database(&server.origin);
    db["useStreaming"] = json!(true);
    db["requestRetrys"] = json!(0);
    let card = &mut db["characters"][0];
    card["chats"][0]["scriptstate"]["$graphmem_graph"] = json!("[]");
    let code = r#"listenEdit("editOutput", function(id, value)
        local graph = getChatVar(id, "graphmem_graph")
        setChatVar(id, "observed", graph)
        setChatVar(id, "graphmem_graph", '[{"name":"preview"}]')
        return value .. " " .. graph
    end)"#;
    card["triggerscript"] = json!([{
        "type":"manual","comment":"","conditions":[],"effect":[{"type":"triggerlua","code":code}]
    }]);
    let mut harness = setup_database(db);
    let ready = prepare(&mut harness, &server.origin).await;
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    assert_eq!(server.requests().len(), 2);
    let chat = harness.conversation();
    assert_eq!(chat["message"][harness.message_count]["data"], "Updating memory. []");
    assert_eq!(chat["scriptstate"]["$observed"], "[]", "EOF reused the pre-tool listener result");
    assert_graph(&harness, None);
    assert_graph_writes(&harness);
}

#[tokio::test]
async fn graphmem_stop_preserves_write() {
    for (seed, streaming) in [("template", false), ("character", false), ("stored", false), ("stored", true)] {
        let first = if streaming { graphmem_stream() } else { graphmem_calls(false) };
        let server = serve(vec![first, Reply::HoldHeaders]).await;
        let mut db = graphmem_database(&server.origin);
        db["useStreaming"] = json!(streaming);
        db["botPresets"][0]["templateDefaultVariables"] = json!(r#"graphmem_graph=[{"name":"template"}]"#);
        if seed != "template" { db["characters"][0]["defaultVariables"] = json!(r#"graphmem_graph=[{"name":"character"}]"#); }
        if seed == "stored" { db["characters"][0]["chats"][0]["scriptstate"]["$graphmem_graph"] = json!(r#"[{"name":"stored"}]"#); }
        let mut harness = setup_database(db);
        let ready = prepare(&mut harness, &server.origin).await;
        let ticket = ready.ticket().clone();
        let task = harness.execute(ready);
        follow_up_sent(&server).await;
        assert!(matches!(owner::signal(&owner::scope(&harness.store).unwrap(), &ticket, CancelReason::User), owner::Presence::Live));
        let execution = finish(task).await;
        assert_eq!(phase(&execution), Phase::Cancelled, "{execution:?}");
        assert_graph(&harness, Some(seed));
        assert_graph_writes(&harness);
        assert_eq!(server.requests().len(), 2);
    }
}

// Another writer, such as a button's model call or the user, changes the graph while the reply waits for its next round.
#[tokio::test]
async fn graphmem_keeps_what_another_writer_changed_while_the_reply_ran() {
    use crate::persistent_store::{lww::UnitMutation, WorkingSetCommit};

    let added = r#"[{"name":"stored"},{"name":"script"}]"#;
    let cases: [(bool, bool, &str, &[&str]); 3] = [
        (true, true, added, &["stored", "script", "A", "B"]), (false, true, added, &["stored", "script", "A", "B"]), (false, false, "[]", &[]),
    ];
    for (streaming, stop, graph, names) in cases {
        let release = std::sync::Arc::new(tokio::sync::Notify::new());
        let first = if streaming { graphmem_stream() } else { graphmem_calls(false) };
        let server = serve(vec![first, if stop { Reply::HoldHeaders } else { gated(&release, graphmem_done()) }]).await;
        let mut db = graphmem_database(&server.origin);
        db["useStreaming"] = json!(streaming);
        db["characters"][0]["chats"][0]["scriptstate"]["$graphmem_graph"] = json!(r#"[{"name":"stored"}]"#);
        let mut harness = setup_database(db);
        let ready = prepare(&mut harness, &server.origin).await;
        let ticket = ready.ticket().clone();
        let task = harness.execute(ready);
        follow_up_sent(&server).await;
        // The later write has a later time.
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let mut variables = harness.conversation()["scriptstate"].clone();
        variables["$graphmem_graph"] = json!(graph);
        let key = serde_json::from_value(json!(r#"["conversation","character","conversation","scriptstate"]"#)).unwrap();
        harness.commit(WorkingSetCommit { unit_mutations: Some(vec![UnitMutation::Set { key, value: variables }]), ..Default::default() });
        if stop { service::cancel_generation(&mut harness.store, &ticket).unwrap(); } else { release.notify_one(); }
        let execution = finish(task).await;
        assert_eq!(phase(&execution), if stop { Phase::Cancelled } else { Phase::Completed }, "{execution:?}");
        let graph: Value = serde_json::from_str(harness.conversation()["scriptstate"]["$graphmem_graph"].as_str().unwrap()).unwrap();
        assert_eq!(graph.as_array().unwrap().iter().map(|entry| &entry["name"]).collect::<Vec<_>>(), names, "streaming={streaming}, stop={stop}");
        assert_graph_writes(&harness);
    }
}

// Another writer, such as a button's model call, adds an entry while the reply that wrote its own waits for its next round.
#[tokio::test]
async fn review_a_stopped_send_keeps_the_entry_of_another_writer() {
    use crate::persistent_store::{lww::UnitMutation, WorkingSetCommit};
    let mut found = Vec::new();
    for (streaming, other, stored_stop) in [(true, true, true), (true, true, false), (false, true, true), (true, false, true)] {
        let first = if streaming { graphmem_stream() } else { graphmem_calls(false) };
        let server = serve(vec![first, Reply::HoldHeaders]).await;
        let mut db = graphmem_database(&server.origin);
        db["useStreaming"] = json!(streaming);
        db["characters"][0]["chats"][0]["scriptstate"]["$graphmem_graph"] = json!("[]");
        let mut harness = setup_database(db);
        let ready = prepare(&mut harness, &server.origin).await;
        let ticket = ready.ticket().clone();
        let task = harness.execute(ready);
        follow_up_sent(&server).await;
        if other {
            let mut variables = harness.conversation()["scriptstate"].clone();
            variables["$graphmem_graph"] = json!(r#"[{"name":"script","summary":"s","connections":[]}]"#);
            let key = serde_json::from_value(json!(r#"["conversation","character","conversation","scriptstate"]"#)).unwrap();
            harness.store.commit(&WorkingSetCommit { expected_revision: harness.store.revision().unwrap(),
                unit_mutations: Some(vec![UnitMutation::Set { key, value: variables }]), ..Default::default() }).unwrap();
        }
        if stored_stop { service::cancel_generation(&mut harness.store, &ticket).unwrap(); }
        else { assert!(matches!(owner::signal(&owner::scope(&harness.store).unwrap(), &ticket, CancelReason::User), owner::Presence::Live)); }
        let execution = finish(task).await;
        assert_eq!(phase(&execution), Phase::Cancelled, "{execution:?}");
        let graph: Value = serde_json::from_str(harness.conversation()["scriptstate"]["$graphmem_graph"].as_str().unwrap()).unwrap();
        let names: Vec<String> = graph.as_array().unwrap().iter().map(|entry| entry["name"].to_string()).collect();
        found.push((streaming, other, stored_stop, names));
    }
    println!("REVIEW send: {found:?}");
    for (streaming, other, stored_stop, names) in found {
        assert_eq!(names.iter().any(|name| name.contains("script")), other, "streaming={streaming} stored_stop={stored_stop}: {names:?}");
    }
}

// The graph changes between the calls of the reply and its end, for every way a send ends.
#[tokio::test]
async fn review_a_send_ends_after_the_graph_changed() {
    use crate::persistent_store::{lww::UnitMutation, WorkingSetCommit};
    let mut found = Vec::new();
    for streaming in [true, false] {
        for end in ["stop", "stop twice", "complete"] {
            for change in ["added", "cleared", "removed", "other variable"] {
                let release = std::sync::Arc::new(tokio::sync::Notify::new());
                let first = if streaming { graphmem_stream() } else { graphmem_calls(false) };
                let done = if streaming { stream("data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Updated.\"}}]}\n\ndata: [DONE]\n\n") } else { graphmem_done() };
                let server = serve(vec![first, if end == "complete" { gated(&release, done) } else { Reply::HoldHeaders }]).await;
                let mut db = graphmem_database(&server.origin);
                db["useStreaming"] = json!(streaming);
                db["characters"][0]["chats"][0]["scriptstate"]["$graphmem_graph"] = json!(r#"[{"name":"one"},{"name":"two"}]"#);
                let mut harness = setup_database(db);
                let ready = prepare(&mut harness, &server.origin).await;
                let ticket = ready.ticket().clone();
                let task = harness.execute(ready);
                follow_up_sent(&server).await;
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                let mut variables = harness.conversation()["scriptstate"].clone();
                match change {
                    "added" => variables["$graphmem_graph"] = json!(r#"[{"name":"one"},{"name":"two"},{"name":"script"}]"#),
                    "cleared" => variables["$graphmem_graph"] = json!("[]"),
                    "removed" => variables["$graphmem_graph"] = json!(r#"[{"name":"two"}]"#),
                    _ => variables["$other"] = json!("changed"),
                }
                let key = serde_json::from_value(json!(r#"["conversation","character","conversation","scriptstate"]"#)).unwrap();
                harness.commit(WorkingSetCommit { unit_mutations: Some(vec![UnitMutation::Set { key, value: variables }]), ..Default::default() });
                match end {
                    "complete" => release.notify_one(),
                    _ => for _ in 0..if end == "stop" { 1 } else { 2 } { service::cancel_generation(&mut harness.store, &ticket).unwrap(); },
                }
                let execution = finish(task).await;
                assert_eq!(phase(&execution), if end == "complete" { Phase::Completed } else { Phase::Cancelled }, "{execution:?}");
                let chat = harness.conversation();
                let graph: Value = serde_json::from_str(chat["scriptstate"]["$graphmem_graph"].as_str().unwrap()).unwrap();
                let names = graph.as_array().unwrap().iter().map(|entry| entry["name"].as_str().unwrap().to_owned()).collect::<Vec<_>>().join(" ");
                found.push((streaming, end, change, names, chat["scriptstate"]["$other"].as_str() == Some("changed")));
            }
        }
    }
    for row in &found { println!("REVIEW ends: {row:?}"); }
    for (streaming, end, change, names, other) in found {
        let wanted = match change { "added" => "one two script A B", "cleared" => "", "removed" => "two", _ => "one two A B" };
        assert_eq!((names.as_str(), other), (wanted, change == "other variable"), "streaming={streaming} end={end} change={change}");
    }
}

// A server that answers by method. `answer` gets the method (`chat` for the model) and how often it was asked.
async fn review_server(answer: impl Fn(&str, usize) -> Option<Reply> + Send + Sync + 'static) -> Server {
    use std::{collections::HashMap, sync::{Arc, Mutex}};
    let (_, remote) = case("remote");
    let counts = Mutex::new(HashMap::<String, usize>::new());
    let route: Arc<dyn Fn(&super::loopback::Request) -> Option<Reply> + Send + Sync> = Arc::new(move |request| {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        let method = if request.path == "/mcp" { body["method"].as_str().unwrap().to_owned() } else { "chat".to_owned() };
        let index = { let mut counts = counts.lock().unwrap(); let count = counts.entry(method.clone()).or_default(); *count += 1; *count };
        answer(&method, index).or_else(|| Some(if method == "chat" { chat_reply(remote["replies"][0]["body"]["choices"][0]["message"].clone()) }
            else { mcp_reply(&method, &remote["remote"]) }))
    });
    serve((0..400).map(|_| Reply::Route(route.clone())).collect()).await
}

fn review_methods(server: &Server) -> Vec<String> {
    server.requests().iter().map(|request| if request.path == "/mcp" {
        serde_json::from_slice::<Value>(&request.body).unwrap()["method"].as_str().unwrap().to_owned()
    } else { "chat".to_owned() }).collect()
}

async fn review_send(harness: &mut Harness, origin: &str, registry: &crate::native_mcp::McpOwner) -> (Ticket, tokio::task::JoinHandle<super::OwnerExecution>) {
    let mut ready = harness.ready().await;
    ready.set_openai_direct_test_url(format!("{origin}/v1/chat/completions"));
    ready.attach_tools_with(registry.clone(), Box::new(Tape::new(vec![0.5, 0.0, 0.5, 0.0])));
    let ticket = ready.ticket().clone();
    (ticket, harness.execute(ready))
}

async fn review_wait(server: &Server, method: &str, count: usize) {
    let started = std::time::Instant::now();
    while review_methods(server).iter().filter(|seen| *seen == method).count() < count {
        assert!(started.elapsed().as_secs() < 30, "no {method} {count}: {:?}", review_methods(server));
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

// A server that is silent before the head, after it, or in the middle of an event stream.
#[tokio::test]
async fn review_a_stop_beside_a_silent_server() {
    let (first, remote) = case("remote");
    let mut found = Vec::new();
    for silent in ["head", "body", "events"] {
        let never = std::sync::Arc::new(tokio::sync::Notify::new());
        let server = review_server(move |method, _| (method == "tools/call").then(|| match silent {
            "head" => Reply::HoldHeaders,
            "body" => Reply::HoldBody(b"{\"jsonrpc\":".to_vec()),
            _ => Reply::EventStream { content_type: Some("text/event-stream"), interrupted: false,
                steps: vec![(b": waiting\n\n".to_vec(), None), (b"data: {}\n\n".to_vec(), Some(never.clone()))] },
        })).await;
        let mut harness = setup_database(database(&first, &remote, &server.origin));
        let registry = crate::native_mcp::tests::standard().as_ref().clone();
        let (ticket, task) = review_send(&mut harness, &server.origin, &registry).await;
        review_wait(&server, "tools/call", 1).await;
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let pressed = std::time::Instant::now();
        service::cancel_generation(&mut harness.store, &ticket).unwrap();
        let execution = finish(task).await;
        found.push((silent, pressed.elapsed().as_millis(), phase(&execution), review_methods(&server)));
    }
    for row in &found { println!("REVIEW silent: {row:?}"); }
    for (silent, elapsed, ended, _) in found {
        assert_eq!(ended, Phase::Cancelled);
        assert!(elapsed < 4_000, "{silent}: the chat is busy for {elapsed} ms after the Stop");
    }
}

// An answer within the limit stays. A later one writes nothing, also not into the next send of the same chat.
#[tokio::test]
async fn review_an_answer_around_the_limit_and_the_next_send() {
    use std::{sync::Arc, time::Duration};
    let (first, remote) = case("remote");
    let mut found = Vec::new();
    for delay in [300u64, 1_500, 3_500] {
        let release = Arc::new(tokio::sync::Notify::new());
        let gate = release.clone();
        let held = remote["remote"].clone();
        let server = review_server(move |method, index| match (method, index) {
            ("tools/call", 1) => Some(gated(&gate, mcp_reply("tools/call", &held))),
            ("chat", 2) => Some(chat_reply(json!({"role":"assistant","content":"Done."}))),
            _ => None,
        }).await;
        let mut harness = setup_database(database(&first, &remote, &server.origin));
        let registry = crate::native_mcp::tests::standard().as_ref().clone();
        let before = harness.conversation();
        let (ticket, task) = review_send(&mut harness, &server.origin, &registry).await;
        review_wait(&server, "tools/call", 1).await;
        let pressed = std::time::Instant::now();
        service::cancel_generation(&mut harness.store, &ticket).unwrap();
        let answer = tokio::spawn(async move { tokio::time::sleep(Duration::from_millis(delay)).await; release.notify_one(); });
        let execution = finish(task).await;
        let elapsed = pressed.elapsed().as_millis();
        assert_eq!(phase(&execution), Phase::Cancelled, "{execution:?}");
        let ended = harness.conversation();
        let revision = harness.store.revision().unwrap();
        answer.await.unwrap();
        tokio::time::sleep(Duration::from_millis(700)).await;
        let late = harness.conversation();
        let quiet = ended == late && revision == harness.store.revision().unwrap();
        let kept = ended["toolCalls"].get("call_remote").is_some();
        let (_, task) = review_send(&mut harness, &server.origin, &registry).await;
        let execution = finish(task).await;
        let chat = harness.conversation();
        found.push((delay, elapsed, kept, quiet, ended["scriptstate"] == before["scriptstate"], phase(&execution),
            chat["message"].as_array().unwrap().last().unwrap()["data"].clone(), chat["toolCalls"] == ended["toolCalls"], review_methods(&server)));
    }
    for row in &found { println!("REVIEW limit: {row:?}"); }
    for (delay, elapsed, kept, quiet, variables, second, text, calls, methods) in found {
        assert_eq!(kept, delay < 2_000, "delay={delay}");
        assert!(elapsed < 4_000 && quiet && variables && calls, "delay={delay}");
        assert_eq!((second, text), (Phase::Completed, json!("Done.")), "delay={delay}");
        assert_eq!(methods.iter().filter(|method| *method == "tools/call").count(), 1, "delay={delay}");
    }
}

// Many Stops beside the same silent server.
#[tokio::test]
async fn review_many_stops_leave_nothing_once_the_server_is_gone() {
    use std::time::Duration;
    const ROUNDS: usize = 6;
    let (first, remote) = case("remote");
    let alive = || tauri::async_runtime::handle().inner().metrics().num_alive_tasks();
    let server = review_server(|method, _| (method == "tools/call").then_some(Reply::HoldHeaders)).await;
    let mut harness = setup_database(database(&first, &remote, &server.origin));
    let registry = crate::native_mcp::tests::standard().as_ref().clone();
    let mut counts = vec![alive()];
    let mut waits = Vec::new();
    for round in 1..=ROUNDS {
        let (ticket, task) = review_send(&mut harness, &server.origin, &registry).await;
        review_wait(&server, "tools/call", round).await;
        let pressed = std::time::Instant::now();
        service::cancel_generation(&mut harness.store, &ticket).unwrap();
        assert_eq!(phase(&finish(task).await), Phase::Cancelled);
        waits.push(pressed.elapsed().as_millis());
        tokio::time::sleep(Duration::from_millis(200)).await;
        counts.push(alive());
    }
    let methods = review_methods(&server);
    drop(server);
    tokio::time::sleep(Duration::from_secs(1)).await;
    println!("REVIEW leak: waits={waits:?} tasks={counts:?} after the server went={} calls={} starts={}", alive(),
        methods.iter().filter(|method| *method == "tools/call").count(), methods.iter().filter(|method| *method == "initialize").count());
    assert!(alive() <= counts[0] + 2, "{counts:?} then {}", alive());
}

// The Stop falls into a page tool, and the next call of the round goes to a server that answers at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_a_server_call_after_a_long_page_tool() {
    use super::super::{commands, host_port::HostExchange};
    let (first, remote) = case("remote");
    let mut found = Vec::new();
    for wait in [200u64, 3_000] {
        let server = review_server(|method, _| (method == "chat").then(|| chat_reply(json!({"role":"assistant","content":"Looking up.","tool_calls":[
            {"id":"call_slow","type":"function","function":{"name":"slow","arguments":"{}"}},
            {"id":"call_remote","type":"function","function":{"name":"lookup","arguments":"{\"query\":\"cats\"}"}}]})))).await;
        let mut db = database(&first, &remote, &server.origin);
        db["modules"] = json!([{"id":"page","mcp":{"url":"plugin:registered"}},{"id":"remote","mcp":{"url":format!("{}/mcp", server.origin)}}]);
        db["enabledModules"] = json!(["page", "remote"]);
        let harness = setup_database(db);
        let (app, ticket) = reserve_chat(&harness, &server, true).await;
        let handle = || app.handle().clone();
        let task = tokio::spawn(commands::execute(handle(), ticket.clone()));
        let consumer = uuid::Uuid::new_v4().to_string();
        let exchange = |holding, answer| commands::host_exchange(handle(), ticket.clone(), consumer.clone(), true, holding, answer, Some(25_000));
        let mut next = exchange(None, None).await.unwrap();
        while let HostExchange::Call { id, .. } = next {
            let call = &serde_json::to_value(&next).unwrap()["call"];
            let value = match call["action"].as_str().unwrap() {
                "initialize" => json!(true),
                "list" => json!([{"name":"slow","description":"","inputSchema":{"type":"object"}}]),
                _ => {
                    commands::cancel(handle(), ticket.clone(), CancelReason::User).await.unwrap();
                    tokio::time::sleep(std::time::Duration::from_millis(wait)).await;
                    json!([{"type":"text","text":"Slow."}])
                }
            };
            let part = serde_json::from_value(json!({"id":id,"index":0,"last":true,"text":json!({"ok":true,"value":value}).to_string()})).unwrap();
            next = exchange(Some(id), Some(part)).await.unwrap();
        }
        task.await.unwrap().unwrap();
        let status = terminal_status(&app, &ticket).await;
        let calls: Vec<String> = harness.conversation()["toolCalls"].as_object().map(|calls| calls.keys().filter(|key| key.starts_with("call_")).cloned().collect()).unwrap_or_default();
        found.push((wait, status.phase, review_methods(&server), calls));
    }
    for row in &found { println!("REVIEW after page tool: {row:?}"); }
    for (wait, ended, methods, calls) in found {
        assert_eq!(ended, Phase::Cancelled);
        let ran = methods.iter().any(|method| method == "tools/call");
        assert_eq!(ran, calls.iter().any(|call| call == "call_remote"), "after {wait} ms: ran={ran}, records={calls:?}");
    }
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

fn stream(body: &str) -> Reply {
    Reply::EventStream { content_type: Some("text/event-stream"), steps: vec![(body.as_bytes().to_vec(), None)], interrupted: false }
}

fn replies(result: &Value) -> Vec<Reply> {
    let mut chat = result["replies"].as_array().unwrap().iter();
    result["events"].as_array().unwrap().iter().map(|event| match event.as_str().unwrap() {
        "chat" => match chat.next() {
            Some(Value::String(body)) => stream(body),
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
        if round["body"].is_string() {
            assert_eq!(call["kind"], "bodyIntercepter");
            assert_eq!(call["label"], round["label"], "streaming tool interceptor label");
        } else {
            assert_eq!(call["kind"], "toolRoundIntercepter");
            assert_eq!(call["label"], round["label"]);
        }
        assert_eq!(call["body"], round["body"], "interceptor input");
        let answer = serde_json::from_value(json!({"id":id,"index":0,"last":true,"text":round["answer"]})).unwrap();
        next = port.exchange(consumer, true, Some(id), Some(answer), Duration::ZERO).await.unwrap();
    }
    assert!(matches!(next, HostExchange::Idle), "{next:?}");
}

fn assert_exchanges(server: &Server, result: &Value, id: &str) {
    let mut events = Vec::new();
    let mut bodies = Vec::new();
    let mut queries = ["cats", "dogs"].into_iter();
    for request in server.requests() {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(request.method, "POST", "{id}");
        if request.path == "/mcp" {
            assert_eq!(request.header("authorization"), None, "{id}");
            events.push(body["method"].clone());
            if body["method"] == "tools/call" {
                assert_eq!(body["params"], json!({"name":"lookup","arguments":{"query":queries.next().unwrap()}}), "{id}");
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
    if definition["stream"] == true {
        assert_eq!(reopened.generation_execution(&ticket).unwrap().unwrap().dispatch_attempts, 1, "{id}: follow-up is not a retry");
    }
    let chat = reopened.read_conversation("character", "conversation", None).unwrap().unwrap().value;
    let rows = chat["message"].as_array().unwrap();
    assert_eq!(&rows[..before.len()], before.as_slice(), "{id}");
    assert_eq!(rows.len(), before.len() + usize::from(expected == Phase::Completed), "{id}");
    if let Some(text) = result["text"].as_str() {
        assert_eq!(rows.last().unwrap()["role"], "char", "{id}");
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
        }
        let message = String::from_utf16_lossy(diagnostic.message.as_deref().unwrap_or_default());
        let prefix = match diagnostic.prefix {
            Some("httpError") => result["httpError"].as_str().unwrap(),
            None => "",
            Some(other) => panic!("unexpected error prefix {other}"),
        };
        alerts.push(format!("{prefix}{message}"));
    }
    assert_eq!(json!(alerts), result["alerts"], "{id}: alerts");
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
async fn streamed_chat_tool_rounds_match_typescript() {
    replay_cases(&["stream-dice", "stream-remote", "stream-failed"]).await;
}

#[tokio::test]
async fn chat_masks_echoed_authorization_before_mcp_follow_up_and_history() {
    for streaming in [false, true] {
        let (first, mut remote) = case("remote");
        let content = "Looking up. synthetic-auth";
        if streaming {
            let delta = |value: Value| format!("data: {}\n\n", json!({"choices":[{"index":0,"delta":value}]}));
            let start = json!({"index":0,"id":"call_remote","type":"function","function":{
                "name":"lookup","arguments":r#"{"query":"public-route synthetic-"#
            }});
            let end = json!({"index":0,"function":{"arguments":r#"auth"}"#}});
            let first = delta(json!({"content":content})) + &delta(json!({"tool_calls":[start]})) + &delta(json!({"tool_calls":[end]}));
            let last = delta(json!({"content":"Found it."}));
            remote["replies"] = json!([first + "data: [DONE]\n\n", last + "data: [DONE]\n\n"]);
        } else {
            let message = &mut remote["replies"][0]["body"]["choices"][0]["message"];
            message["content"] = json!(content);
            message["tool_calls"][0]["function"]["arguments"] = json!(r#"{"query":"public-route synthetic\u002dauth"}"#);
        }
        let server = serve(replies(&remote)).await;
        let mut db = database(&first, &remote, &server.origin);
        db["useStreaming"] = json!(streaming);
        db["applyAdditionalParamsToAll"] = json!(true);
        db["additionalParams"] = json!([["header::Authorization","Bearer synthetic-auth"],["header::x-route","public-route"]]);
        let mut harness = setup_database(db);
        let ready = prepare(&mut harness, &server.origin).await;
        let execution = finish(harness.execute(ready)).await;
        assert_eq!(phase(&execution), Phase::Completed, "streaming={streaming}: {execution:?}");
        let requests = server.requests();
        let [.., first, call, follow_up] = &requests[..] else { panic!("unexpected exchanges, streaming={streaming}") };
        for request in [first, follow_up] {
            assert_eq!(request.header("authorization"), Some("Bearer synthetic-auth"));
            assert_eq!(request.header("x-route"), Some("public-route"));
        }
        assert_eq!(call.path, "/mcp");
        assert_eq!(call.header("authorization"), None);
        let rpc: Value = serde_json::from_slice(&call.body).unwrap();
        assert_eq!(rpc["params"], json!({"name":"lookup","arguments":{"query":"public-route [redacted]"}}), "MCP, streaming={streaming}");
        let body: Value = serde_json::from_slice(&follow_up.body).unwrap();
        assert_eq!(body["stream"], streaming);
        let messages = body["messages"].as_array().unwrap();
        let assistant = &messages[messages.len() - 2];
        let args = r#"{"query":"public-route [redacted]"}"#;
        assert_eq!(assistant["content"], "Looking up. [redacted]");
        assert_eq!(assistant["tool_calls"][0]["function"]["arguments"], args, "follow-up, streaming={streaming}");
        let reopened = harness.store.open_native_job_store().unwrap();
        let chat = reopened.read_conversation("character", "conversation", None).unwrap().unwrap().value;
        assert_eq!(chat["toolCalls"]["call_remote"]["call"]["arg"], args, "history, streaming={streaming}");
        assert_eq!(chat["message"][harness.message_count]["data"], "Looking up. [redacted]\n\n<tool_call>call_remote\u{f100}lookup</tool_call>\n\n\n\nFound it.");
    }
}

async fn first_streamed_call(follow_up: Option<&str>) {
    use std::time::Duration;

    let stop = follow_up.is_none();
    let (first, remote) = case("stream-remote");
    let events = remote["events"].as_array().unwrap();
    let call = events.iter().position(|event| event == "tools/call").unwrap();
    let mut script = replies(&remote);
    script.truncate(call + 1);
    let release = std::sync::Arc::new(tokio::sync::Notify::new());
    if let Some(body) = follow_up {
        // Release the follow-up after the marker is visible. An empty chunk already terminates HTTP.
        script.push(Reply::EventStream { content_type: Some("text/event-stream"), interrupted: body.is_empty(),
            steps: vec![(body.as_bytes().to_vec(), Some(release.clone()))] });
    } else {
        let response = script.pop().unwrap();
        script.push(Reply::Gated(release.clone(), Box::new(response)));
    }
    let server = serve(script).await;
    let mut db = database(&first, &remote, &server.origin);
    db["requestRetrys"] = json!(2);
    if !stop {
        super::super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
        let code = r#"listenEdit("editOutput", function(id, value)
            setChatVar(id, "previous", getChatData(id, -1))
            if value == "Looking up." then return value .. " (pending)" end
            return value
        end)"#;
        db["characters"][0]["triggerscript"] = json!([{
            "type":"manual","comment":"","conditions":[],"effect":[{"type":"triggerlua","code":code}]
        }]);
    }
    let mut harness = setup_database(db);
    let ready = prepare(&mut harness, &server.origin).await;
    let ticket = ready.ticket().clone();
    let task = harness.execute(ready);
    while server.requests().len() <= call { server.seen().await; }
    let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
    let expected = if stop {
        assert_eq!(live.newest().as_deref(), Some("Looking up."), "partial while the tool runs");
        service::cancel_generation(&mut harness.store, &ticket).unwrap();
        "Looking up."
    } else {
        let marker = "Looking up.\n\n<tool_call>call_remote\u{f100}lookup</tool_call>";
        live.read(Some(0), Duration::ZERO, None).await;
        assert_eq!(live.newest().as_deref(), Some("Looking up. (pending)"));
        live.read(Some(1), Duration::from_secs(20), None).await;
        assert_eq!(live.newest().as_deref(), Some(marker), "tool marker before EOF");
        marker
    };
    release.notify_one();
    let execution = finish(task).await;
    assert_eq!(server.requests().len(), call + 1 + usize::from(!stop), "no replay after the first streamed tool");
    assert_eq!(phase(&execution), if stop { Phase::Cancelled } else { Phase::Completed }, "{execution:?}");
    let reopened = harness.store.open_native_job_store().unwrap();
    let chat = reopened.read_conversation("character", "conversation", None).unwrap().unwrap().value;
    assert_eq!(chat["toolCalls"], json!({"call_remote":remote["toolCalls"]["call_remote"]}), "records after the first streamed tool");
    assert_eq!(chat["message"][harness.message_count]["data"], expected);
    assert_eq!(execution.output.unwrap().output_hash, risunest_sync_wire::hash(expected.as_bytes()));
    if let Some(body) = follow_up {
        let previous = if body.is_empty() { "Looking up. (pending)" } else { expected };
        assert_eq!(chat["scriptstate"]["$previous"], previous, "last Lua preview for {body:?}");
    }
}

// Such a server is given up only after minutes, and the chat is busy until its send has ended.
#[tokio::test]
async fn a_stop_ends_the_wait_for_a_server_that_never_answers() {
    for id in ["remote", "stream-remote"] {
        let (first, remote) = case(id);
        let mut script = replies(&remote);
        let call = remote["events"].as_array().unwrap().iter().position(|event| event == "tools/call").unwrap();
        script.truncate(call);
        script.push(Reply::HoldHeaders);
        let server = serve(script).await;
        let mut harness = setup_database(database(&first, &remote, &server.origin));
        let before = harness.conversation();
        let ready = prepare(&mut harness, &server.origin).await;
        let ticket = ready.ticket().clone();
        let task = harness.execute(ready);
        while server.requests().len() <= call { server.seen().await; }
        service::cancel_generation(&mut harness.store, &ticket).unwrap();
        let execution = finish(task).await;
        assert_eq!(phase(&execution), Phase::Cancelled, "{execution:?}");
        assert_eq!(server.requests().len(), call + 1, "{id}");
        let chat = harness.conversation();
        assert_eq!(chat["toolCalls"], before["toolCalls"], "{id}");
        assert_eq!(chat["message"][harness.message_count]["data"], if id == "remote" { Value::Null } else { json!("Looking up.") }, "{id}");
    }
}

// The Google search and the embeddings of the memory graph ask servers as well.
#[tokio::test]
async fn a_stop_ends_the_wait_for_a_search_that_never_answers() {
    let silent = serve(vec![Reply::HoldHeaders]).await;
    let registry = google_owner(&silent);
    let settings = json!(["synthetic", "engine"]);
    let (_provider, mut harness, ready) = google_chat(&registry, &settings, json!([google_call("first", "moon")])).await;
    let ticket = ready.ticket().clone();
    let task = harness.execute(ready);
    tokio::select! {
        _ = silent.seen() => (),
        _ = crate::native_mcp::tests::google_page(&registry, &settings, &[], |_, _| panic!("unexpected settings edit")) => unreachable!(),
    }
    service::cancel_generation(&mut harness.store, &ticket).unwrap();
    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Cancelled, "{execution:?}");
    assert!(harness.conversation()["toolCalls"].get("first").is_none());

    let server = serve(vec![graphmem_calls(true)]).await;
    let silent = serve(vec![Reply::HoldHeaders]).await;
    let mut db = graphmem_database(&server.origin);
    db["hypaCustomSettings"]["url"] = json!(silent.origin);
    let mut harness = setup_database(db);
    let ready = prepare(&mut harness, &server.origin).await;
    let ticket = ready.ticket().clone();
    let task = harness.execute(ready);
    silent.seen().await;
    service::cancel_generation(&mut harness.store, &ticket).unwrap();
    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Cancelled, "{execution:?}");
    assert_graph(&harness, None);
    assert_graph_writes(&harness);
}

#[tokio::test]
async fn empty_chat_follow_up_does_not_repeat_the_call() {
    first_streamed_call(Some("")).await;
    first_streamed_call(Some("data: {\"choices\":[{\"delta\":{\"content\":\"\"}}]}\n\n")).await;
}

#[tokio::test]
async fn streamed_chat_stop_preserves_the_running_call() { first_streamed_call(None).await; }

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

// The selected tools control execution even when the user overrides the wire's tools parameter.
#[tokio::test]
async fn chat_without_selected_tools_skips_unoffered_calls() {
    for streaming in [false, true] {
        let (first, mut dice) = case(if streaming { "stream-dice" } else { "dice" });
        let mut call = dice_call();
        let echoed = json!(r#"{"notation":"2d6 synthetic\u002dtool-send-chat-key"}"#);
        if streaming {
            let frame = dice["replies"][0].as_str().unwrap();
            let original = call["function"]["arguments"].to_string();
            dice["replies"][0] = json!(frame.replace(&original, &echoed.to_string()));
        } else {
            dice["replies"][0]["body"]["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"] = echoed;
        }
        let server = serve(replies(&dice)).await;
        let mut db = database(&first, &dice, &server.origin);
        db["enabledModules"] = json!([]);
        if streaming {
            db["applyAdditionalParamsToAll"] = json!(true);
            db["additionalParams"] = json!([["tools", format!("json::{}", dice["requests"][0]["tools"])]]);
        }
        let mut harness = setup_database(db);
        let before = harness.conversation()["toolCalls"].clone();
        let ready = prepare(&mut harness, &server.origin).await;
        let execution = finish(harness.execute(ready)).await;
        let requests = server.requests();
        assert_eq!(requests.len(), 2, "chat without a selected tool must follow up: {execution:?}");
        let mut body: Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(body["stream"], streaming);
        if streaming { assert_eq!(body["tools"], dice["requests"][0]["tools"]); }
        else { assert!(body.get("tools").is_none()); }
        call["function"]["arguments"] = json!(r#"{"notation":"2d6 [redacted]"}"#);
        body["messages"].as_array_mut().unwrap().push(json!({"role":"assistant","content":"Let me roll.","tool_calls":[call]}));
        let follow_up: Value = serde_json::from_slice(&requests[1].body).unwrap();
        assert_eq!(follow_up, body, "an unlisted call has no tool reply");
        assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
        assert_eq!(harness.messages().last().unwrap()["data"], "Let me roll.\n\n\n\nYou rolled 5.");
        assert_eq!(harness.conversation()["toolCalls"], before);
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
async fn a_chat_reply_offers_no_tools_with_its_switch_off() {
    let server = serve(vec![chat_reply(json!({"role":"assistant","content":"No roll."}))]).await;
    let (first, dice) = case("dice");
    let mut db = database(&first, &dice, &server.origin);
    db["risunestMcpChat"] = json!(false);
    let mut harness = setup_database(db);
    let ready = prepare(&mut harness, &server.origin).await;
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    let [request] = server.requests().try_into().unwrap_or_else(|requests: Vec<_>| panic!("{} requests", requests.len()));
    let body: Value = serde_json::from_slice(&request.body).unwrap();
    assert!(body.get("tools").is_none(), "{body}");
    assert_eq!(harness.messages().last().unwrap()["data"], "No roll.");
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
    assert_eq!(harness.evidence(&ticket).failure, super::failure("limit", Some("formatted-output-bytes"), Some("body")));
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
async fn fallback_carries_the_dice_offer_but_a_blank_after_execution_stops_the_chain() {
    let (first, partial) = case("partial");
    for run_tool in [false, true] {
        let mut script = vec![super::openai_oracle_reply(&json!({"kind":"error","status":400,"message":"Rejected."}))];
        if run_tool {
            script.extend(replies(&partial));
        } else {
            script.push(chat_reply(json!({"role":"assistant","content":""})));
            script.push(chat_reply(json!({"role":"assistant","content":"Replacement."})));
        }
        let server = serve(script).await;
        let mut db = database(&first, &partial, &server.origin);
        db["botPresets"][0]["bias"] = json!([["[[42]]", -7]]);
        db["botPresets"][0]["fallbackModels"] = json!({"model":["","gpt4o","gpt41"]});
        db["botPresets"][0]["fallbackWhenBlankResponse"] = json!(true);
        // Neither the lead nor a stored marker supplies text when the tool follow-up fails.
        db["simplifiedToolUse"] = json!(true);
        db["rememberToolUsage"] = json!(false);
        let mut harness = setup_database(db);
        let mut ready = harness.ready().await;
        ready.set_fallback_test_origin(&server.origin);
        ready.attach_tools_with(crate::native_mcp::tests::standard().as_ref().clone(), Box::new(Tape::new(vec![0.5, 0.0])));
        let execution = finish(harness.execute(ready)).await;

        let bodies: Vec<Value> = server.requests().iter().map(|r| serde_json::from_slice(&r.body).unwrap()).collect();
        assert_eq!(bodies.len(), 3, "run_tool={run_tool}: {execution:?}");
        assert_eq!(bodies[0]["model"], "gpt-4.1-mini");
        assert_eq!(bodies[1]["model"], "gpt-4o");
        assert_eq!(bodies[2]["model"], if run_tool { "gpt-4o" } else { "gpt-4.1" });
        for body in &bodies {
            assert_eq!(body["logit_bias"], json!({"42": -7}), "bias for {}", body["model"]);
            assert_eq!(body["tools"], partial["requests"][0]["tools"], "tool offer for {}", body["model"]);
        }
        assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
        if run_tool {
            let messages = bodies[2]["messages"].as_array().unwrap();
            assert_eq!(messages.last().unwrap(), &json!({"role":"tool","tool_call_id":"call_1","content":ROLLED}));
            assert_eq!(json!(execution.tool_alerts), partial["alerts"]);
        }
        assert_eq!(harness.messages().last().unwrap()["data"], if run_tool { "" } else { "Replacement." });
    }
}

#[tokio::test]
async fn disabling_tool_history_keeps_the_call_on_the_wire_only() {
    let server = serve(vec![dice_call_reply(), chat_reply(json!({"role":"assistant","content":"You rolled 5."}))]).await;
    let (first, dice) = case("dice");
    let mut db = database(&first, &dice, &server.origin);
    db["rememberToolUsage"] = json!(false);
    db["botPresets"][0]["bias"] = json!([["{{char}}", 2], ["[[42]]", -7], [" Hello world ", -101]]);
    db["characters"][0]["bias"] = json!([["world", 3], ["[[42]]", 5]]);
    let mut harness = setup_database(db);
    let before = harness.conversation()["toolCalls"].clone();
    let ready = prepare(&mut harness, &server.origin).await;
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let initial: Value = serde_json::from_slice(&requests[0].body).unwrap();
    let follow_up: Value = serde_json::from_slice(&requests[1].body).unwrap();
    // GPT-4.1 mini uses o200k. The strong ban includes merged tokens but excludes standalone punctuation.
    assert_eq!(initial["logit_bias"], json!({
        "190125": 2, "5855": 2, "24169": 3, "42": 5,
        "4391": -100, "6255": -100, "13091": -100, "13225": -100,
        "32949": -100, "40617": -100, "58527": -100, "192249": -100,
    }));
    assert_eq!(follow_up["logit_bias"], initial["logit_bias"]);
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
        let (registry, log) = crate::native_mcp::tests::stdio(Some(approve), false, &expected["remote"]);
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
    async fn stdio_stop_while_the_user_decides_starts_no_server() {
        let (first, remote) = case("remote");
        let server = serve(vec![]).await;
        let mut db = database(&first, &remote, &server.origin);
        db["modules"].as_array_mut().unwrap().push(json!({"id":"local","name":"Local","lorebook":[],"mcp":{"url":ENTRY}}));
        db["enabledModules"].as_array_mut().unwrap().push(json!("local"));
        let (registry, log) = crate::native_mcp::tests::stdio(None, false, &remote["remote"]);
        let mut harness = setup_database(db);
        let mut ready = harness.ready().await;
        ready.set_openai_direct_test_url(format!("{}/v1/chat/completions", server.origin));
        ready.attach_tools(registry.as_ref().clone());
        let ticket = ready.ticket().clone();
        let task = harness.execute(ready);
        while log.approvals().is_empty() { tokio::time::sleep(std::time::Duration::from_millis(10)).await; }
        service::cancel_generation(&mut harness.store, &ticket).unwrap();
        let execution = finish(task).await;
        registry.reset();
        assert_eq!(phase(&execution), Phase::Cancelled, "{execution:?}");
        assert_eq!(log.launches(), 0);
        assert!(server.requests().is_empty(), "a server of the message connected before the user decided");
    }

    #[tokio::test]
    async fn stdio_start_failure_leaves_only_its_tools_out() {
        let (first, remote) = case("remote");
        for (entry, launches) in [(ENTRY, 1), ("stdio:{}", 0)] {
            let server = serve(vec![chat_reply(json!({"role":"assistant","content":"Found it."}))]).await;
            let mut db = database(&first, &remote, &server.origin);
            db["modules"][0]["mcp"]["url"] = json!(entry);
            let (registry, log) = crate::native_mcp::tests::stdio(Some(true), true, &remote["remote"]);
            let mut harness = setup_database(db);
            let mut ready = harness.ready().await;
            ready.set_openai_direct_test_url(format!("{}/v1/chat/completions", server.origin));
            ready.attach_tools(registry.as_ref().clone());
            let execution = finish(harness.execute(ready)).await;
            registry.reset();
            assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
            assert_eq!(log.launches(), launches);
            let requests = server.requests();
            assert_eq!(requests.len(), 1);
            assert!(serde_json::from_slice::<Value>(&requests[0].body).unwrap().get("tools").is_none());
            assert_eq!(harness.messages().last().unwrap()["data"], "Found it.");
        }
    }
}

// A page reset drops the client after the peer has seen its call.
#[tokio::test]
async fn a_lost_mcp_call_is_not_reissued() {
    use super::super::{cbs::PluginCapture, host_port::{HostExchange, HostPort}};
    use std::{sync::Arc, time::Duration};

    let (first, remote) = case("remote");
    let mut script = replies(&remote);
    let index = remote["events"].as_array().unwrap().iter().position(|event| event == "tools/call").unwrap();
    script[index] = Reply::HoldHeaders;
    let server = serve(script).await;
    let mut db = database(&first, &remote, &server.origin);
    let preset = &mut db["botPresets"][0];
    preset["fallbackModels"] = json!({"model":["","reverse_proxy"]});
    preset["fallbackWhenBlankResponse"] = json!(true);
    preset["customAPIFormat"] = json!(0);
    preset["customProxyRequestModel"] = json!("unused");
    preset["forceReplaceUrl"] = json!(format!("{}/v1/chat/completions", server.origin));
    let mut harness = setup_database(db);
    let mut capture = super::output_host(false);
    capture.plugins = Some(PluginCapture { settled: true, replacer_after_request: 1, ..Default::default() });
    harness.intent.host = Some(capture);
    let registry = crate::native_mcp::tests::standard();
    let mut ready = harness.ready().await;
    ready.set_openai_direct_test_url(format!("{}/v1/chat/completions", server.origin));
    ready.attach_tools(registry.as_ref().clone());
    let port = Arc::<HostPort>::default();
    ready.attach_host_port(|| Some(port.clone()));
    let task = harness.execute(ready);
    while server.requests().len() <= index { server.seen().await; }
    registry.reset();
    // A blank afterRequest result would normally transfer, but the remote tool may already have run.
    let consumer = uuid::Uuid::new_v4();
    let call = port.exchange(consumer, true, None, None, Duration::from_secs(20)).await.unwrap();
    let HostExchange::Call { id, .. } = call else { panic!("missing afterRequest: {call:?}") };
    assert_eq!(serde_json::to_value(call).unwrap()["call"]["kind"], "replacerAfterRequest");
    let answer = serde_json::from_value(json!({"id":id,"index":0,"last":true,"text":r#"{"ok":true,"value":""}"#})).unwrap();
    port.exchange(consumer, true, Some(id), Some(answer), Duration::ZERO).await.unwrap();
    let execution = finish(task).await;
    let requests = server.requests();
    assert_eq!(requests.len(), index + 2, "a lost MCP call was replayed");
    let follow_up: Value = serde_json::from_slice(&requests[index + 1].body).unwrap();
    let lost = "Error calling lookup: Error: MCP client stopped";
    assert_eq!(follow_up["messages"].as_array().unwrap().last().unwrap()["content"], lost);
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    assert_eq!(harness.messages().last().unwrap()["data"], "");
    assert_eq!(harness.conversation()["toolCalls"]["call_remote"]["response"], json!([{"type":"text","text":lost}]));
}

async fn reserve_chat(harness: &Harness, server: &Server, page_tools: bool) -> (crate::test_app::MockApp, Ticket) {
    use super::super::commands;
    use crate::persistent_store::PersistentStoreState;
    use tauri::Manager;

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
            "pageCalls":page_tools,
            "plugins":{"settled":true,"editProcess":0,"editOutput":u32::from(!page_tools),"replacerBeforeRequest":0,
                "mcpIds":if page_tools { vec!["plugin:registered"] } else { vec![] },
                "replacerAfterRequest":0,"chatOutput":0,"bodyIntercepters":0}}
    })).unwrap();
    let reservation = commands::reserve(app.handle().clone(), request).await.unwrap();
    let commands::Reservation::Ticket { ticket, .. } = reservation else { panic!("{reservation:?}") };
    (app, ticket)
}

async fn terminal_status(app: &crate::test_app::MockApp, ticket: &Ticket) -> super::super::commands::RouteStatus {
    tokio::time::timeout(std::time::Duration::from_secs(60), async {
        loop {
            let status = super::super::commands::status(app.handle().clone(), ticket.clone(), Some(1000)).await.unwrap();
            if status.phase.terminal() { break status; }
        }
    }).await.unwrap()
}

// Hold the final editoutput hook to observe the alert through the same live status command the page polls.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_failed_follow_up_alert_precedes_output() {
    use super::super::{commands, host_port::HostExchange};

    let (first, partial) = case("partial");
    let server = serve(replies(&partial)).await;
    let harness = setup_database(database(&first, &partial, &server.origin));
    let (app, ticket) = reserve_chat(&harness, &server, false).await;
    let handle = || app.handle().clone();
    let task = tokio::spawn(commands::execute(handle(), ticket.clone()));
    let consumer = uuid::Uuid::new_v4().to_string();
    let exchange = |holding, answer, wait| commands::host_exchange(handle(), ticket.clone(), consumer.clone(), true, holding, answer, wait);
    let call = exchange(None, None, Some(25_000)).await.unwrap();
    let HostExchange::Call { id, .. } = call else { panic!("missing output hook: {call:?}") };
    let live = commands::status(handle(), ticket.clone(), None).await.unwrap();
    let answer = serde_json::from_value(json!({"id":id,"index":0,"last":true,"text":r#"{"ok":true}"#})).unwrap();
    exchange(Some(id), Some(answer), None).await.unwrap();
    task.await.unwrap().unwrap();
    let terminal = terminal_status(&app, &ticket).await;
    assert_eq!(live.phase, Phase::Running);
    assert_eq!(json!(live.tool_alerts), partial["alerts"], "live tool alert");
    assert_eq!(terminal.tool_alerts, live.tool_alerts);
    assert_eq!(terminal.phase, Phase::Completed, "{terminal:?}");
    assert_eq!(harness.messages().last().unwrap()["data"], partial["text"]);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PageCase { Success, Throw, Overflow, Lost, ListingError, HandshakeError, Stop, EditAfterStop }

// Use the recorded Chat exchange with the same lookup supplied by two page clients around a native tool.
async fn page_send(case_kind: PageCase) {
    use super::super::{commands, host_port::HostExchange};
    use PageCase::*;

    let (first, mut remote) = case("remote");
    if matches!(case_kind, Stop | EditAfterStop) {
        let calls = &mut remote["replies"][0]["body"]["choices"][0]["message"]["tool_calls"];
        calls.as_array_mut().unwrap().push(json!({"id":"call_two","type":"function",
            "function":{"name":"lookup","arguments":"{\"query\":\"dogs\"}"}}));
        remote["toolCalls"]["call_two"] = json!({
            "call":{"id":"call_two","name":"lookup","arg":"{\"query\":\"dogs\"}"},
            "response":[{"type":"text","text":"Dogs."}]
        });
    }
    let server = serve(remote["replies"].as_array().unwrap().iter()
        .map(|reply| chat_reply(reply["body"]["choices"][0]["message"].clone())).collect()).await;
    let mut db = database(&first, &remote, &server.origin);
    let entries = ["plugin:unregistered", "plugin:registered", "internal:dice", "internal:fs"];
    db["modules"] = entries.iter().map(|key| json!({"id":key,"mcp":{"url":key}})).collect();
    db["enabledModules"] = json!(entries);
    db["requestRetrys"] = json!(2);
    let harness = setup_database(db);
    let original = harness.messages();
    let (app, ticket) = reserve_chat(&harness, &server, true).await;
    let handle = || app.handle().clone();
    let task = tokio::spawn(commands::execute(handle(), ticket.clone()));
    let consumer = uuid::Uuid::new_v4().to_string();
    let exchange = |serve, holding, answer, wait| commands::host_exchange(handle(), ticket.clone(), consumer.clone(), serve, holding, answer, wait);
    let mut next = exchange(true, None, None, Some(25_000)).await.unwrap();
    let mut fs = remote["remote"]["tools"].clone();
    fs[0]["description"] = json!("Second lookup");
    let mut dispatched = 0;
    let expected = match case_kind {
        ListingError | HandshakeError => &[][..],
        Stop => &["cats", "dogs"][..],
        _ => &["cats"][..],
    };
    for _ in 0..12 {
        let HostExchange::Call { id, .. } = next else { panic!("expected page tool: {next:?}") };
        let call = &serde_json::to_value(&next).unwrap()["call"];
        assert_eq!(call["kind"], "mcp");
        let entry = call["entry"].as_str().unwrap();
        assert!(matches!(entry, "plugin:registered" | "internal:fs"), "unexpected page tool entry: {entry}");
        let action = call["action"].as_str().unwrap();
        assert!(matches!(action, "initialize" | "list" | "call"), "invalid page tool action: {action}");
        if action != "call" {
            let in_round = !server.requests().is_empty();
            assert_eq!(call.get("finishOnStop"), in_round.then_some(&Value::Bool(true)), "MCP {action} after dispatch: {in_round}");
        }
        let answer = match action {
            "initialize" if case_kind == HandshakeError => json!({"ok":false,"message":"Error: handshake failed"}),
            "initialize" => json!({"ok":true,"value":true}),
            "list" if case_kind == ListingError => json!({"ok":false,"message":"Error: listing failed"}),
            "list" if entry == "internal:fs" => json!({"ok":true,"value":fs}),
            "list" => json!({"ok":true,"value":remote["remote"]["tools"]}),
            "call" => {
                let &query = expected.get(dispatched).expect("unexpected page tool dispatch");
                assert_eq!(*call, json!({"kind":"mcp","action":"call","entry":"plugin:registered","name":"lookup",
                    "arguments":{"query":query}}), "page tool dispatch");
                dispatched += 1;
                if case_kind == Lost {
                    let replacement = uuid::Uuid::new_v4().to_string();
                    let reply = commands::host_exchange(handle(), ticket.clone(), replacement, false, None, None, None).await.unwrap();
                    assert!(!matches!(reply, HostExchange::Call { .. }), "replacement received an issued tool");
                }
                if matches!(case_kind, Stop | EditAfterStop) && dispatched == 1 {
                    let stop = commands::cancel(handle(), ticket.clone(), CancelReason::User).await.unwrap();
                    assert_eq!(stop.phase, Phase::Running, "Stop must wait for the page tool");
                    let pending = exchange(false, Some(id), None, None).await.unwrap();
                    assert!(matches!(pending, HostExchange::Idle), "Stop withdrew the page tool: {pending:?}");
                    if case_kind == EditAfterStop {
                        commands::cancel(handle(), ticket.clone(), CancelReason::Edit).await.unwrap();
                        let hard = exchange(false, Some(id), None, Some(25_000)).await.unwrap();
                        assert!(matches!(hard, HostExchange::Cancelled { id: lost } if lost == id)
                            || matches!(hard, HostExchange::Closed), "edit did not withdraw the page tool: {hard:?}");
                    }
                }
                if case_kind == Throw { json!({"ok":false,"message":"Error: plugin declined"}) }
                else if case_kind == Overflow { json!({"ok":false,"limit":true}) }
                else if query == "dogs" { json!({"ok":true,"value":[{"type":"text","text":"Dogs."}]}) }
                else { json!({"ok":true,"value":remote["remote"]["content"]}) }
            }
            _ => unreachable!(),
        };
        let part = serde_json::from_value(json!({"id":id,"index":0,"last":true,"text":answer.to_string()})).unwrap();
        next = exchange(true, Some(id), Some(part), Some(25_000)).await.unwrap();
        if matches!(next, HostExchange::Closed) { break; }
    }
    assert!(matches!(next, HostExchange::Closed), "page tool exchange remained open: {next:?}");
    assert_eq!(dispatched, expected.len(), "page tool dispatches after {case_kind:?}");
    task.await.unwrap().unwrap();
    let status = terminal_status(&app, &ticket).await;
    assert_page_settlement(case_kind, status, &harness, &server, &remote, &first, original);
}

fn assert_page_settlement(case_kind: PageCase, status: super::super::commands::RouteStatus, harness: &Harness,
    server: &Server, remote: &Value, first: &Value, original: Vec<Value>) {
    use PageCase::*;

    let requests: Vec<Value> = server.requests().iter().map(|req| serde_json::from_slice(&req.body).unwrap()).collect();
    let chat = harness.conversation();
    if matches!(case_kind, Success | Stop) {
        assert_eq!(chat["toolCalls"], remote["toolCalls"], "page tool receipts after {case_kind:?}");
    } else {
        for id in ["call_remote", "call_two"] {
            assert!(chat["toolCalls"].get(id).is_none(), "unexpected page tool receipt {id} after {case_kind:?}");
        }
    }
    match case_kind {
        Overflow => {
            assert_eq!(status.phase, Phase::Failed, "oversized page tool must end the send");
            let failure = status.failure.unwrap();
            assert_eq!(failure.category, "limit", "oversized page tool failure category");
            assert_eq!(failure.field.as_deref(), Some("tools-page"));
            assert_eq!(requests.len(), 1, "follow-up after page tool overflow");
            assert_eq!(harness.messages(), original);
        }
        ListingError => {
            assert_eq!(status.phase, Phase::Completed);
            assert_eq!(requests.len(), 2);
            for body in &requests { assert_eq!(body["tools"], first["requests"][0]["tools"], "the send goes on with the other tools"); }
            assert_eq!(harness.messages().len(), original.len() + 1);
        }
        HandshakeError | Lost => {
            assert_eq!(status.phase, Phase::Failed);
            let failure = status.failure.unwrap();
            if case_kind == Lost {
                assert_eq!(failure.category, "plugin");
                assert_eq!(failure.field.as_deref(), Some("lost"));
                assert_eq!(requests.len(), 1, "lost page tool must not retry the initial request");
            } else {
                assert_eq!(failure.category, "sdk");
                assert_eq!(failure.sdk_message.as_deref(), Some("Error: handshake failed"), "page tool start error");
                assert!(requests.is_empty());
            }
            assert_eq!(harness.messages(), original);
        }
        Stop | EditAfterStop => {
            assert_eq!((status.phase, status.cancel_decision), (Phase::Cancelled, Some(CancelReason::User)));
            assert_eq!(requests.len(), 1, "follow-up after Stop");
            assert_eq!(harness.messages(), original);
        }
        Success | Throw => {
            assert_eq!(status.phase, Phase::Completed);
            assert_eq!(requests.len(), 2);
            let mut second = remote["requests"][0]["tools"][0].clone();
            second["function"]["description"] = json!("Second lookup");
            let mut expected = remote["requests"].clone();
            for body in expected.as_array_mut().unwrap() {
                body["tools"] = json!([body["tools"][0], first["requests"][0]["tools"][0], second]);
            }
            if case_kind == Throw {
                expected[1]["messages"].as_array_mut().unwrap().last_mut().unwrap()["content"] =
                    json!("Tool call failed with error: Error: plugin declined");
            } else {
                assert_eq!(harness.messages().last().unwrap()["data"], remote["text"]);
            }
            assert_eq!(json!(requests), expected, "ordered page tools and follow-up");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn page_tools_ordered_dispatch_and_settlement() {
    page_send(PageCase::Success).await;
    page_send(PageCase::Throw).await;
    page_send(PageCase::Lost).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn page_tools_overflow_ends_send() {
    page_send(PageCase::Overflow).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn page_tools_stop_and_edit() {
    page_send(PageCase::Stop).await;
    page_send(PageCase::EditAfterStop).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn page_tools_listing_failure() {
    page_send(PageCase::ListingError).await;
    page_send(PageCase::HandshakeError).await;
}

fn google_owner(server: &Server) -> crate::native_mcp::McpOwner {
    let origin = server.origin.clone();
    crate::native_mcp::McpOwner::default().with_google_http(crate::native_services::http::NativeHttp::resolving(move |url| {
        let path = url.strip_prefix("https://customsearch.googleapis.com/").expect("unexpected search endpoint");
        format!("{origin}/{path}")
    }))
}

const GOOGLE_KEY: &str = "risunestGoogleSearchApiKey";
const GOOGLE_ENGINE: &str = "risunestGoogleSearchEngineId";

fn google_call(id: &str, query: &str) -> Value {
    json!({"id":id, "type":"function", "function":{"name":"google_search","arguments":json!({"query":query}).to_string()}})
}

async fn google_chat(registry: &crate::native_mcp::McpOwner, settings: &Value, calls: Value) -> (Server, Harness, ReadyOllama) {
    let server = serve(vec![
        chat_reply(json!({"role":"assistant","content":"Searching.","tool_calls":calls})),
        chat_reply(json!({"role":"assistant","content":"Done."})),
    ]).await;
    let (first, dice) = case("dice");
    let mut db = database(&first, &dice, &server.origin);
    db["modules"][0]["mcp"]["url"] = json!("internal:googlesearch");
    db.as_object_mut().unwrap().remove("rememberToolUsage");
    db[GOOGLE_KEY] = settings[0].clone();
    db[GOOGLE_ENGINE] = settings[1].clone();
    let mut harness = setup_database(db);
    let mut ready = harness.ready().await;
    ready.set_openai_direct_test_url(format!("{}/v1/chat/completions", server.origin));
    ready.attach_tools(registry.clone());
    (server, harness, ready)
}

// Each send has its own chat. The registry and the page's credential pair outlive a send.
async fn google_send(registry: &crate::native_mcp::McpOwner, settings: &mut Value, answers: &[&str]) -> Result<String, String> {
    let (server, mut harness, ready) = google_chat(registry, settings, json!([google_call("search", "blue moon")])).await;
    let task = harness.execute(ready);
    let loaded = settings.clone();
    let execution = tokio::select! {
        result = finish(task) => result,
        _ = crate::native_mcp::tests::google_page(registry, &loaded, answers, |api_key, engine_id| {
            use super::{RootMutation, WorkingSetCommit};
            harness.commit(WorkingSetCommit { root_mutations: Some(vec![
                RootMutation::Set { key: GOOGLE_KEY.into(), value: api_key },
                RootMutation::Set { key: GOOGLE_ENGINE.into(), value: engine_id },
            ]), ..Default::default() });
            let root = harness.store.read_root(None).unwrap().value;
            *settings = json!([root[GOOGLE_KEY], root[GOOGLE_ENGINE]]);
            true
        }) => unreachable!(),
    };
    let requests = server.requests();
    if phase(&execution) == Phase::Failed {
        assert!(requests.is_empty(), "handshake failure reached the model");
        return Err(String::from_utf16_lossy(&execution.diagnostic.unwrap().message.unwrap()));
    }
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    assert_eq!(requests.len(), 2);
    let first: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(first["tools"][0]["function"]["name"], "google_search");
    assert_eq!(first["tools"][1]["function"]["name"], "google_search_images");
    let follow_up: Value = serde_json::from_slice(&requests[1].body).unwrap();
    let message = follow_up["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(message["role"], "tool");
    assert_eq!(message["tool_call_id"], "search");
    assert_eq!(harness.conversation()["toolCalls"]["search"]["response"][0]["text"], message["content"]);
    Ok(message["content"].as_str().unwrap().to_owned())
}

#[tokio::test]
async fn google_search_finishes_the_round_only_on_user_stop() {
    for reason in [CancelReason::Edit, CancelReason::Authority, CancelReason::User] {
        let release = std::sync::Arc::new(tokio::sync::Notify::new());
        let empty = || Reply::Respond { status: "200 OK", body: b"{}".to_vec() };
        let search = serve(vec![super::gated(&release, empty()), empty()]).await;
        let registry = google_owner(&search);
        let settings = json!(["synthetic", "engine"]);
        let calls = json!([google_call("first", "moon"), google_call("second", "sun")]);
        let (provider, mut harness, ready) = google_chat(&registry, &settings, calls).await;
        let ticket = ready.ticket().clone();
        let task = harness.execute(ready);
        tokio::select! {
            _ = search.seen() => (),
            _ = crate::native_mcp::tests::google_page(&registry, &settings, &[], |_, _| panic!("unexpected settings edit")) => unreachable!(),
        }
        service::cancel_generation_for(&mut harness.store, &ticket, reason).unwrap();
        release.notify_one();
        let execution = finish(task).await;
        let requests = search.requests();
        let stopped = reason == CancelReason::User;
        assert_eq!(requests.len(), 1 + usize::from(stopped), "Google requests after {reason:?}");
        assert!(requests[0].path.contains("&q=moon&"));
        assert_eq!(provider.requests().len(), 1, "provider follow-up after {reason:?}");
        assert_eq!(phase(&execution), Phase::Cancelled, "{execution:?}");
        let records = &harness.conversation()["toolCalls"];
        assert_eq!(records["first"]["response"][0]["text"], "No search results found for query: \"moon\"", "completed search after {reason:?}");
        if stopped {
            assert!(requests[1].path.contains("&q=sun&"));
            assert_eq!(records["second"]["response"][0]["text"], "No search results found for query: \"sun\"");
        } else {
            assert!(records.get("second").is_none(), "unstarted search recorded after {reason:?}");
        }
    }
}

#[tokio::test]
async fn google_search_stored_credentials_reach_the_follow_up() {
    let server = serve(vec![
        Reply::Respond { status: "200 OK", body: br#"{"items":[{"title":"Moonrise"}]}"#.to_vec() },
        Reply::Respond { status: "403 Forbidden", body: b"denied".to_vec() },
        Reply::Respond { status: "403 Forbidden", body: b"denied:  synthetic key ".to_vec() },
    ]).await;
    let registry = google_owner(&server);
    let mut settings = json!([" synthetic key ", "engine"]);
    let content = google_send(&registry, &mut settings, &[]).await.unwrap();
    assert_eq!(serde_json::from_str::<Value>(&content).unwrap()["results"][0]["title"], "Moonrise");
    assert_eq!(google_send(&registry, &mut settings, &[]).await.unwrap(), "Search API error (403): denied");
    assert_eq!(google_send(&registry, &mut settings, &[]).await.unwrap(), "Search API error (403): denied: ***************");
    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    for request in requests {
        assert_eq!(request.method, "GET");
        assert_eq!(request.header("accept"), Some("application/json"));
        assert_eq!(request.path, "/customsearch/v1?key=+synthetic+key+&cx=engine&q=blue+moon&num=10&start=1&safe=active");
    }
}

#[tokio::test]
async fn google_search_prompts_store_the_pair_and_reuse_it_after_reset() {
    let server = serve((0..2).map(|_| Reply::Respond { status: "200 OK", body: b"{}".to_vec() }).collect()).await;
    let registry = google_owner(&server);
    let mut settings = json!(["old", null]);
    let expected = "No search results found for query: \"blue moon\"";
    assert_eq!(google_send(&registry, &mut settings, &[" new ", " engine "]).await.unwrap(), expected);
    assert_eq!(settings, json!(["new", "engine"]));
    registry.reset();
    assert_eq!(google_send(&registry, &mut settings, &[]).await.unwrap(), expected);
    assert_eq!(server.requests().len(), 2);
    assert!(server.requests().iter().all(|r| r.path.starts_with("/customsearch/v1?key=new&cx=engine&")));
}

#[tokio::test]
async fn google_search_cancelled_handshake_leaves_an_unconfigured_entry_until_removed() {
    let server = serve(vec![]).await;
    let registry = google_owner(&server);
    let mut settings = json!([null, null]);
    for reset in [false, true] {
        assert_eq!(google_send(&registry, &mut settings, &[""]).await.unwrap_err(), "Error: Google Custom Search API Key is required");
        assert_eq!(google_send(&registry, &mut settings, &[]).await.unwrap(), "Google Custom Search API key and Search Engine ID must be configured.");
        if reset { registry.reset(); } else { registry.select(&[]); }
    }
    assert_eq!(google_send(&registry, &mut settings, &["key", ""]).await.unwrap_err(), "Error: Google Custom Search Engine ID is required");
    assert_eq!(settings, json!([null, null]));
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn google_search_reloads_after_a_stale_edit_and_rejects_a_previous_page_call() {
    use crate::native_generation::{prepare::PREPARATION_LIMITS, tool_entries::{Entry, Internal, Kind}, tools::{Tools, ToolsError}};
    use crate::native_mcp::tests::google_page;
    use risunest_ir::{json, Budget, Text};

    let server = serve((0..2).map(|_| Reply::Respond { status: "200 OK", body: b"{}".to_vec() }).collect()).await;
    let registry = google_owner(&server);
    let budget = Budget::new(PREPARATION_LIMITS, Default::default()).unwrap();
    let selection = || {
        let key = "internal:googlesearch".to_owned();
        let entries = vec![Entry { key: key.clone(), kind: Kind::Internal(Internal::GoogleSearch) }];
        Tools::new(registry.clone(), vec![key], vec![], entries, Box::new(Tape::new(vec![])), None, None).unwrap()
    };
    let initial = serde_json::json!([null, null]);
    let mut first = selection();
    tokio::select! {
        result = first.list(&budget) => assert!(matches!(result, Err(ToolsError::Handshake(_)))),
        _ = google_page(&registry, &initial, &["obsolete", "old"], |_, _| false) => unreachable!(),
    }
    let updated = serde_json::json!(["current", "engine"]);
    let mut next = selection();
    tokio::select! {
        result = next.list(&budget) => assert_eq!(result.unwrap().len(), 2),
        _ = google_page(&registry, &updated, &[], |_, _| panic!("unexpected settings edit")) => unreachable!(),
    }
    let name = Text::from_str("google_search", &budget).unwrap();
    let args = json::parse_json(r#"{"query":"moon"}"#, &budget).unwrap();
    next.call(&name, &args, &budget).await.unwrap().unwrap();
    assert_eq!(server.requests().len(), 1, "the next send did not use the refreshed credentials");
    assert!(server.requests()[0].path.starts_with("/customsearch/v1?key=current&cx=engine&"));

    registry.reset();
    let replacement = serde_json::json!(["replacement", "another-engine"]);
    let mut latest = selection();
    tokio::select! {
        result = latest.list(&budget) => assert_eq!(result.unwrap().len(), 2),
        _ = google_page(&registry, &replacement, &[], |_, _| panic!("unexpected settings edit")) => unreachable!(),
    }
    assert!(next.call(&name, &args, &budget).await.is_err(), "a late tool call survived page reset");
    assert_eq!(server.requests().len(), 1);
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

#[tokio::test]
async fn editoutput_sees_the_dice_record_with_the_lua_copy_before_completion_or_stop() {
    use super::{plugin_editoutput::{answer, next_call, sampled}, OutputState};
    use super::super::{commands, host_port::{HostExchange, HostPort}};
    use std::{sync::Arc, time::Duration};

    commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let (first, dice) = case("dice");
    let code = r#"listenEdit("editOutput", function(id, value)
        setChat(id, 0, value)
        return value
    end)"#;
    for stop in [false, true] {
        let server = serve(replies(&dice)).await;
        let mut db = database(&first, &dice, &server.origin);
        db["characters"][0]["triggerscript"] = json!([{
            "type":"manual","comment":"","conditions":[],"effect":[{"type":"triggerlua","code":code}]
        }]);
        let mut harness = sampled(setup_database(db), 1, 0);
        let mut ready = prepare(&mut harness, &server.origin).await;
        let ticket = ready.ticket().clone();
        let port = Arc::<HostPort>::default();
        ready.attach_host_port(|| Some(port.clone()));
        let task = harness.execute(ready);
        let consumer = uuid::Uuid::new_v4();
        let (id, call) = next_call(&port, consumer, &mut None).await;
        assert_eq!(call, json!({"kind":"script","mode":"editoutput","text":dice["text"],"listenerCommitted":true}));
        let chat = harness.conversation();
        assert_eq!(chat["message"][0]["data"], dice["text"]);
        assert_eq!(chat["toolCalls"], dice["toolCalls"], "dice record visible to editoutput");
        assert_eq!(harness.evidence(&ticket).output, OutputState::None);
        let revision = harness.store.revision().unwrap();
        let effects = harness.store.generation_effects_evidence(&ticket).unwrap().unwrap();
        for key in [r#"["messages","character","conversation"]"#, r#"["conversation","character","conversation","toolCalls"]"#] {
            assert!(effects.affected_unit_keys.iter().any(|k| k == key));
        }
        assert_eq!(effects.receipts.iter().filter(|r| r.revision == revision).count(), 1);

        let expected = if stop {
            service::cancel_generation_for(&mut harness.store, &ticket, CancelReason::User).unwrap();
            let closed = port.exchange(consumer, true, Some(id), None, Duration::from_secs(20)).await.unwrap();
            assert!(matches!(closed, HostExchange::Cancelled { .. } | HostExchange::Closed));
            Phase::Cancelled
        } else {
            assert!(answer(&port, consumer, id, r#"{"ok":true}"#).await.is_none());
            Phase::Completed
        };
        let execution = finish(task).await;
        assert_eq!(phase(&execution), expected, "{execution:?}");
        assert_exchanges(&server, &dice, "dice listener");
        let mut reopened = harness.store.open_native_job_store().unwrap();
        assert_eq!(service::resolve_owner(&mut reopened, &ticket).unwrap().phase, expected);
        assert_eq!(reopened.generation_effects_evidence(&ticket).unwrap().unwrap().receipts, effects.receipts);
        assert_eq!(reopened.revision().unwrap(), revision + i64::from(!stop));
        let saved = reopened.read_conversation("character", "conversation", None).unwrap().unwrap().value;
        assert_eq!(saved["toolCalls"], dice["toolCalls"]);
        let rows = saved["message"].as_array().unwrap();
        assert_eq!(&rows[..harness.message_count], chat["message"].as_array().unwrap().as_slice());
        assert_eq!(rows.len(), harness.message_count + usize::from(!stop));
        if !stop { assert_eq!(rows.last().unwrap()["data"], dice["text"]); }
    }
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
