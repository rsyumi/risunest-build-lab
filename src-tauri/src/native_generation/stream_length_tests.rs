//! A streamed reply is stored whole, however many reads it takes, and its scripts can read a long chat.
use super::{output_harness, output_host, phase, Phase};
use crate::native_generation::{cbs::PluginCapture, ollama_transport_tests::generation::loopback::{respond, serve, End}, inputs::SendMode, live_output::LiveOutput, owner::{self, OwnerExecution, OwnerLimits}};
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};
use tokio::sync::Notify;

/// A provider family: its preset, and one event with a text or with a thought.
struct Route { name: &'static str, format: Option<u32>, event: fn(&str, bool) -> Value }

const ROUTES: [Route; 5] = [
    Route { name: "chat completions", format: Some(0), event: |text, thought| {
        let delta = if thought { json!({"content":"","reasoning_content":text}) } else { json!({"content":text}) };
        json!({"id":"chatcmpl-synthetic","object":"chat.completion.chunk","created":1,"model":"synthetic-model",
            "choices":[{"index":0,"delta":delta,"finish_reason":null}]})
    } },
    Route { name: "responses", format: Some(18), event: |text, _| json!({"type":"response.output_text.delta","item_id":"msg_1","output_index":0,"delta":text}) },
    Route { name: "claude", format: Some(2), event: |text, thought| {
        let delta = if thought { json!({"type":"thinking_delta","thinking":text}) } else { json!({"type":"text_delta","text":text}) };
        json!({"type":"content_block_delta","index":0,"delta":delta})
    } },
    Route { name: "gemini", format: Some(5), event: |text, thought| {
        let part = if thought { json!({"text":text,"thought":true}) } else { json!({"text":text}) };
        json!({"candidates":[{"content":{"role":"model","parts":[part]}}]})
    } },
    Route { name: "ollama", format: None, event: |text, thought| {
        let message = if thought { json!({"role":"assistant","content":"","thinking":text}) } else { json!({"role":"assistant","content":text}) };
        json!({"model":"synthetic-model","message":message,"done":false})
    } },
];

/// Sends once and answers with `thoughts` and then `texts` events of `piece`. Returns the execution and the stored reply.
async fn send(route: &Route, piece: &'static str, thoughts: usize, texts: usize, handler: Option<&str>, limits: OwnerLimits) -> (OwnerExecution, String) {
    let mut parts = vec![route.part(piece, true); thoughts];
    parts.extend(vec![route.part(piece, false); texts]);
    if route.format.is_none() {
        parts.push(b"{\"model\":\"synthetic-model\",\"message\":{\"role\":\"assistant\",\"content\":\"\"},\"done\":true}\n".to_vec());
    }
    send_parts(route, parts, handler, limits).await
}

impl Route {
    fn kind(&self) -> &'static str { if self.format.is_none() { "application/x-ndjson" } else { "text/event-stream" } }

    fn preset(&self, origin: &str) -> Value {
        match self.format {
            Some(format) => json!({"aiModel":"reverse_proxy","customAPIFormat":format,"customProxyRequestModel":"synthetic-model",
                "proxyKey":"synthetic-key","forceReplaceUrl":format!("{origin}/v1/chat/completions")}),
            None => json!({"aiModel":"ollama-hosted"}),
        }
    }

    fn part(&self, text: &str, thought: bool) -> Vec<u8> {
        let event = (self.event)(text, thought);
        if self.format.is_none() { format!("{event}\n") } else { format!("data: {event}\n\n") }.into_bytes()
    }
}

/// A chat whose Lua output handler does `work` with a text before it marks it.
fn edited_harness(route: &Route, origin: &str, work: &str, continued: bool) -> super::Harness {
    crate::native_generation::commands::host_init(super::USER_AGENT).unwrap();
    let code = format!(r#"listenEdit("editOutput", function(id, value) {work} return value .. " (edited)" end)"#);
    let mut data = json!({"root":{"useStreaming":true},"preset":route.preset(origin),"character":{
        "triggerscript":[{"type":"manual","comment":"","conditions":[],"effect":[{"type":"triggerlua","code":code}]}]}});
    if continued {
        data["messages"] = json!([{"role":"user","data":"Question.","chatId":"question"},
            {"role":"char","data":"Zero, ","chatId":"reply","saying":"character","time":42}]);
    }
    let mut harness = output_harness(origin, &data);
    if continued { harness.intent.mode = SendMode::Continue { used_continue_tokens: 0 }; }
    harness
}

/// Has the handler start on the first part of a reply. A part that comes before a page waits for it is only kept.
async fn start_handler(live: &LiveOutput, first: &Notify) {
    live.wait_for_reader(1).await;
    first.notify_one();
    // A busy machine can see the handler only after it has answered.
    tokio::select! { () = live.wait_for_kept() => {} _ = live.wait_for_publication(0) => {} }
}

/// Sends once and answers with `parts`. Returns the execution and the stored reply. With a handler, a page reads the reply,
/// and the other parts come while the handler works on the first.
async fn send_parts(route: &Route, parts: Vec<Vec<u8>>, handler: Option<&str>, limits: OwnerLimits) -> (OwnerExecution, String) {
    let [first, rest] = [(); 2].map(|()| Arc::new(Notify::new()));
    let mut steps: Vec<_> = parts.into_iter().map(|part| (part, None)).collect();
    if handler.is_some() { (steps[0].1, steps[1].1) = (Some(first.clone()), Some(rest.clone())); }
    let server = super::loopback::serve(vec![super::Reply::EventStream { content_type: Some(route.kind()), steps, interrupted: false }]).await;
    let mut harness = match handler {
        Some(work) => edited_harness(route, &server.origin, work, false),
        None => output_harness(&server.origin, &json!({"root":{"useStreaming":true},"preset":route.preset(&server.origin)})),
    };
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let task = harness.execute_with(ready, limits);
    server.seen().await;
    if handler.is_some() {
        let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
        tokio::spawn({ let live = live.clone(); async move {
            let mut have = 0;
            loop {
                let read = serde_json::to_value(live.read(Some(have), Duration::from_secs(20), None).await).unwrap();
                if read["closed"] == true { return; }
                have = read["sequence"].as_str().unwrap().parse().unwrap();
            }
        } });
        start_handler(&live, &first).await;
        rest.notify_one();
    }
    let execution = tokio::time::timeout(Duration::from_secs(600), task).await.expect("the send did not end").unwrap();
    assert_eq!(server.requests().len(), 1, "{}", route.name);
    let stored = harness.messages().last().unwrap()["data"].as_str().unwrap().to_owned();
    (execution, stored)
}

fn pieces(text: &str, piece: &str) -> usize { text.matches(piece).count() }

// What one read may spend is far below what the whole reply costs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_streamed_reply_is_not_bound_by_the_work_of_all_its_reads() {
    let mut limits = OwnerLimits::production();
    limits.transport.decode.input_quantum = 4096;
    limits.transport.decode.output_quantum = 4096;
    limits.transport.decode.max_encoded_bytes = 64 * 1024;
    limits.transport.decode.max_layer_decoded_bytes = 64 * 1024;
    limits.transport.decode.max_total_decoded_bytes = 64 * 1024;
    limits.compat.max_work = 1 << 20;
    limits.compat.max_values = 1 << 13;
    for route in &ROUTES {
        let (execution, stored) = send(route, "abcd", 0, 4_000, None, limits).await;
        assert_eq!(phase(&execution), Phase::Completed, "{}: {:?}", route.name, execution.diagnostic);
        assert_eq!(pieces(&stored, "abcd"), 4_000, "{}", route.name);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_limit_reached_by_a_reply_keeps_what_came_and_names_the_reply() {
    let mut limits = OwnerLimits::production();
    limits.transport.max_stream_bytes = 64 * 1024;
    // The limit also holds for the text that arrives faster than its handler works.
    for (route, handler) in ROUTES.iter().flat_map(|route| [(route, None), (route, Some("sleep(id, 300):await()"))]) {
        let (execution, mut stored) = send(route, "abcd", 0, 4_000, handler, limits).await;
        assert_eq!(phase(&execution), Phase::Failed, "{}", route.name);
        if handler.is_some() { stored = stored.strip_suffix(" (edited)").expect("the handler has all of the text").to_owned(); }
        let failure = execution.diagnostic.unwrap().failure;
        assert_eq!((failure.category.as_str(), failure.stage.as_deref()), ("limit", Some("body")), "{}: {failure:?}", route.name);
        let kept = pieces(&stored, "abcd");
        assert!(kept > 100 && kept < 4_000 && stored.len() == kept * 4, "{}: {kept} of 4000", route.name);
    }
}

/// Stores a reply whose handler takes `wait` for the first text, while the provider sends the second and the third.
/// `stop` leaves the chat and stops. `continued` has the reply go on with a message.
async fn send_past_a_handler(route: &Route, wait: u32, stop: bool, continued: bool) -> (Phase, String) {
    let case = format!("{}, {wait} ms, stop={stop}, continued={continued}", route.name);
    let [first, second, third] = [(); 3].map(|()| Arc::new(Notify::new()));
    let mut steps = vec![(route.part("One,", false), Some(first.clone())), (route.part(" two.", false), Some(second.clone())),
        (route.part(" three.", false), Some(third.clone()))];
    if stop { steps.push((Vec::new(), Some(Arc::default()))); }
    else if route.format.is_none() { steps.push((b"{\"message\":{\"content\":\"\"},\"done\":true}\n".to_vec(), None)); }
    let server = super::loopback::serve(vec![super::Reply::EventStream { content_type: Some(route.kind()), steps, interrupted: false }]).await;
    let mut harness = edited_harness(route, &server.origin, &format!(r#"if not value:find("two") then sleep(id, {wait}):await() end"#), continued);
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let task = harness.execute(ready);
    server.seen().await;
    let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
    // The page has the handler start, and then leaves the chat.
    let page = tokio::spawn({ let live = live.clone(); async move { live.read(Some(0), Duration::from_secs(20), None).await } });
    start_handler(&live, &first).await;
    page.abort();
    second.notify_one();
    live.wait_for_arrival().await;
    third.notify_one();
    live.wait_for_kept_text(if continued { "Zero, One, two. three." } else { "One, two. three." }).await;
    assert!(live.newest().is_none(), "{case}: the stream waits for its handler");
    if stop {
        live.stop(false, owner::STREAM_STOP_LIMIT).await;
        super::service::cancel_generation(&mut harness.store, &ticket).unwrap();
    }
    let execution = super::finish(task).await;
    (phase(&execution), harness.messages().last().unwrap()["data"].as_str().unwrap().to_owned())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_text_that_arrives_while_an_output_handler_works_is_stored_for_every_provider() {
    // A handler that is slow answers for all the text of a chat that was left. One that does not end leaves it as it came.
    // The sends share one Lua thread, so they run one after another.
    for route in &ROUTES {
        for (wait, stop, continued, ended, expected) in [
            (1_500, true, false, Phase::Cancelled, "One, two. three. (edited)"),
            (4_500, true, true, Phase::Cancelled, "Zero, One, two. three."),
            (1_500, false, false, Phase::Completed, "One, two. three. (edited)"),
        ] {
            let (phase, text) = send_past_a_handler(route, wait, stop, continued).await;
            assert_eq!((phase, text.as_str()), (ended, expected), "{}, {wait} ms, stop={stop}, continued={continued}", route.name);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gemini_reply_passes_over_a_broken_event_and_keeps_an_unfinished_last_one() {
    let route = ROUTES.iter().find(|route| route.name == "gemini").unwrap();
    let event = |text| format!("data: {}", (route.event)(text, false));
    for (last, expected) in [(event(" last"), "first second last"), ("data: [DONE]".to_owned(), "first second")] {
        let parts = [event("first") + "\n\n", "data: {\"candidates\":[{\n\n".to_owned(), event(" second") + "\n\n", last];
        let (execution, stored) = send_parts(route, parts.map(String::into_bytes).to_vec(), None, OwnerLimits::production()).await;
        assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
        assert_eq!(stored, expected);
    }
}

// A reply whose handlers lost their page is stored as it came. Only a stream then leaves out why it ended.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cut_off_reply_says_so_unless_its_stream_is_stored_without_its_scripts() {
    for (streaming, lost) in [(false, false), (false, true), (true, false), (true, true)] {
        let field = if streaming { "delta" } else { "message" };
        let reply = json!({"choices":[{"index":0,field:{"role":"assistant","content":"Cut off."},"finish_reason":"length"}]});
        let (kind, body) = if streaming { ("text/event-stream", format!("data: {reply}\n\ndata: [DONE]\n\n")) }
            else { ("application/json", reply.to_string()) };
        let server = serve(move |_, _| vec![respond("200 OK", &[("Content-Type", kind)], vec![body.into_bytes()], End::Finish)]).await;
        let mut harness = output_harness(&server.origin, &json!({"root":{"useStreaming":streaming},"preset":{"aiModel":"reverse_proxy",
            "customAPIFormat":0,"customProxyRequestModel":"synthetic-model","proxyKey":"synthetic-key",
            "forceReplaceUrl":format!("{}/v1/chat/completions", server.origin)}}));
        if lost {
            let mut host = output_host(false);
            host.plugins = Some(PluginCapture { settled: true, edit_output: 1, ..Default::default() });
            harness.intent.host = Some(host);
        }
        let ready = harness.ready().await;
        let execution = tokio::time::timeout(Duration::from_secs(60), harness.execute(ready)).await.expect("the send did not end").unwrap();
        assert_eq!(phase(&execution), if lost { Phase::Failed } else { Phase::Completed }, "{:?}", execution.diagnostic);
        let rows = harness.messages();
        let row = rows.last().unwrap();
        assert_eq!(row["data"], "Cut off.");
        assert!(row["generationInfo"]["generationId"].is_string());
        let ended = ["stopReason", "truncated"].map(|field| row["generationInfo"].get(field).cloned());
        let expected = if streaming && lost { [None, None] } else { [Some(json!("length")), Some(json!(true))] };
        assert_eq!(ended, expected, "streaming={streaming} lost={lost}");
    }
}

// Stop came before the end of the stream, which alone tells why the reply ended.
#[tokio::test]
async fn a_continued_message_stopped_after_its_finish_reason_does_not_name_one() {
    let event = json!({"choices":[{"index":0,"delta":{"content":" more."},"finish_reason":"length"}]});
    let server = super::loopback::serve(vec![super::Reply::EventStream { content_type: Some("text/event-stream"), interrupted: false,
        steps: vec![(format!("data: {event}\n\n").into_bytes(), None), (Vec::new(), Some(Arc::new(tokio::sync::Notify::new())))] }]).await;
    let mut harness = output_harness(&server.origin, &json!({"root":{"useStreaming":true},"preset":{"aiModel":"reverse_proxy",
        "customAPIFormat":0,"customProxyRequestModel":"synthetic-model","proxyKey":"synthetic-key",
        "forceReplaceUrl":format!("{}/v1/chat/completions", server.origin)},
        "messages":[{"role":"user","data":"Question.","chatId":"question"},{"role":"char","data":"Cut","chatId":"reply","saying":"character",
            "time":42,"generationInfo":{"generationId":"earlier","stopReason":"length","truncated":true}}]}));
    harness.intent.mode = SendMode::Continue { used_continue_tokens: 0 };
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let task = harness.execute(ready);
    server.seen().await;
    let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
    super::wait_for_live_text(&live, |text| text == "Cut more.").await;
    super::service::cancel_generation(&mut harness.store, &ticket).unwrap();
    assert_eq!(phase(&super::finish(task).await), Phase::Cancelled);
    let rows = harness.messages();
    let row = rows.last().unwrap();
    assert_eq!((&row["data"], &row["chatId"]), (&json!("Cut more."), &json!("reply")));
    let info = row["generationInfo"].as_object().unwrap();
    assert_ne!(info["generationId"], "earlier");
    assert!(!info.contains_key("stopReason") && !info.contains_key("truncated"), "{info:?}");
}

// The limits of a real send, with 50,000 to 60,000 events for each reply.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "takes minutes in a debug build"]
async fn long_replies_are_stored_whole_under_the_production_limits() {
    for route in &ROUTES {
        for (piece, thoughts, texts) in [("abcd", 0, 25_000), ("abcd", 0, 50_000), ("가나", 0, 50_000), ("abcd", 50_000, 10_000)] {
            if thoughts != 0 && route.name == "responses" { continue; }
            let started = std::time::Instant::now();
            let (execution, stored) = send(route, piece, thoughts, texts, None, OwnerLimits::production()).await;
            println!("{}: {thoughts} thoughts and {texts} texts of {piece} in {:?}", route.name, started.elapsed());
            assert_eq!(phase(&execution), Phase::Completed, "{}: {:?}", route.name, execution.diagnostic);
            assert_eq!(pieces(&stored, piece), thoughts + texts, "{}", route.name);
        }
    }
}

// A chat of 30 MB, which a script reads and writes back after the reply.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs an optimized build: a script has five seconds"]
async fn output_scripts_read_and_write_a_long_chat_under_the_production_limits() {
    const ROWS: usize = 15_000;
    crate::native_generation::commands::host_init(super::USER_AGENT).unwrap();
    let text = "x".repeat(2_000);
    let messages = (0..ROWS).map(|index| json!({"role":if index % 2 == 0 { "user" } else { "char" },"data":text,"chatId":format!("row-{index}")}))
        .collect::<Vec<_>>();
    for (code, reply, first) in [
        ("listenEdit('editOutput', function(id, value) return value .. ' ' .. #getFullChat(id) end)", format!("Read. {ROWS}"), text.as_str()),
        ("function onOutput(id) local rows = getFullChat(id) rows[1].data = #rows .. ' rows' setFullChat(id, rows) end", "Read.".to_owned(), "15001 rows"),
    ] {
        let body = json!({"choices":[{"message":{"role":"assistant","content":"Read."}}]}).to_string().into_bytes();
        let server = serve(move |_, _| vec![respond("200 OK", &[("Content-Type", "application/json")], vec![body], End::Finish)]).await;
        let trigger = json!([{"comment":"","type":"manual","conditions":[],"effect":[{"type":"triggerlua","code":code}]}]);
        let mut harness = output_harness(&server.origin, &json!({"root":{"useStreaming":false},"messages":messages,"character":{"triggerscript":trigger},
            "preset":{"aiModel":"reverse_proxy","customAPIFormat":0,"customProxyRequestModel":"synthetic-model","proxyKey":"synthetic-key",
                "forceReplaceUrl":format!("{}/v1/chat/completions", server.origin)}}));
        let ready = harness.ready().await;
        let execution = tokio::time::timeout(Duration::from_secs(600), harness.execute(ready)).await.expect("the send did not end").unwrap();
        assert_eq!(phase(&execution), Phase::Completed, "{code}: {:?}", execution.diagnostic);
        let rows = harness.messages();
        assert_eq!((rows.len(), rows[ROWS]["data"].as_str().unwrap()), (ROWS + 1, reply.as_str()), "{code}");
        assert!(rows[0]["data"] == first, "{code}");
    }
}
