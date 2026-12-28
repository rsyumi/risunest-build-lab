//! Tool lists of plugin, streamed and nested requests, and tools an additional parameter declares.
use super::{
    buffered_oracle, buffered_oracle_database, finish, loopback::Server, output_host, phase, reply as ollama_reply, serve, service, setup,
    setup_database, Harness, OwnerExecution, Phase, Reply,
};
use super::super::{cbs::{PluginCapture, PluginProvider}, host_port::{HostExchange, HostPort}};
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};

const WAIT: Duration = Duration::from_secs(20);

fn oracle() -> (Value, Value) {
    buffered_oracle(
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/tool-lists/send.cases.json"),
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/tool-lists/send.expected.json"),
    )
}

fn list<'a>(result: &'a Value, name: &str) -> &'a [Value] { result[name].as_array().unwrap() }

fn database(first: &Value, result: &Value, origin: &str) -> Value {
    let database = buffered_oracle_database(first, result, origin);
    serde_json::from_str(&database.to_string().replace("{origin}", origin)).unwrap()
}

fn reply(request: &Value) -> Reply {
    let body = request["reply"]["body"].as_str().unwrap();
    let steps = vec![(body.as_bytes().to_vec(), None)];
    match request["reply"]["status"].as_u64().unwrap() {
        200 if body.starts_with("data: ") => Reply::EventStream { content_type: Some("text/event-stream"), steps, interrupted: false },
        200 if body.ends_with('\n') => Reply::Stream(steps),
        200 => Reply::Respond { status: "200 OK", body: body.as_bytes().to_vec() },
        400 => Reply::Respond { status: "400 Bad Request", body: body.as_bytes().to_vec() },
        status => panic!("unexpected fixture status {status}"),
    }
}

/// The page of one send: the synthetic plugin's tools and its provider.
struct Page<'a> {
    port: Arc<HostPort>,
    server: &'a Server,
    streaming: bool,
    calls: Vec<Value>,
    /// The provider requests that preceded each listing of the plugin's tools.
    lists: Vec<usize>,
    providers: usize,
}

impl Page<'_> {
    fn answer(&mut self, call: &Value) -> Vec<Value> {
        match (call["kind"].as_str().unwrap(), call["action"].as_str(), call["entry"].as_str()) {
            ("mcp", Some("initialize"), Some("plugin:synthetic" | "internal:risuai")) => vec![json!(true)],
            ("mcp", Some("list"), Some("internal:risuai")) => vec![json!([])],
            ("mcp", Some("list"), Some("plugin:synthetic")) => {
                let sent = self.server.requests().iter().filter(|request| !request.path.contains("/batches/")).count();
                self.lists.push(sent + self.providers);
                vec![json!([{"name":"lookup","description":"Look a fact up.",
                    "inputSchema":{"type":"object","properties":{"query":{"type":"string"}}}}])]
            }
            ("provider", None, None) => {
                let request = &self.calls[self.providers];
                self.providers += 1;
                assert_eq!(call["name"], "synthetic");
                let mut argument = request["body"].clone();
                // The page changes the mode before it calls the plugin.
                assert_eq!(argument["mode"], "v3");
                argument["mode"] = json!("model");
                assert_eq!(call["argument"], argument, "provider argument");
                let (success, content) = (request["reply"]["success"].as_bool().unwrap(), &request["reply"]["content"]);
                if !self.streaming { return vec![json!({"kind":if success { "success" } else { "fail" },"value":content})]; }
                let (head, tail) = content.as_str().unwrap().split_at(4);
                vec![json!({"kind":"open"}), json!({"kind":"delta","value":head}), json!({"kind":"delta","value":tail}), json!({"kind":"end"})]
            }
            _ => panic!("unexpected page call {call}"),
        }
    }

    async fn serve(&mut self, mut stop: Option<&mut dyn FnMut()>) {
        let consumer = uuid::Uuid::new_v4();
        let mut next = self.port.exchange(consumer, true, None, None, WAIT).await.unwrap();
        loop {
            next = match next {
                HostExchange::Call { id, .. } => {
                    let call = serde_json::to_value(&next).unwrap()["call"].take();
                    let units = self.answer(&call);
                    if call["action"] == "list" { if let Some(stop) = stop.take() { stop(); } }
                    let last = units.len() - 1;
                    let mut reply = HostExchange::Idle;
                    for (index, unit) in units.into_iter().enumerate() {
                        if index > 0 { assert!(matches!(reply, HostExchange::More), "{reply:?}"); }
                        let part = serde_json::from_value(json!({"id":id,"index":index,"last":true,"chunk":index < last,
                            "text":json!({"ok":true,"value":unit}).to_string()})).unwrap();
                        reply = self.port.exchange(consumer, true, Some(id), Some(part), WAIT).await.unwrap();
                    }
                    reply
                }
                HostExchange::Idle | HostExchange::Cancelled { .. } => self.port.exchange(consumer, true, None, None, WAIT).await.unwrap(),
                HostExchange::Closed => return,
                other => panic!("unexpected exchange {other:?}"),
            };
        }
    }
}

async fn send(result: &Value, first: &Value, page_calls: bool, stop: bool) -> (Harness, Server, OwnerExecution, Vec<usize>, usize) {
    let requests = list(result, "requests");
    let server = serve(requests.iter().filter(|request| request["path"].is_string()).map(reply).collect()).await;
    let mut harness = setup_database(database(first, result, &server.origin));
    let mut capture = output_host(false);
    capture.page_calls = page_calls;
    capture.plugins = Some(PluginCapture {
        settled: true, mcp_ids: vec!["plugin:synthetic".into()],
        provider: result["pluginModel"].is_object().then(|| PluginProvider { name: "synthetic".into(), registered: true,
            tokenizer: None, model: Some(result["pluginModel"].clone()) }),
        ..Default::default()
    });
    harness.intent.host = Some(capture);
    let mut ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    ready.attach_tools_with(crate::native_mcp::tests::standard().as_ref().clone(), Box::new(risunest_ir::rng::Tape::new(vec![0.0])));
    match requests[0]["target"].as_str().unwrap() {
        "openai" => ready.set_openai_direct_test_url(format!("{}/v1/chat/completions", server.origin)),
        "gemini" => ready.set_gemini_test_origin(&server.origin),
        "claude" if requests[0]["path"].as_str().unwrap().ends_with("/batches") => ready.set_anthropic_batch_test_timing(0, 0, 250),
        _ => {}
    }
    let port = Arc::new(if page_calls { HostPort::for_page(Default::default()).with_mcp() } else { HostPort::default() });
    ready.attach_host_port(|| Some(port.clone()));
    let mut task = harness.execute(ready);
    let streaming = harness.store.read_root(None).unwrap().value["useStreaming"] == true;
    let mut page = Page { port, server: &server, streaming, lists: Vec::new(), providers: 0,
        calls: requests.iter().filter(|request| request["path"].is_null()).cloned().collect() };
    let mut cancel = || { service::cancel_generation(&mut harness.store, &ticket).unwrap(); };
    let execution = tokio::time::timeout(Duration::from_secs(60), async {
        tokio::select! { biased;
            execution = &mut task => execution.unwrap(),
            () = page.serve(stop.then_some(&mut cancel as &mut dyn FnMut())) => (&mut task).await.unwrap(),
        }
    }).await.expect("the send did not finish");
    let (lists, providers) = (std::mem::take(&mut page.lists), page.providers);
    drop(page);
    (harness, server, execution, lists, providers)
}

fn assert_wire(server: &Server, expected: &[Value], id: &str) {
    let sent = server.requests();
    let expected: Vec<_> = expected.iter().filter(|request| request["path"].is_string()).collect();
    assert_eq!(sent.len(), expected.len(), "{id}: provider requests");
    for (index, (request, expected)) in sent.iter().zip(expected).enumerate() {
        assert_eq!(request.path, expected["path"], "{id}: request {index}");
        assert_eq!(request.method, if expected["body"].is_null() { "GET" } else { "POST" }, "{id}: request {index}");
        if expected["body"].is_null() { continue; }
        let mut body: Value = serde_json::from_slice(&request.body).unwrap();
        if let Some(token) = body.pointer_mut("/requests/0/custom_id") { *token = json!("{uuid}"); }
        assert_eq!(body, expected["body"], "{id}: request {index}");
    }
}

#[tokio::test]
async fn sends_with_ignored_or_unlisted_tools_store_what_typescript_does() {
    let (definitions, oracle) = oracle();
    let recordings = list(&oracle, "cases");
    let first = &recordings[0]["result"];
    for (case, record) in list(&definitions, "cases").iter().zip(recordings) {
        let id = case["id"].as_str().unwrap();
        assert_eq!(record["id"], id);
        // A declared Claude tool is answered with and without the implicit page client.
        if id == "claude-declared" { replay(id, &record["result"], first, false).await; }
        replay(id, &record["result"], first, true).await;
    }
}

async fn replay(id: &str, result: &Value, first: &Value, page_calls: bool) {
    let (harness, server, execution, lists, providers) = send(result, first, page_calls, false).await;
    assert_eq!(phase(&execution), Phase::Completed, "{id}: {execution:?}");
    assert_wire(&server, list(result, "requests"), id);
    assert_eq!(providers, list(result, "requests").iter().filter(|request| request["path"].is_null()).count(), "{id}: provider calls");
    let mut sent = 0;
    let expected: Vec<_> = list(result, "events").iter().filter_map(|event| {
        if event == "list" { return Some(sent); }
        sent += 1;
        None
    }).collect();
    assert_eq!(lists, expected, "{id}: requests before each listing");
    assert!(execution.tool_alerts.is_empty(), "{id}: {:?}", execution.tool_alerts);
    let chat = harness.conversation();
    let rows = list(&chat, "message");
    assert_eq!(rows.len(), harness.message_count + 1, "{id}");
    let row = rows.last().unwrap();
    assert_eq!((&row["data"], &row["generationInfo"]["model"]), (&result["text"], &result["model"]), "{id}");
    assert_eq!(chat.get("toolCalls").cloned().unwrap_or_else(|| json!({})), result["toolCalls"], "{id}: tool records");
}

#[tokio::test]
async fn a_stop_during_the_listing_never_reaches_the_plugin() {
    let (_, oracle) = oracle();
    let result = &list(&oracle, "cases")[0]["result"];
    let (harness, _, execution, lists, providers) = send(result, result, true, true).await;
    assert_eq!(phase(&execution), Phase::Cancelled, "{execution:?}");
    assert_eq!((lists, providers), (vec![0], 0));
    assert_eq!(harness.messages().len(), harness.message_count);
}

#[tokio::test]
async fn a_send_whose_page_serves_no_tools_fails_before_its_first_request() {
    let (_, oracle) = oracle();
    let result = &list(&oracle, "cases")[0]["result"];
    let (harness, server, execution, lists, providers) = send(result, result, false, false).await;
    assert_eq!(phase(&execution), Phase::Failed, "{execution:?}");
    assert_eq!((server.requests().len(), lists, providers), (0, vec![], 0));
    assert_eq!(harness.messages().len(), harness.message_count);
}

#[tokio::test]
async fn an_image_prompt_request_offers_the_tools_of_the_selected_module_only_with_its_switch_on() {
    for offered in [false, true] { image_prompt(offered).await; }
}

async fn image_prompt(offered: bool) {
    let chat = |message: Value| Reply::Respond { status: "200 OK", body: json!({"choices":[{"message":message}]}).to_string().into_bytes() };
    let mut replies = vec![ollama_reply(r#""The moon rose.""#, None)];
    if offered {
        replies.push(chat(json!({"role":"assistant","content":"","tool_calls":[
            {"id":"call_1","type":"function","function":{"name":"rollDice","arguments":"{\"notation\":\"1d1\"}"}}]})));
    }
    replies.push(chat(json!({"role":"assistant","content":"[moonlight]"})));
    let server = serve(replies).await;
    let mut harness = setup(&server.origin, json!({
        "igpPrompt":"<|im_start|>user\nReply: {{lastmessage}}<|im_end|>", "subModel":"xcustom:::aux",
        "customModels":[{"id":"xcustom:::aux","internalId":"synthetic","name":"Synthetic","format":0,"tokenizer":11,"flags":[],
            "url":format!("{}/v1/chat/completions", server.origin),"key":"synthetic","params":""}],
        "modules":[{"id":"dice","mcp":{"url":"internal:dice"}}],"enabledModules":["dice"],"risunestMcpEmotion":offered,
    }), None);
    let mut capture = output_host(false);
    capture.page_calls = true;
    harness.intent.host = Some(capture);
    let mut ready = harness.ready().await;
    ready.attach_tools(crate::native_mcp::McpOwner::default());
    let port = Arc::new(HostPort::for_page(Default::default()).with_mcp());
    ready.attach_host_port(|| Some(port.clone()));
    // The page takes over the reply before the image prompt is asked for.
    let page = async {
        let consumer = uuid::Uuid::new_v4();
        let HostExchange::Call { id, .. } = port.exchange(consumer, true, None, None, WAIT).await.unwrap() else { panic!("no reply for the page") };
        let part = serde_json::from_value(json!({"id":id,"index":0,"last":true,"text":r#"{"ok":true}"#})).unwrap();
        port.exchange(consumer, true, Some(id), Some(part), Duration::ZERO).await.unwrap();
    };
    let (execution, ()) = tokio::join!(finish(harness.execute(ready)), page);
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    let requests = server.requests();
    let paths = ["/api/chat", "/v1/chat/completions", "/v1/chat/completions"];
    assert_eq!(requests.iter().map(|request| request.path.as_str()).collect::<Vec<_>>(), paths[..if offered { 3 } else { 2 }]);
    let body: Value = serde_json::from_slice(&requests[1].body).unwrap();
    assert_eq!(body["messages"], json!([{"role":"user","content":"Reply: The moon rose."}]));
    assert_eq!(body["tools"][0]["function"]["name"], if offered { json!("rollDice") } else { Value::Null }, "{body}");
    if offered {
        let body: Value = serde_json::from_slice(&requests[2].body).unwrap();
        assert_eq!(body["messages"][2]["content"], "Rolled 1d1: 1 (Details: 1d1: [1] = 1)");
    }
    // The empty text of the tool round stands before the answer.
    let prompt = if offered { "\n\n\n\n[moonlight]" } else { "[moonlight]" };
    assert_eq!(harness.messages().last().unwrap()["data"], format!("The moon rose.{prompt}"));
}
