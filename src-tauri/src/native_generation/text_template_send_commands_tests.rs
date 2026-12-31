use super::{
    finish, journal, live_text, loopback, owner, phase, service, setup_database, text_fixture, Harness, Mutex, OwnerExecution, OwnerStore, Phase,
    ReadyPreparation, Reply, Ticket,
};
use super::super::preview::{self, Outcome, PreviewKind};
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::{net::{TcpListener, TcpStream}, task::JoinHandle};
use tokio_tungstenite::{tungstenite::{handshake::server::Request, Message}, WebSocketStream};

const MANCER_KEY: &str = "synthetic-mancer-header-4b7e";
const OVERLOAD: &str = r#"{"detail":"Synthetic overload."}"#;

fn text_harness(preset: Value, root: Value) -> Harness {
    setup_database(text_database(preset, root))
}

fn text_database(preset: Value, root: Value) -> Value {
    let fixture = text_fixture();
    let mut database = fixture["root"].clone();
    for (key, value) in root.as_object().unwrap() { database[key] = value.clone(); }
    let mut conversation = fixture["conversation"].clone();
    conversation["message"] = fixture["messages"].clone();
    let mut character = fixture["character"].clone();
    character["chats"] = json!([conversation]);
    database["characters"] = json!([character]);
    let mut record = fixture["preset"].clone();
    for (key, value) in preset.as_object().unwrap() { record[key] = value.clone(); }
    database["botPresets"] = json!([record]);
    database
}

fn ok(body: Value) -> Reply { Reply::Respond { status: "200 OK", body: body.to_string().into_bytes() } }

fn overloaded() -> Reply { Reply::Respond { status: "500 Internal Server Error", body: OVERLOAD.as_bytes().to_vec() } }

async fn send(harness: &mut Harness) -> OwnerExecution {
    let ticket = service::reserve_ollama(&mut harness.store, &harness.intent).unwrap();
    let ready = match harness.prepare(&ticket).await {
        Ok(ReadyPreparation::Ready(ready)) => ready,
        other => panic!("preparation did not become ready: {other:?}"),
    };
    finish(harness.execute(ready)).await
}

fn body(request: &loopback::Request) -> Value { serde_json::from_slice(&request.body).unwrap() }

fn stored_reply(harness: &Harness, before: &[Value]) -> (Value, Value) {
    let rows = harness.messages();
    assert_eq!(rows[..before.len()], before[..]);
    assert_eq!(rows.len(), before.len() + 1);
    let row = &rows[before.len()];
    (row["data"].clone(), row["generationInfo"]["model"].clone())
}

fn shown(execution: &OwnerExecution) -> (String, Option<u16>, Option<&'static str>, String) {
    let diagnostic = execution.diagnostic.as_ref().unwrap();
    (diagnostic.failure.category.clone(), diagnostic.failure.http_status, diagnostic.prefix,
        String::from_utf16_lossy(diagnostic.message.as_ref().unwrap()))
}

// Kobold sends one buffered request even with streaming on, its prompt rendered with the stored template.
#[tokio::test]
async fn kobold_sends_the_rendered_chat_template_and_stores_the_reply() {
    let server = loopback::serve(vec![ok(json!({"results":[{"text":"Synthetic Kobold reply."}]}))]).await;
    let mut harness = text_harness(json!({"aiModel":"kobold","koboldURL":server.origin,"instructChatTemplate":"chatml"}),
        json!({"useStreaming":true}));
    let before = harness.messages();
    let execution = send(&mut harness).await;
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!((requests[0].method.as_str(), requests[0].path.as_str()), ("POST", "/api/v1/generate"));
    assert_eq!(requests[0].header("x-api-key"), None);
    let body = body(&requests[0]);
    let prompt = body["prompt"].as_str().unwrap();
    assert!(prompt.starts_with("<|im_start|>system\nSynthetic main.") && prompt.ends_with("<|im_end|>\n<|im_start|>assistant\n"), "{prompt}");
    assert!(prompt.contains("<|im_start|>user\nSecond question."), "{prompt}");
    assert_eq!((&body["max_length"], &body["max_context_length"], &body["n"]), (&json!(64), &json!(4000), &json!(1)));
    assert_eq!(stored_reply(&harness, &before), (json!("Synthetic Kobold reply."), json!("kobold")));
}

// The Jinja template reads the local clock, persona and character names; the reply loses its `##\n` markers.
#[tokio::test]
async fn ooba_sends_a_jinja_template_with_the_names_and_stores_the_cleaned_reply() {
    let server = loopback::serve(vec![ok(json!({"choices":[{"text":"Synthetic ##\nOoba reply."}]}))]).await;
    let template = "{{ strftime_now('%Y-%m-%d %H:%M %b %B') }}\n{% for message in messages %}[{{ message.role }}|{{ risu_user }}|{{ risu_char }}] {{ message.content }}\n{% endfor %}";
    let mut harness = text_harness(json!({"aiModel":"ooba","textgenWebUIBlockingURL":format!("{}/api", server.origin),
        "instructChatTemplate":"jinja","JinjaTemplate":template}), json!({}));
    let now = 1_790_805_900_000_i64; // 2026-09-30 22:05 UTC.
    let months = |prefix: &str| (1..=12).map(|i| format!("{prefix}{i}")).collect::<Vec<_>>();
    harness.intent.host = Some(serde_json::from_value(json!({
        "timeZone": {"transitions": [[0, 0], [now, 32_400_000]], "end": now + 86_400_000},
        "monthNames": {"short": months("short"), "long": months("long")}, "regexExcluded": false
    })).unwrap());
    let before = harness.messages();
    let mut ready = harness.ready().await;
    ready.pin_template_clock(now as f64);
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!((requests[0].method.as_str(), requests[0].path.as_str()), ("POST", "/v1/completions"));
    assert_eq!(requests[0].header("x-api-key"), None);
    let body = body(&requests[0]);
    let prompt = body["prompt"].as_str().unwrap();
    assert!(prompt.starts_with("2026-10-01 07:05 short10 long10\n[system|Synthetic user|Synthetic character] Synthetic main."), "{prompt}");
    assert!(prompt.contains("[user|Synthetic user|Synthetic character] Second question."), "{prompt}");
    assert!(body["stop"].as_array().unwrap().contains(&json!("Synthetic user:")), "{body}");
    assert_eq!(stored_reply(&harness, &before), (json!("Synthetic Ooba reply."), json!("ooba")));
}

#[tokio::test]
async fn an_ooba_reply_reports_why_it_ended() {
    let server = loopback::serve(vec![ok(json!({"choices":[{"text":"Cut.","finish_reason":"length"}]}))]).await;
    let mut harness = text_harness(json!({"aiModel":"ooba","textgenWebUIBlockingURL":format!("{}/api", server.origin)}), json!({}));
    let mut ready = harness.ready().await;
    assert_eq!(ready.first_finish_reasons().await, [Some("length".to_owned())]);
}

#[tokio::test]
async fn ooba_jinja_uses_the_start_trigger_name_in_preview_and_on_the_wire() {
    super::super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let sub = || ok(json!({"choices":[{"text":"Trigger reply."}]}));
    let server = loopback::serve(vec![sub(), sub(), ok(json!({"choices":[{"text":"Synthetic reply."}]}))]).await;
    let mut database = text_database(json!({"aiModel":"ooba","textgenWebUIBlockingURL":format!("{}/api", server.origin),
        "instructChatTemplate":"jinja","JinjaTemplate":"Character: {{ risu_char }}"}), json!({}));
    database["characters"][0]["nickname"] = json!("Display nickname");
    database["characters"][0]["lowLevelAccess"] = json!(true);
    database["characters"][0]["triggerscript"] = json!([
        {"type":"start","comment":"","conditions":[],
            "effect":[{"type":"triggerlua","code":"function onStart(id) setName(id, 'Renamed character') end"}]},
        {"type":"start","comment":"","conditions":[],"effect":[
            {"type":"v2RunLLM","model":"model","value":"Question","valueType":"value","outputVar":"answer","indent":0}]}
    ]);
    let mut harness = setup_database(database);
    let snapshot = harness.store.generation_preview_snapshot(&harness.intent, true).unwrap();
    let emotions = Mutex::new(Vec::new());
    let Outcome::Body(preview) = preview::prepare(snapshot, PreviewKind::Body, &harness.host, None, Default::default(),
        harness.access.memory_cache().unwrap(), owner::MAX_REQUEST_BYTES, &emotions,
        async |_| unreachable!("Ooba does not read schema variables")).await else {
        panic!("missing Ooba body preview");
    };
    let preview: Value = serde_json::from_str(&preview).unwrap();
    assert_eq!(body(&server.requests()[0])["prompt"], "Character: Renamed character", "preview trigger request");
    assert_eq!(preview["body"]["prompt"], "Character: Renamed character");
    assert_eq!(harness.store.read_character("character", None).unwrap().unwrap().value["name"], "Synthetic character");
    let execution = send(&mut harness).await;
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    let requests = server.requests();
    assert_eq!(body(&requests[1])["prompt"], "Character: Renamed character", "send trigger request");
    assert_eq!(body(&requests[2])["prompt"], "Character: Renamed character", "main request");
    assert_eq!(harness.store.read_character("character", None).unwrap().unwrap().value["name"], "Renamed character");
}

// The stored stop strings go through the send's CBS after their `\n` escapes are read.
#[tokio::test]
async fn mancer_sends_its_header_and_the_evaluated_stop_strings() {
    let server = loopback::serve(vec![ok(json!({"results":[{"text":"Synthetic Mancer reply."}]}))]).await;
    let mut harness = text_harness(json!({"aiModel":"mancer","textgenWebUIBlockingURL":format!("{}/api", server.origin),
        "textgenWebUIStreamURL":server.origin.replace("http://", "ws://"),
        "instructChatTemplate":"chatml","localStopStrings":["{{user}}:\\n","END"]}), json!({"mancerHeader":MANCER_KEY}));
    let before = harness.messages();
    let execution = send(&mut harness).await;
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!((requests[0].method.as_str(), requests[0].path.as_str()), ("POST", "/api/v1/generate"));
    assert_eq!(requests[0].header("x-api-key"), Some(MANCER_KEY));
    let body = body(&requests[0]);
    assert_eq!(body["stopping_strings"], json!(["Synthetic user:\n", "END"]));
    assert!(body["prompt"].as_str().unwrap().ends_with("<|im_start|>assistant\n"), "{body}");
    assert_eq!(stored_reply(&harness, &before), (json!("Synthetic Mancer reply."), json!("mancer")));
    assert!(!journal(&harness.store).contains(MANCER_KEY));
}

#[tokio::test]
async fn mancer_stream_with_escaped_output_uses_the_buffered_request() {
    let server = loopback::serve(vec![ok(json!({"results":[{"text":"Buffered. system: hidden."}]}))]).await;
    let mut database = text_database(json!({"aiModel":"mancer","textgenWebUIBlockingURL":format!("{}/api", server.origin),
        "textgenWebUIStreamURL":server.origin.replace("http://", "ws://")}), json!({"mancerHeader":MANCER_KEY,"useStreaming":true}));
    database["characters"][0]["escapeOutput"] = json!(true);
    let mut harness = setup_database(database);
    let before = harness.messages();
    let execution = send(&mut harness).await;
    assert_eq!(phase(&execution), Phase::Completed);
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/api/v1/generate");
    assert_eq!(requests[0].header("x-api-key"), Some(MANCER_KEY));
    assert_eq!(stored_reply(&harness, &before), (json!("Buffered."), json!("mancer")));
}

async fn streaming_mancer_database() -> (TcpListener, Value) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let database = text_database(json!({"aiModel":"mancer","textgenWebUIBlockingURL":format!("http://{address}/blocking/api"),
        "textgenWebUIStreamURL":format!("ws://{address}/synthetic-private/api/old"),
        "instructChatTemplate":"chatml","localStopStrings":["{{user}}:\\n","END"]}),
        json!({"mancerHeader":MANCER_KEY,"useStreaming":true,"requestRetrys":1,"applyAdditionalParamsToAll":true,
            "additionalParams":[["seed","42"],["header::X-Synthetic","header-only"]]}));
    (listener, database)
}

async fn streaming_mancer() -> (TcpListener, Harness) {
    let (listener, database) = streaming_mancer_database().await;
    (listener, setup_database(database))
}

async fn open_mancer(listener: &TcpListener, harness: &mut Harness, reject_first: bool)
    -> (Ticket, JoinHandle<OwnerExecution>, WebSocketStream<TcpStream>, String) {
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let mut task = harness.execute(ready);
    let opening = async {
        if reject_first { drop(listener.accept().await.unwrap()); }
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_hdr_async(stream, |request: &Request, response| {
            assert_eq!(request.uri().path(), "/synthetic-private/api/v1/stream");
            assert!(request.uri().query().is_none());
            for name in ["authorization", "x-api-key", "x-synthetic", "x-risu-library", "x-risunest-library-format", "cookie"] {
                assert!(!request.headers().contains_key(name), "{name}");
            }
            Ok(response)
        }).await.unwrap();
        let Message::Text(frame) = socket.next().await.unwrap().unwrap() else { panic!("expected a text frame") };
        (socket, frame.to_string())
    };
    let (socket, frame) = tokio::select! {
        result = &mut task => panic!("Mancer ended before the socket opened: {result:?}"),
        result = tokio::time::timeout(Duration::from_secs(30), opening) => result.unwrap(),
    };
    (ticket, task, socket, frame)
}

#[tokio::test]
async fn mancer_stream_retries_before_open_and_saves_complete_snapshots() {
    let (listener, mut harness) = streaming_mancer().await;
    let before = harness.messages();
    let snapshot = harness.store.generation_preview_snapshot(&harness.intent, true).unwrap();
    let emotions = Mutex::new(Vec::new());
    let Outcome::Body(preview) = preview::prepare(snapshot, PreviewKind::Body, &harness.host, None, Default::default(),
        harness.access.memory_cache().unwrap(), owner::MAX_REQUEST_BYTES, &emotions,
        async |_| unreachable!("Mancer does not read schema variables")).await else {
        panic!("missing Mancer body preview");
    };
    let parts: std::collections::BTreeMap<String, &serde_json::value::RawValue> = serde_json::from_str(&preview).unwrap();
    let preview: Value = serde_json::from_str(&preview).unwrap();
    assert_eq!(preview["url"], format!("http://{}/blocking/api/v1/generate", listener.local_addr().unwrap()));
    assert_eq!(preview["headers"]["X-API-KEY"], MANCER_KEY);
    assert_eq!(preview["headers"]["X-Synthetic"], "header-only");
    let (ticket, task, mut socket, frame) = open_mancer(&listener, &mut harness, true).await;
    assert_eq!(frame, parts["body"].get());
    assert_eq!(preview["body"]["seed"], 42);
    assert_eq!(preview["body"]["stopping_strings"], json!(["Synthetic user:\n", "END"]));
    assert!(preview["body"]["prompt"].as_str().unwrap().ends_with("<|im_start|>assistant\n"));
    let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
    socket.send(Message::text(r#"{"event":"status","text":"ignored"}"#)).await.unwrap();
    socket.send(Message::text(r#"{"event":"text_stream","text":"First 🙂"}"#)).await.unwrap();
    let wait = Duration::from_secs(10);
    assert_eq!(serde_json::to_value(live.read(Some(0), wait, None).await).unwrap(),
        json!({"sequence":"1","keep":0,"append":"First 🙂","closed":false}));
    socket.send(Message::text(r#"{"event":"text_stream","text":" system: second."}"#)).await.unwrap();
    assert_eq!(serde_json::to_value(live.read(Some(1), wait, None).await).unwrap(),
        json!({"sequence":"2","keep":8,"append":" system: second.","closed":false}));
    socket.send(Message::text(r#"{"event":"stream_end"}"#)).await.unwrap();
    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Completed);
    let next = tokio::time::timeout(wait, socket.next()).await.expect("Mancer socket remained open after stream_end");
    assert!(matches!(next, None | Some(Err(_)) | Some(Ok(Message::Close(_)))), "Mancer sent an extra frame");
    assert_eq!(stored_reply(&harness, &before), (json!("First 🙂 system: second."), json!("mancer")));
    // The attempt that opened no socket sent nothing.
    let listed = harness.store.request_history().requests(&harness.store.generation_status(&ticket).unwrap().message_id);
    assert_eq!(serde_json::to_value(listed).unwrap(), json!([{ "body": frame, "truncated": false,
        "url": format!("ws://{}/synthetic-private/api/v1/stream", listener.local_addr().unwrap()),
        "response": concat!(r#"{"event":"status","text":"ignored"}"#, "\n", r#"{"event":"text_stream","text":"First 🙂"}"#, "\n",
            r#"{"event":"text_stream","text":" system: second."}"#, "\n", r#"{"event":"stream_end"}"#, "\n") }]));
    assert!(!journal(&harness.store).contains(MANCER_KEY));
}

// The configured server is not the custom model's, so neither the preview nor the socket carries the model's key.
#[tokio::test]
async fn a_custom_legacy_ooba_stream_opens_the_configured_socket_without_the_custom_key() {
    const CUSTOM_KEY: &str = "synthetic-custom-key-91d2";
    let (listener, mut database) = streaming_mancer_database().await;
    let address = listener.local_addr().unwrap();
    database["botPresets"][0]["aiModel"] = json!("xcustom:::socket");
    database["customModels"] = json!([{"id":"xcustom:::socket","name":"Socket","internalId":"socket","format":11,
        "url":format!("http://{address}/custom"),"key":CUSTOM_KEY,"flags":[],"params":"","tokenizer":0}]);
    let mut harness = setup_database(database);
    let before = harness.messages();
    let snapshot = harness.store.generation_preview_snapshot(&harness.intent, true).unwrap();
    let emotions = Mutex::new(Vec::new());
    let Outcome::Body(preview) = preview::prepare(snapshot, PreviewKind::Body, &harness.host, None, Default::default(),
        harness.access.memory_cache().unwrap(), owner::MAX_REQUEST_BYTES, &emotions,
        async |_| unreachable!("Ooba does not read schema variables")).await else {
        panic!("missing Ooba body preview");
    };
    assert!(!preview.contains(CUSTOM_KEY) && !preview.contains(MANCER_KEY), "{preview}");
    let shown: Value = serde_json::from_str(&preview).unwrap();
    assert_eq!(shown["url"], format!("ws://{address}/synthetic-private/api/v1/stream"));
    let (_, task, mut socket, frame) = open_mancer(&listener, &mut harness, false).await;
    assert!(!frame.contains(CUSTOM_KEY));
    socket.send(Message::text(r#"{"event":"text_stream","text":"Synthetic reply."}"#)).await.unwrap();
    socket.send(Message::text(r#"{"event":"stream_end"}"#)).await.unwrap();
    assert_eq!(phase(&finish(task).await), Phase::Completed);
    assert_eq!(stored_reply(&harness, &before), (json!("Synthetic reply."), json!("xcustom:::socket")));
    assert!(!journal(&harness.store).contains(CUSTOM_KEY));
}

#[tokio::test]
async fn mancer_stream_stop_keeps_the_text_that_no_display_read() {
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    // A handler can still work on the first text.
    for (handler, expected) in [(false, "Partial answer. The rest."), (true, "Partial answer. The rest. (edited)")] {
        let (listener, mut database) = streaming_mancer_database().await;
        if handler {
            database["characters"][0]["triggerscript"] = json!([{"type":"manual","comment":"","conditions":[],"effect":[{"type":"triggerlua","code":r#"
                listenEdit("editOutput", function(id, value)
                    if value == "Partial answer." then sleep(id, 1000):await() end
                    return value .. " (edited)"
                end)"#}]}]);
        }
        let mut harness = setup_database(database);
        let before = harness.messages();
        let (ticket, task, mut socket, _) = open_mancer(&listener, &mut harness, false).await;
        let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
        socket.send(Message::text(r#"{"event":"text_stream","text":"Partial answer."}"#)).await.unwrap();
        if handler {
            // A read has the handler start.
            tokio::spawn({ let live = live.clone(); async move { live.read(Some(0), Duration::from_secs(20), None).await } });
            live.wait_for_kept().await;
        } else { assert_eq!(&*live_text(&live).await, "Partial answer."); }
        socket.send(Message::text(r#"{"event":"text_stream","text":" The rest."}"#)).await.unwrap();
        live.wait_for_arrival().await;
        assert_eq!(live.newest().is_none(), handler, "the stream waits for its handler");
        live.stop(false, Duration::from_secs(20)).await;
        let end = tokio::time::timeout(owner::STREAM_STOP_LIMIT / 2, socket.next()).await.expect("the socket ends before the text is processed");
        assert!(!matches!(end, Some(Ok(_))), "{end:?}");
        service::cancel_generation(&mut harness.store, &ticket).unwrap();
        assert_eq!(phase(&finish(task).await), Phase::Cancelled);
        assert_eq!(stored_reply(&harness, &before), (json!(expected), json!("mancer")));
    }
}

#[tokio::test]
async fn mancer_stream_continue_extends_the_original_tail_on_completion_and_stop() {
    for (stop, silent) in [(false, false), (true, false), (true, true)] {
        let (listener, mut database) = streaming_mancer_database().await;
        let rows = database["characters"][0]["chats"][0]["message"].as_array_mut().unwrap();
        let mut tail = json!({"role":"user","chatId":rows[0]["chatId"],"data":"Earlier","time":42,
            "generationInfo":{"generationId":"original","model":"previous"},"futureMessage":{"keep":true}});
        if stop { tail["generationInfo"]["stageTiming"] = json!({"stage1":1,"stage2":2,"stage3":3,"stage4":4}); }
        *rows.last_mut().unwrap() = tail;
        let mut harness = setup_database(database);
        harness.intent.mode = super::super::inputs::SendMode::Continue { used_continue_tokens: 0 };
        let mut expected = harness.messages();
        let (ticket, task, mut socket, frame) = open_mancer(&listener, &mut harness, false).await;
        let body: Value = serde_json::from_str(&frame).unwrap();
        assert!(body["prompt"].as_str().unwrap().contains("Earlier"));
        let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
        if !silent {
            socket.send(Message::text(r#"{"event":"text_stream","text":" more 🙂"}"#)).await.unwrap();
            assert_eq!(&*live_text(&live).await, "Earlier more 🙂");
        }
        let (phase_expected, text) = if stop {
            service::cancel_generation(&mut harness.store, &ticket).unwrap();
            (Phase::Cancelled, if silent { "Earlier" } else { "Earlier more 🙂" })
        } else {
            socket.send(Message::text(r#"{"event":"text_stream","text":" system: complete."}"#)).await.unwrap();
            socket.send(Message::text(r#"{"event":"stream_end"}"#)).await.unwrap();
            (Phase::Completed, "Earlier more 🙂 system: complete.")
        };
        let execution = finish(task).await;
        assert_eq!(phase(&execution), phase_expected, "{execution:?}");
        let mut reopened = harness.store.open_native_job_store().unwrap();
        let status = service::resolve_owner(&mut reopened, &ticket).unwrap();
        let target = expected.last_mut().unwrap();
        assert_eq!(status.continued_message_id.as_deref(), target["chatId"].as_str());
        assert_ne!(status.message_id, target["chatId"].as_str().unwrap());
        target["data"] = json!(text);
        let stored = reopened.read_conversation("character", "conversation", None).unwrap().unwrap().value;
        // The first text of the reply brings the information of its send. Without one the message keeps its own.
        if !silent {
            let info = &stored["message"].as_array().unwrap().last().unwrap()["generationInfo"];
            assert_eq!((&info["generationId"], &info["model"]), (&json!(status.message_id), &json!("mancer")), "stop={stop}");
            target["generationInfo"] = info.clone();
            target["promptInfo"] = json!({});
        }
        assert_eq!(stored["message"], json!(expected), "stop={stop} silent={silent}");
    }
}

#[tokio::test]
async fn mancer_stream_does_not_retry_a_failed_socket() {
    for malformed in [false, true] {
        let (listener, mut harness) = streaming_mancer().await;
        let before = harness.messages();
        let (_, task, mut socket, _) = open_mancer(&listener, &mut harness, false).await;
        if malformed {
            socket.send(Message::text("synthetic-private invalid frame")).await.unwrap();
        } else {
            socket.close(None).await.unwrap();
        }
        let execution = tokio::select! {
            result = finish(task) => result,
            _ = listener.accept() => panic!("Mancer retried an opened socket"),
        };
        assert_eq!(phase(&execution), Phase::Failed);
        let diagnostic = execution.diagnostic.unwrap();
        assert_eq!(diagnostic.failure.category, if malformed { "decode" } else { "network" });
        let message = String::from_utf16_lossy(diagnostic.message.as_deref().unwrap_or_default());
        let saved = journal(&harness.store);
        for private in ["synthetic-private", MANCER_KEY, "header-only", "Second question."] {
            assert!(!message.contains(private));
            assert!(!saved.contains(private));
        }
        assert_eq!(harness.messages(), before);
    }
}

#[tokio::test]
async fn mancer_stream_end_without_text_finishes() {
    let (listener, mut harness) = streaming_mancer().await;
    let before = harness.messages();
    let (_, task, mut socket, _) = open_mancer(&listener, &mut harness, false).await;
    socket.send(Message::text(r#"{"event":"stream_end"}"#)).await.unwrap();
    assert_eq!(phase(&finish(task).await), Phase::Completed);
    assert_eq!(stored_reply(&harness, &before), (json!(""), json!("mancer")));
}

#[tokio::test]
async fn kobold_rejects_url_credentials_before_sending() {
    let server = loopback::serve(vec![ok(json!({"results":[{"text":"Unexpected reply."}]}))]).await;
    let url = server.origin.replacen("http://", "http://synthetic:password@", 1);
    let mut harness = text_harness(json!({"aiModel":"kobold","koboldURL":url}), json!({"requestRetrys":0}));
    let before = harness.messages();
    let execution = send(&mut harness).await;
    assert_eq!(phase(&execution), Phase::Failed, "{execution:?}");
    assert!(server.requests().is_empty());
    assert_eq!(shown(&execution), ("network".into(), None, None, json!("TypeError: URL includes credentials").to_string()));
    assert_eq!(harness.messages(), before);
}

// `requestKobold` fails with `noRetry` and the reply as it is.
#[tokio::test]
async fn a_failed_kobold_reply_is_not_sent_again() {
    let server = loopback::serve(vec![overloaded(), ok(json!({"results":[{"text":"Unexpected retry."}]}))]).await;
    let mut harness = text_harness(json!({"aiModel":"kobold","koboldURL":server.origin}), json!({"requestRetrys":1}));
    let before = harness.messages();
    let execution = send(&mut harness).await;
    assert_eq!(phase(&execution), Phase::Failed, "{execution:?}");
    assert_eq!(server.requests().len(), 1);
    assert_eq!(shown(&execution), ("http".into(), Some(500), None, OVERLOAD.into()));
    assert_eq!(harness.messages(), before);
}

#[tokio::test]
async fn a_failed_ooba_reply_is_sent_again_and_carries_the_http_error_prefix() {
    let server = loopback::serve(vec![overloaded(), overloaded()]).await;
    let mut harness = text_harness(json!({"aiModel":"ooba","textgenWebUIBlockingURL":format!("{}/api", server.origin)}),
        json!({"requestRetrys":1}));
    let before = harness.messages();
    let execution = send(&mut harness).await;
    assert_eq!(phase(&execution), Phase::Failed, "{execution:?}");
    assert_eq!(server.requests().len(), 2);
    assert_eq!(shown(&execution), ("http".into(), Some(500), Some("httpError"), OVERLOAD.into()));
    assert_eq!(harness.messages(), before);
}

// `applyChatTemplate` throws before any request; TS shows the error's message.
#[tokio::test]
async fn a_chat_template_error_fails_the_send_with_the_typescript_message() {
    for (model, kind, message) in [("kobold", "", "Template type is not set"),
        ("ooba", "jinja", "오류 😀"),
        ("ooba", "synthetic-unknown", "Cannot read properties of undefined (reading 'endsWith')")] {
        let server = loopback::serve(Vec::new()).await;
        let url = if model == "kobold" { "koboldURL" } else { "textgenWebUIBlockingURL" };
        let mut harness = text_harness(json!({"aiModel":model,url:format!("{}/api", server.origin),"instructChatTemplate":kind,
            "JinjaTemplate":"{{ raise_exception('오류 😀') }}"}),
            json!({"requestRetrys":1}));
        let before = harness.messages();
        let execution = send(&mut harness).await;
        assert_eq!(phase(&execution), Phase::Failed, "{model}: {execution:?}");
        assert!(server.requests().is_empty(), "{model}");
        assert_eq!(shown(&execution), ("type".into(), None, None, message.into()), "{model}");
        assert_eq!(harness.messages(), before, "{model}");
    }
}

#[tokio::test]
async fn openrouter_instruct_template_failure_sends_nothing() {
    let server = loopback::serve(Vec::new()).await;
    let mut harness = text_harness(json!({"aiModel":"openrouter","openrouterRequestModel":"openai/gpt-4o-mini",
        "useInstructPrompt":true,"instructChatTemplate":"jinja","JinjaTemplate":"{{ raise_exception('Synthetic invalid conversation') }}"}),
        json!({"openrouterKey":"synthetic-router-key","requestRetrys":2}));
    let before = harness.messages();
    let ticket = service::reserve_ollama(&mut harness.store, &harness.intent).unwrap();
    let mut ready = match harness.prepare(&ticket).await {
        Ok(ReadyPreparation::Ready(ready)) => ready,
        other => panic!("preparation did not become ready: {other:?}"),
    };
    ready.set_openrouter_test_origin(&server.origin);
    let execution = finish(harness.execute(ready)).await;
    assert!(server.requests().is_empty(), "OpenRouter template error dispatched a request");
    assert_eq!(phase(&execution), Phase::Failed, "{execution:?}");
    assert_eq!(shown(&execution), ("type".into(), None, None, "Synthetic invalid conversation".into()), "OpenRouter template error");
    assert_eq!(harness.messages(), before);
}

const HORDE_KEY: &str = "synthetic-horde-header-e8f4";

fn horde_harness() -> Harness {
    text_harness(json!({"aiModel":"horde:::koboldcpp/Synth-7B","instructChatTemplate":"chatml","maxResponse":300,
        "temperature":80,"top_k":40,"top_p":0.9}), json!({"useStreaming":true,"requestRetrys":1,"hordeConfig":{"apiKey":HORDE_KEY}}))
}

fn horde_case(id: &str) -> (Vec<Reply>, Value) {
    let (definitions, oracle) = super::buffered_oracle(
        include_bytes!("../../../tests/fixtures/rust-core/providers/horde/responses.cases.json"),
        include_bytes!("../../../tests/fixtures/rust-core/providers/horde/responses.expected.json"),
    );
    let index = definitions["cases"].as_array().unwrap().iter().position(|case| case["id"] == id).unwrap();
    assert_eq!(oracle["cases"][index]["id"], id);
    let replies = definitions["cases"][index]["replies"].as_array().unwrap().iter().map(|row| {
        let status = match row["status"].as_u64().unwrap_or(200) { 202 => "202 Accepted", 200 => "200 OK", _ => panic!("{id}") };
        Reply::Respond { status, body: row["json"].to_string().into_bytes() }
    }).collect();
    (replies, oracle["cases"][index]["result"].clone())
}

fn assert_horde_wire(requests: &[loopback::Request], oracle: &Value) {
    let expected = oracle["requests"].as_array().unwrap();
    assert_eq!(requests.len(), expected.len());
    for (request, row) in requests.iter().zip(expected) {
        assert_eq!(request.method, row["method"]);
        assert_eq!(format!("https://stablehorde.net{}", request.path), row["url"]);
        if request.method == "POST" {
            assert_eq!(request.header("apikey"), Some(HORDE_KEY));
            assert_eq!(request.header("content-type"), Some("application/json"));
            assert_eq!(request.header("origin"), None);
            assert!(request.header("user-agent").unwrap().starts_with("tauri-plugin-http/"));
            // The owner fixture has its own conversation and private key.
            let sent = body(request);
            let prompt = sent["prompt"].as_str().unwrap();
            assert!(prompt.starts_with("<|im_start|>user\nsystem: Synthetic main."), "{prompt}");
            assert!(prompt.contains("<|im_start|>user\nSecond question."), "{prompt}");
            let mut expected: Value = serde_json::from_str(row["body"].as_str().unwrap()).unwrap();
            expected["prompt"] = sent["prompt"].clone();
            assert_eq!(sent, expected);
        } else {
            assert!(request.body.is_empty());
            assert_eq!(request.header("apikey"), None);
        }
    }
}

#[tokio::test]
async fn horde_retries_a_rejected_create_then_polls_one_job_until_it_has_a_generation() {
    let (mut replies, rejected) = horde_case("create-200-rejected");
    let (polls, oracle) = horde_case("done-empty-generations-polls");
    replies.extend(polls);
    let server = loopback::serve(replies).await;
    let mut harness = horde_harness();
    let before = harness.messages();
    let mut ready = harness.ready().await;
    ready.set_horde_test_origin(&server.origin);
    let ticket = ready.ticket().clone();
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    assert_eq!(harness.store.generation_execution(&ticket).unwrap().unwrap().dispatch_attempts, 2);
    let requests = server.requests();
    assert_horde_wire(&requests[..1], &rejected);
    assert_horde_wire(&requests[1..], &oracle);
    assert_eq!(stored_reply(&harness, &before), (oracle["outcome"]["result"].clone(), oracle["model"]["id"].clone()));
    // Each job is one request, answered by its last status.
    let listed = harness.store.request_history().requests(&harness.store.generation_status(&ticket).unwrap().message_id);
    let jobs = [(0, 0, json!({"id":"x"})), (1, 3, json!({"is_possible":true,"done":true,"generations":[{"text":"Then."}]}))];
    assert_eq!(listed.len(), jobs.len());
    for (listed, (create, last, response)) in listed.iter().zip(jobs) {
        assert_eq!(listed.body.as_bytes(), requests[create].body);
        assert_eq!(listed.url, format!("{}{}", server.origin, requests[last].path));
        assert_eq!(serde_json::from_str::<Value>(&listed.response).unwrap(), response);
    }
    assert!(!journal(&harness.store).contains(HORDE_KEY));
}

#[tokio::test]
async fn horde_impossible_job_deletes_without_waiting_or_retrying() {
    let (mut replies, oracle) = horde_case("not-possible-with-message");
    replies.push(Reply::HoldHeaders);
    let server = loopback::serve(replies).await;
    let mut harness = horde_harness();
    let before = harness.messages();
    let mut ready = harness.ready().await;
    ready.set_horde_test_origin(&server.origin);
    let ticket = ready.ticket().clone();
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Failed);
    assert_eq!(shown(&execution).3, oracle["outcome"]["result"]);
    let listed = harness.store.request_history().requests(&harness.store.generation_status(&ticket).unwrap().message_id);
    assert_eq!(listed.iter().map(|request| request.response.as_str()).collect::<Vec<_>>(), [r#"{"is_possible":false}"#]);
    while server.requests().len() < 3 { server.seen().await; }
    assert_horde_wire(&server.requests(), &oracle);
    assert_eq!(harness.messages(), before);
}

#[tokio::test]
async fn horde_invalid_job_id_is_terminal_after_create() {
    let (replies, _) = horde_case("id-form-declines");
    let server = loopback::serve(replies).await;
    let mut harness = horde_harness();
    let before = harness.messages();
    let mut ready = harness.ready().await;
    ready.set_horde_test_origin(&server.origin);
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Failed);
    assert_eq!(server.requests().len(), 1);
    assert_eq!(harness.messages(), before);
}

#[tokio::test]
async fn horde_stop_during_poll_delay_sends_neither_a_poll_nor_a_delete() {
    let (replies, _) = horde_case("done-first-poll");
    let server = loopback::serve(replies).await;
    let mut harness = horde_harness();
    let before = harness.messages();
    let mut ready = harness.ready().await;
    let waiting = ready.set_horde_test_origin(&server.origin);
    let ticket = ready.ticket().clone();
    let task = harness.execute(ready);
    tokio::time::timeout(std::time::Duration::from_secs(30), waiting.notified()).await.unwrap();
    service::cancel_generation(&mut harness.store, &ticket).unwrap();
    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Cancelled);
    assert_eq!(server.requests().len(), 1);
    assert_eq!(harness.messages(), before);
}
