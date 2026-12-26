//! Throwaway checks: they print what they see.
use super::*;
use super::plugin_editoutput::{answer, next_call, sampled};
use crate::native_generation::{cbs::PluginCapture, host_port::{HostExchange, HostPort}, owner};
use std::time::{Duration, Instant};

fn lua(code: &str) -> Value {
    json!([{"type":"manual","comment":"","conditions":[],"effect":[{"type":"triggerlua","code":code}]}])
}
fn line(text: &str, done: bool) -> Vec<u8> { stream_line(&json!({"message":{"content":text},"done":done})) }
fn later(ms: u64) -> Option<Arc<Notify>> {
    let gate = Arc::new(Notify::new());
    tokio::spawn({ let gate = gate.clone(); async move { tokio::time::sleep(Duration::from_millis(ms)).await; gate.notify_one(); } });
    Some(gate)
}
/// A chat on screen: it reads until the reply ends, and answers what it saw.
pub(super) fn screen(live: &Arc<super::super::live_output::LiveOutput>) -> tokio::task::JoinHandle<Vec<String>> {
    let live = live.clone();
    tokio::spawn(async move {
        let (mut have, mut seen) = (0, Vec::new());
        loop {
            let read = serde_json::to_value(live.read(Some(have), Duration::from_secs(20), None).await).unwrap();
            if let Some(text) = live.newest() { if seen.last().map(String::as_str) != Some(&*text) { seen.push(text.to_string()); } }
            if read["closed"] == true { return seen; }
            have = read["sequence"].as_str().unwrap().parse().unwrap();
        }
    })
}
pub(super) fn stored(harness: &Harness) -> Value {
    let rows = harness.messages();
    if rows.len() > harness.message_count { rows.last().unwrap()["data"].clone() } else { json!(null) }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn review_a_handler_that_fails_late() {
    super::super::commands::host_init(USER_AGENT).unwrap();
    for (wait, more) in [(0, false), (1_200, false), (2_600, false), (2_600, true)] {
        let mut steps = vec![(line("One,", false), None), (line(" two.", false), later(700))];
        if more { steps.push((line(" three.", false), later(1_500))); }
        steps.push((line("", true), later(5_000)));
        let server = serve(vec![Reply::Stream(steps)]).await;
        let code = format!(r#"listenEdit("editOutput", function(id, value)
            if value ~= "One," then if {wait} > 0 then sleep(id, {wait}):await() end error("synthetic") end
            return value .. " (edited)" end)"#);
        let mut harness = output_harness(&server.origin, &json!({"root":{"useStreaming":true},"character":{"triggerscript":lua(&code)}}));
        let ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let task = harness.execute(ready);
        server.seen().await;
        let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
        let page = screen(&live);
        let execution = finish(task).await;
        println!("REVIEW fails-late wait={wait} more={more}: {:?} {:?} stored={} seen={:?}", phase(&execution),
            execution.diagnostic.as_ref().map(|value| value.failure.clone()), stored(&harness), page.await.unwrap());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn review_stop_elsewhere_while_a_plugin_works_on_the_last_text() {
    for last in ["", " three."] {
        let end = Arc::new(Notify::new());
        let server = serve(vec![Reply::Stream(vec![(line("One, two.", false), None), (line(last, true), Some(end.clone()))])]).await;
        let mut harness = sampled(output_harness(&server.origin, &json!({"root":{"useStreaming":true}})), 1, 0);
        let mut ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let port = Arc::<HostPort>::default();
        ready.attach_host_port(|| Some(port.clone()));
        let task = harness.execute(ready);
        server.seen().await;
        let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
        let reading = tokio::spawn({ let live = live.clone(); async move { live.read(Some(0), Duration::from_secs(20), None).await } });
        let consumer = uuid::Uuid::new_v4();
        let (_, call) = next_call(&port, consumer, &mut None).await;
        reading.abort();
        end.notify_one();
        tokio::time::sleep(Duration::from_millis(400)).await;
        let pressed = Instant::now();
        live.stop(false, owner::STREAM_STOP_LIMIT).await;
        let waited = pressed.elapsed();
        service::cancel_generation(&mut harness.store, &ticket).unwrap();
        let execution = finish(task).await;
        println!("REVIEW plugin-last last={last:?}: first call {} stop waited {waited:?}, {:?} stored={}", call["text"], phase(&execution), stored(&harness));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn review_gemini_interceptor_beside_a_handler() {
    let event = |text: &str| format!("data: {}\n\n", json!({"candidates":[{"content":{"role":"model","parts":[{"text":text}]}}]})).into_bytes();
    for (handlers, stop) in [(1, false), (0, false), (1, true)] {
        let server = serve(vec![Reply::EventStream { content_type: Some("text/event-stream"), interrupted: false,
            steps: vec![(event("One,"), None), (event(" two."), later(500)), (event(" three."), later(700))] }]).await;
        let mut harness = output_harness(&server.origin, &json!({"root":{"useStreaming":true},"preset":{"aiModel":"reverse_proxy","customAPIFormat":5,
            "customProxyRequestModel":"synthetic-model","proxyKey":"synthetic-key","forceReplaceUrl":format!("{}/v1/chat/completions", server.origin)}}));
        let mut capture = output_host(false);
        capture.plugins = Some(PluginCapture { settled: true, edit_output: handlers, body_intercepters: 1, ..Default::default() });
        harness.intent.host = Some(capture);
        let mut ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let port = Arc::<HostPort>::default();
        ready.attach_host_port(|| Some(port.clone()));
        let task = harness.execute(ready);
        let consumer = uuid::Uuid::new_v4();
        let mut calls = Vec::new();
        let mut delivered = None;
        let mut page = None;
        let started = Instant::now();
        while !task.is_finished() && started.elapsed() < Duration::from_secs(30) {
            let next = match delivered.take() { Some(next) => next, None => port.exchange(consumer, true, None, None, Duration::from_millis(300)).await.unwrap() };
            if page.is_none() {
                if let Some(live) = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket) {
                    if !server.requests().is_empty() { page = Some((screen(&live), live)); }
                }
            }
            let wire = serde_json::to_value(&next).unwrap();
            let HostExchange::Call { id, .. } = next else { if matches!(next, HostExchange::Closed) { break } else { continue } };
            let call = &wire["call"];
            calls.push(format!("{}ms {} {} {}", started.elapsed().as_millis(), call["kind"].as_str().unwrap(), call["label"], call["text"]));
            let reply = if call["kind"] == "bodyIntercepter" {
                if call["label"].as_str().unwrap().starts_with("meta") { json!({"ok":true}) } else {
                    let body = call["body"].as_str().map_or_else(|| call["body"].to_string(), str::to_owned);
                    json!({"ok":true,"value":body})
                }
            } else {
                tokio::time::sleep(Duration::from_millis(1_500)).await;
                if stop {
                    let live = &page.as_ref().unwrap().1;
                    let pressed = Instant::now();
                    live.stop(false, owner::STREAM_STOP_LIMIT).await;
                    calls.push(format!("stop waited {:?}", pressed.elapsed()));
                    service::cancel_generation(&mut harness.store, &ticket).unwrap();
                    break;
                }
                json!({"ok":true,"value":format!("{} (edited)", call["text"].as_str().unwrap())})
            };
            delivered = answer(&port, consumer, id, &reply.to_string()).await;
        }
        let execution = finish(task).await;
        println!("REVIEW gemini handlers={handlers} stop={stop}: {:?} {:?} stored={} calls={calls:#?}", phase(&execution),
            execution.diagnostic.as_ref().map(|value| value.failure.clone()), stored(&harness));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn review_two_replies_share_the_lua_thread() {
    super::super::commands::host_init(USER_AGENT).unwrap();
    let code = r#"listenEdit("editOutput", function(id, value) sleep(id, 700):await() return value .. " (edited)" end)"#;
    let mut sends = Vec::new();
    for name in ["A", "B"] {
        let mut steps = vec![(line(&format!("{name}1"), false), None)];
        for part in 2..=6 { steps.push((line(&format!(" {name}{part}"), false), later(part * 300))); }
        steps.push(if name == "A" { (Vec::new(), Some(Arc::default())) } else { (line("", true), later(2_500)) });
        let server = serve(vec![Reply::Stream(steps)]).await;
        let mut harness = output_harness(&server.origin, &json!({"root":{"useStreaming":true},"character":{"triggerscript":lua(code)}}));
        let ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let task = harness.execute(ready);
        server.seen().await;
        let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
        let page = screen(&live);
        sends.push((server, harness, ticket, task, live, page));
    }
    tokio::time::sleep(Duration::from_millis(2_100)).await;
    let (_, harness, ticket, task, live, page) = &mut sends[0];
    page.abort();
    let pressed = Instant::now();
    live.stop(false, owner::STREAM_STOP_LIMIT).await;
    let waited = pressed.elapsed();
    service::cancel_generation(&mut harness.store, ticket).unwrap();
    let execution = tokio::time::timeout(Duration::from_secs(60), task).await.unwrap().unwrap();
    println!("REVIEW two A: stop waited {waited:?}, ended after {:?}, {:?} stored={}", pressed.elapsed(), phase(&execution), stored(harness));
    let (_, harness, _, task, _, page) = sends.pop().unwrap();
    let execution = finish(task).await;
    println!("REVIEW two B: {:?} stored={} seen={:?} after {:?}", phase(&execution), stored(&harness), page.await.unwrap(), pressed.elapsed());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn review_slow_regex_without_handlers() {
    // The provider goes on while a costly regex works; a Stop in a chat that was left, and one that ends.
    let run = "a".repeat(2_500);
    for (stop, on_screen) in [(true, false), (true, true), (false, true)] {
        let mut steps = vec![(line(&format!("One {run}"), false), None), (line(" two", false), later(400)), (line(" three", false), later(500))];
        steps.push(if stop { (Vec::new(), Some(Arc::default())) } else { (line("", true), later(800)) });
        let server = serve(vec![Reply::Stream(steps)]).await;
        let mut harness = output_harness(&server.origin, &json!({"root":{"useStreaming":true},"character":{
            "customscript":[output_rule("a*a*c", "never"), output_rule("three", "three!"), output_rule("a{100,}", "RUN")]}}));
        let ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let task = harness.execute(ready);
        server.seen().await;
        let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
        let page = screen(&live);
        let started = Instant::now();
        let mut waited = Duration::ZERO;
        if stop {
            tokio::time::sleep(Duration::from_millis(900)).await;
            if !on_screen { page.abort(); }
            let pressed = Instant::now();
            let shown = live.newest();
            live.stop(on_screen, owner::STREAM_STOP_LIMIT).await;
            waited = pressed.elapsed();
            println!("REVIEW regex shown at Stop {shown:?}");
            service::cancel_generation(&mut harness.store, &ticket).unwrap();
        }
        let execution = finish(task).await;
        println!("REVIEW regex stop={stop} on_screen={on_screen}: waited {waited:?} total {:?} {:?} {:?} stored={} seen={:?}", started.elapsed(),
            phase(&execution), execution.diagnostic.as_ref().map(|value| value.failure.clone()), stored(&harness), page.await.ok());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn review_anthropic_overload_beside_a_handler() {
    super::super::commands::host_init(USER_AGENT).unwrap();
    let code = r#"listenEdit("editOutput", function(id, value) sleep(id, 900):await() return value .. " (edited)" end)"#;
    let event = |value: Value| format!("data: {value}\n\n").into_bytes();
    let delta = |text: &str| event(json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}));
    let overload = || event(json!({"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}));
    let stream = |steps| Reply::EventStream { content_type: Some("text/event-stream"), steps, interrupted: false };
    for cut in [false, true] {
        let second = if cut { Reply::EventStream { content_type: Some("text/event-stream"), interrupted: true,
            steps: vec![(delta("Fresh,"), None), (delta(" whole."), later(1_800))] } } else { stream(vec![(delta("Fresh,"), None), (delta(" whole."), later(1_800))]) };
        let server = serve(vec![stream(vec![(delta("One,"), None), (overload(), later(500))]), second]).await;
        let mut harness = output_harness(&server.origin, &json!({"root":{"useStreaming":true,"antiServerOverloads":true,"requestRetrys":0.5},
            "character":{"triggerscript":lua(code)},"preset":{"aiModel":"reverse_proxy","customAPIFormat":2,
            "customProxyRequestModel":"synthetic-model","proxyKey":"synthetic-key","forceReplaceUrl":format!("{}/v1/messages", server.origin)}}));
        let ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let task = harness.execute(ready);
        server.seen().await;
        let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
        let page = screen(&live);
        let execution = finish(task).await;
        println!("REVIEW overload cut={cut}: requests {} {:?} {:?} stored={} seen={:?}", server.requests().len(), phase(&execution),
            execution.diagnostic.as_ref().map(|value| value.failure.clone()), stored(&harness), page.await.unwrap());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn review_provider_cut_beside_a_handler() {
    super::super::commands::host_init(USER_AGENT).unwrap();
    // The connection breaks while the handler works on the first text, on screen and after the chat was left.
    for (wait, on_screen) in [(1_000, true), (1_000, false), (3_000, true)] {
        let code = format!(r#"listenEdit("editOutput", function(id, value) sleep(id, {wait}):await() return value .. " (edited)" end)"#);
        let server = serve(vec![Reply::InterruptedStream(vec![(line("One,", false), None), (line(" two.", false), later(500))])]).await;
        let mut harness = output_harness(&server.origin, &json!({"root":{"useStreaming":true},"character":{"triggerscript":lua(&code)}}));
        let ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let task = harness.execute(ready);
        server.seen().await;
        let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
        let page = screen(&live);
        if !on_screen { tokio::time::sleep(Duration::from_millis(300)).await; page.abort(); }
        let started = Instant::now();
        let execution = finish(task).await;
        println!("REVIEW cut wait={wait} on_screen={on_screen}: {:?} {:?} stored={} seen={:?} after {:?}", phase(&execution),
            execution.diagnostic.as_ref().map(|value| value.failure.clone()), stored(&harness), page.await.ok(), started.elapsed());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn review2_a_reply_beside_another_that_is_stopped() {
    super::super::commands::host_init(USER_AGENT).unwrap();
    // One reply alone, two without a Stop, and two of which the first is stopped at different times. `end` is when the last line comes.
    for (others, stop_at, end) in [(0, None, 2_500), (0, None, 1_700), (1, None, 2_500), (1, None, 6_000), (1, Some(1_000), 2_500), (1, Some(2_100), 2_500),
        (1, Some(2_100), 2_500), (1, Some(2_400), 2_500), (1, Some(2_700), 2_500), (1, Some(2_100), 6_000), (2, Some(2_100), 2_500)] {
        let code = r#"listenEdit("editOutput", function(id, value) sleep(id, 700):await() return value .. " (edited)" end)"#;
        let mut sends = Vec::new();
        for index in 0..=others {
            let name = ["B", "A", "C"][index];
            let mut steps = vec![(line(&format!("{name}1"), false), None)];
            for part in 2..=6 { steps.push((line(&format!(" {name}{part}"), false), later(part * 300))); }
            steps.push(if name == "B" || stop_at.is_none() { (line("", true), later(end)) } else { (Vec::new(), Some(Arc::default())) });
            let server = serve(vec![Reply::Stream(steps)]).await;
            let mut harness = output_harness(&server.origin, &json!({"root":{"useStreaming":true},"character":{"triggerscript":lua(code)}}));
            let ready = harness.ready().await;
            let ticket = ready.ticket().clone();
            let task = harness.execute(ready);
            server.seen().await;
            let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
            let page = screen(&live);
            sends.push((name, server, harness, ticket, task, live, page));
        }
        let begun = Instant::now();
        if let Some(at) = stop_at {
            tokio::time::sleep(Duration::from_millis(at)).await;
            for (_, _, harness, ticket, _, live, page) in sends.iter_mut().skip(1) {
                page.abort();
                live.stop(false, owner::STREAM_STOP_LIMIT).await;
                service::cancel_generation(&mut harness.store, ticket).unwrap();
            }
        }
        for (name, _server, harness, _, task, _, page) in sends {
            let execution = finish(task).await;
            println!("REVIEW2 others={others} stop_at={stop_at:?} end={end} {name}: {:?} {:?} message={:?} stored={} seen={:?} after {:?}", phase(&execution),
                execution.diagnostic.as_ref().map(|value| value.failure.clone()),
                execution.diagnostic.as_ref().and_then(|value| value.message.as_deref().map(String::from_utf16_lossy)),
                stored(&harness), page.await.ok(), begun.elapsed());
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn review3_a_plugin_that_fails_late() {
    for (wait, on_screen, reply) in [(200, true, r#"{"ok":false,"message":"Synthetic."}"#), (2_800, true, r#"{"ok":false,"message":"Synthetic."}"#),
        (2_800, false, r#"{"ok":false,"message":"Synthetic."}"#), (2_800, true, "not json")] {
        let mut steps = vec![(line("One,", false), None), (line(" two.", false), later(700)), (line(" three.", false), later(1_200))];
        steps.push((line("", true), later(8_000)));
        let server = serve(vec![Reply::Stream(steps)]).await;
        let mut harness = sampled(output_harness(&server.origin, &json!({"root":{"useStreaming":true}})), 1, 0);
        let mut ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let port = Arc::<HostPort>::default();
        ready.attach_host_port(|| Some(port.clone()));
        let task = harness.execute(ready);
        server.seen().await;
        let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
        let page = screen(&live);
        let consumer = uuid::Uuid::new_v4();
        let (id, _) = next_call(&port, consumer, &mut None).await;
        let mut delivered = answer(&port, consumer, id, r#"{"ok":true,"value":"One, (edited)"}"#).await;
        let (id, call) = next_call(&port, consumer, &mut delivered).await;
        if !on_screen { page.abort(); }
        tokio::time::sleep(Duration::from_millis(wait)).await;
        let _ = answer(&port, consumer, id, reply).await;
        let started = Instant::now();
        while !task.is_finished() && started.elapsed() < Duration::from_secs(12) {
            if let HostExchange::Call { id, .. } = port.exchange(consumer, true, None, None, Duration::from_millis(300)).await.unwrap() {
                let _ = answer(&port, consumer, id, reply).await;
            }
        }
        let execution = finish(task).await;
        println!("REVIEW3 plugin-fails wait={wait} on_screen={on_screen} reply={reply}: call {} {:?} {:?} stored={} seen={:?} after {:?}", call["text"],
            phase(&execution), execution.diagnostic.as_ref().map(|value| value.failure.clone()), stored(&harness), page.await.ok(), started.elapsed());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn review3_passes_of_a_reply_without_handlers() {
    let event = |text: &str| format!("data: {}\n\n", json!({"candidates":[{"content":{"role":"model","parts":[{"text":text}]}}]})).into_bytes();
    for interceptors in [0, 1] {
        let server = serve(vec![Reply::EventStream { content_type: Some("text/event-stream"), interrupted: false,
            steps: vec![(event("One,"), None), (event(" 2."), later(600)), (event(" two."), later(640))] }]).await;
        let mut harness = output_harness(&server.origin, &json!({"root":{"useStreaming":true},"preset":{"aiModel":"reverse_proxy","customAPIFormat":5,
            "customProxyRequestModel":"synthetic-model","proxyKey":"synthetic-key","forceReplaceUrl":format!("{}/v1/chat/completions", server.origin)},
            "character":{"viewScreen":"emotion","emotionImages":[["Happy","assets/happy.png"]],"customscript":[output_rule("two", "@@emo Happy")]}}));
        let mut capture = output_host(false);
        capture.plugins = Some(PluginCapture { settled: true, body_intercepters: interceptors, ..Default::default() });
        harness.intent.host = Some(capture);
        let mut ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let port = Arc::<HostPort>::default();
        ready.attach_host_port(|| Some(port.clone()));
        let task = harness.execute(ready);
        let consumer = uuid::Uuid::new_v4();
        let mut live = None;
        while !task.is_finished() {
            if live.is_none() && !server.requests().is_empty() { live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).map(|live| (screen(&live), live)); }
            let next = port.exchange(consumer, true, None, None, Duration::from_millis(50)).await.unwrap();
            let call = serde_json::to_value(&next).unwrap()["call"].take();
            if let HostExchange::Call { id, .. } = next {
                let body = call["body"].as_str().map_or_else(|| call["body"].to_string(), str::to_owned);
                let reply = if call["label"].as_str().unwrap().starts_with("meta") { json!({"ok":true}) } else { json!({"ok":true,"value":body}) };
                answer(&port, consumer, id, &reply.to_string()).await;
            }
        }
        let execution = finish(task).await;
        let (page, live) = live.unwrap();
        println!("REVIEW3 emotions interceptors={interceptors}: {:?} stored={} emotions={:?} seen={:?}", phase(&execution), stored(&harness),
            live.emotions().map(|emotions| (emotions.count, emotions.names)), page.await.ok());
    }
}
