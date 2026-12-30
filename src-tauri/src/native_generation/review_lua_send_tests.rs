//! Throwaway review checks: a send that reads older rows on demand against the same send over the whole conversation.

use super::*;

const LIMIT: usize = 16 * 1024;

const NOTE: &str = r#"
local function note(id)
    local n = getChatLength(id)
    local function text(row) return row and tostring(row.data) .. tostring(row.role) .. tostring(row.chatId ~= nil) or 'none' end
    return table.concat({ math.floor(n), getChatData(id, 0), getChatData(id, 1), getChatData(id, -1), getChatData(id, -n), getChatRole(id, 3),
        tostring(getCharacterLastMessage(id)), tostring(getUserLastMessage(id)), #getFullChat(id), text(getRecentChats(id, 100)[1]), text(getChat(id, n)), text(getChat(id, n - 1)), text(getChat(id, 0)) }, '|')
end
"#;

fn rows(count: usize) -> Value {
    json!((0..count).map(|at| json!({ "role": if at % 2 == 0 { "user" } else { "char" }, "chatId": format!("m{at}"),
        "data": format!("row {at} {}", "synthetic words of a long conversation ".repeat(5)), "time": 1_700_000_000_000_u64 + at as u64 })).collect::<Vec<_>>())
}

async fn send(code: &str, character: &Value, streaming: bool, parts: bool, during: Option<&dyn Fn(&mut Harness)>) -> Result<(Value, Value, String), String> {
    send_with(code, character, streaming, parts, during, None).await
}

async fn send_with(code: &str, character: &Value, streaming: bool, parts: bool, during: Option<&dyn Fn(&mut Harness)>, race: Option<usize>) -> Result<(Value, Value, String), String> {
    super::super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let release = Arc::new(Notify::new());
    let answer = if streaming {
        Reply::Stream(vec![(stream_line(&json!({"message":{"content":"Synthetic"},"done":false})), None),
            (stream_line(&json!({"message":{"content":" reply."},"done":true})), Some(release.clone()))])
    } else { gated(&release, reply(r#""Synthetic reply.""#, None)) };
    let server = serve(vec![answer]).await;
    let mut card = json!({ "triggerscript": [{ "comment": "", "type": "manual", "conditions": [], "effect": [{ "type": "triggerlua", "code": code }] }] });
    for (key, value) in character.as_object().into_iter().flatten() { card[key] = value.clone(); }
    let mut harness = output_harness(&server.origin, &json!({ "messages": rows(121), "root": { "useStreaming": streaming }, "preset": { "maxContext": 700, "maxResponse": 64 }, "character": card }));
    let limit = if parts { LIMIT } else { 1 << 24 };
    if let Some(skip) = race { harness.store.review_write_at(skip); }
    let ticket = harness.store.generation_reserve_ollama_limited(&harness.intent, None, limit).map_err(|error| format!("reserve: {error:?}"))?.0;
    // It starts after the reservation, which the page asks for again after a conflict.
    let writer = STEADY.with(std::cell::Cell::get).map(|(pause, first)| steady_writer(&harness.store, pause, first));
    let ready = match harness.prepare(&ticket).await { Ok(ReadyPreparation::Ready(ready)) => ready, other => return Err(format!("prepare: {other:?}")) };
    let waiting = harness.store.review_readers();
    let task = harness.execute(ready);
    server.seen().await;
    let sending = harness.store.review_readers();
    if let Some(during) = during {
        // The first text of a stream is shown before the other writer commits.
        if streaming { tokio::time::sleep(std::time::Duration::from_millis(700)).await; }
        during(&mut harness);
    }
    release.notify_one();
    let execution = finish(task).await;
    drop(writer);
    let requests = server.requests();
    let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    let mut conversation = harness.conversation();
    for row in conversation["message"].as_array_mut().unwrap() {
        let fields = row.as_object_mut().unwrap();
        for key in ["time", "generationInfo", "chatId"] { fields.shift_remove(key); }
    }
    for key in ["lastDate", "id"] { conversation.as_object_mut().unwrap().shift_remove(key); }
    if let Some(skip) = race { println!("REVIEW point {skip} streaming {streaming} parts {parts}: {:?}, readers after {}", harness.store.review_written_at(), harness.store.review_readers()); }
    println!("REVIEW send parts {parts} streaming {streaming}: readers prepared {waiting}, at the network {sending}, after {}", harness.store.review_readers());
    Ok((body, conversation, format!("{:?} {:?}", phase(&execution), execution.diagnostic)))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn review_f_a_send_in_parts_sends_and_stores_the_same() {
    let start = format!("{NOTE} function onStart(id) setChatVar(id, 'start', note(id)) end");
    let output = format!("{NOTE} function onOutput(id) setChatVar(id, 'output', note(id)) end");
    let request = format!("{NOTE} listenEdit('editRequest', function(id, value) value[#value].content = value[#value].content .. ' ' .. note(id) return value end)");
    let edit = format!("{NOTE} listenEdit('editOutput', function(id, value) return value .. '!' .. note(id) end)");
    let all = format!("{start} {} {} {}", &output[NOTE.len()..], &request[NOTE.len()..], &edit[NOTE.len()..]);
    let failing = format!("{NOTE} function onOutput(id) setChatVar(id, 'output', note(id)) error('boom') end");
    let failing_start = format!("{NOTE} function onStart(id) setChatVar(id, 'start', note(id)) error('boom') end");
    let mut wrong = 0;
    for (name, code) in [("start", &start), ("output", &output), ("request", &request), ("edit", &edit), ("all", &all), ("failing output", &failing), ("failing start", &failing_start)] {
        for streaming in [false, true] {
            let whole = send(code, &json!({}), streaming, false, None).await;
            let part = send(code, &json!({}), streaming, true, None).await;
            match (&part, &whole) {
                (Ok(part), Ok(whole)) => {
                    println!("REVIEW send {name} {streaming}: {}", part.2);
                    if part.0 != whole.0 { wrong += 1; println!("REVIEW body differs {name}\n parts {}\n whole {}", part.0, whole.0); }
                    if part.1["scriptstate"] != whole.1["scriptstate"] { wrong += 1; println!("REVIEW state differs {name}\n parts {}\n whole {}", part.1["scriptstate"], whole.1["scriptstate"]); }
                    let tail = |value: &Value| value["message"].as_array().unwrap()[118..].to_vec();
                    if part.1["message"] != whole.1["message"] { wrong += 1; println!("REVIEW rows differ {name}\n parts {:?}\n whole {:?}", tail(&part.1), tail(&whole.1)); }
                    if part.2 != whole.2 { wrong += 1; println!("REVIEW end differs {name}: {} {}", part.2, whole.2); }
                }
                (part, whole) => { wrong += 1; println!("REVIEW send {name} {streaming} ended early: parts {:?} whole {:?}", part.as_ref().err(), whole.as_ref().err()); }
            }
        }
    }
    let writer = format!("{start} function other(id) setChat(id, 0, 'x') end");
    println!("REVIEW writer in parts: {:?}", send(&writer, &json!({}), false, true, None).await.err());
    assert_eq!(wrong, 0);
}

/// Another writer stores something else right before the older rows open.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn review_j_an_unrelated_write_beside_a_send_in_parts() {
    let code = format!("{NOTE} function onStart(id) setChatVar(id, 'start', note(id)) end function onOutput(id) setChatVar(id, 'output', note(id)) end");
    for streaming in [false, true] {
        for skip in 0..28 {
            let mut ends = Vec::new();
            for parts in [true, false] {
                let sent = send_with(&code, &json!({}), streaming, parts, None, Some(skip)).await;
                ends.push(format!("{:?}", sent.map(|sent| (sent.2, sent.1["scriptstate"].as_object().map(|state| state.keys().cloned().collect::<Vec<_>>()),
                    sent.1["message"].as_array().map(|rows| (rows.len(), rows.last().map(|row| row["data"].as_str().unwrap().chars().take(20).collect::<String>())))))));
            }
            println!("REVIEW race streaming {streaming} point {skip}: same {} parts {} whole {}", ends[0] == ends[1], ends[0], ends[1]);
        }
    }
}

/// Another connection stores something else at a steady pace, as a reply in another chat or a received sync does.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn review_l_sends_beside_a_steady_writer() {
    let code = format!("{NOTE} function onStart(id) setChatVar(id, 'start', note(id)) end function onOutput(id) setChatVar(id, 'output', note(id)) end");
    for pause in [300, 100, 25] {
        for parts in [false, true] {
            let mut ends = std::collections::BTreeMap::<String, usize>::new();
            for at in 0..24 {
                STEADY.with(|steady| steady.set(Some((pause, at * 131 % pause))));
                let sent = send_with(&code, &json!({}), at % 2 == 1, parts, None, None).await;
                STEADY.with(|steady| steady.set(None));
                let end = match sent { Ok(sent) => sent.2.chars().take(120).collect(), Err(error) => error.chars().take(90).collect() };
                *ends.entry(end).or_default() += 1;
            }
            println!("REVIEW steady writer each {pause} ms, parts {parts}: {ends:?}");
        }
    }
}

/// How long a reservation reads a long chat, as a conflict with any commit in that time refuses it.
#[test]
fn review_m_the_reservation_of_a_long_chat() {
    for (mib, code) in [(8, "function onOutput(id) getChatData(id, 0) end"), (24, "function onOutput(id) getChatData(id, 0) end"), (24, "function onOutput(id) end"),
        (64, "function onOutput(id) getChatData(id, 0) end"), (64, "function onOutput(id) end")] {
        let messages: Vec<Value> = (0..mib * 256).map(|at| json!({ "role": if at % 2 == 0 { "user" } else { "char" }, "chatId": format!("m{at}"), "data": "words of ".repeat(455) })).collect();
        let mut harness = output_harness("http://127.0.0.1:9", &json!({ "messages": messages, "character": { "triggerscript": [{ "comment": "", "type": "manual", "conditions": [], "effect": [{ "type": "triggerlua", "code": code }] }] } }));
        let clock = std::time::Instant::now();
        let reserved = harness.store.generation_reserve_ollama_limited(&harness.intent, None, 32 << 20).map(|_| ());
        println!("REVIEW reserve {mib} MiB, {code}: {:?} in {:?}", reserved.map_err(|error| format!("{error:?}")), clock.elapsed());
    }
}

thread_local! { static STEADY: std::cell::Cell<Option<(u64, u64)>> = const { std::cell::Cell::new(None) }; }

struct Writer(Arc<std::sync::atomic::AtomicBool>, Option<std::thread::JoinHandle<()>>);
impl Drop for Writer {
    fn drop(&mut self) { self.0.store(true, std::sync::atomic::Ordering::Release); let _ = self.1.take().unwrap().join(); }
}

fn steady_writer(store: &PersistentStore, pause: u64, first: u64) -> Writer {
    let mut other = store.open_native_job_store().unwrap();
    let ended = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let end = Arc::clone(&ended);
    Writer(ended, Some(std::thread::spawn(move || {
        let mut at = 0;
        std::thread::sleep(std::time::Duration::from_millis(first));
        while !end.load(std::sync::atomic::Ordering::Acquire) {
            at += 1;
            let expected_revision = other.revision().unwrap();
            let _ = other.commit(&WorkingSetCommit { expected_revision, root_mutations: Some(vec![RootMutation::Set { key: "globalChatVariables".into(),
                value: json!({ "toggle_other": at.to_string() }) }]), ..Default::default() });
            std::thread::sleep(std::time::Duration::from_millis(pause));
        }
    })))
}

/// What another writer or the send's own script stores between the parts.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn review_g_changes_during_a_send_in_parts() {
    let plain = format!("{NOTE} function onOutput(id) setChatVar(id, 'output', note(id)) end");
    for (name, code) in [
        ("a variable that names rows", format!("{NOTE} function onStart(id) setChatVar(id, 'x', getChatData(id, 0) .. '{{{{lastcharmessage}}}}') end")),
        ("an author's note that names rows", format!("{NOTE} function onStart(id) setChatVar(id, 'x', getChatData(id, 0)) setAuthorsNote(id, '{{{{lastcharmessage}}}}') end")),
        ("a variable put together at run time", format!("{NOTE} function onStart(id) setChatVar(id, 'x', getChatData(id, 0) .. '{{' .. '{{lastchar' .. 'message}}}}') end")),
        ("a note put together at run time", format!("{NOTE} function onStart(id) setChatVar(id, 'x', getChatData(id, 0)) setAuthorsNote(id, '{{' .. '{{lastchar' .. 'message}}}}') end")),
        ("a variable with other CBS", format!("{NOTE} function onStart(id) setChatVar(id, 'x', getChatData(id, 0) .. '{{{{user}}}}') end")),
    ] {
        for parts in [false, true] {
            let sent = send(&code, &json!({}), false, parts, None).await;
            println!("REVIEW change {name}, parts {parts}: {:?}", sent.map(|sent| (sent.2, sent.1["scriptstate"]["$x"].as_str().map(str::len))));
        }
    }
    let edit = |messages: Value, start: i64, delete: i64| move |harness: &mut Harness| {
        harness.commit(WorkingSetCommit { conversations: Some(vec![ConversationMutation::ReplaceRange { character_id: "character".into(), conversation_id: "conversation".into(),
            start, delete_count: delete, messages: messages.as_array().unwrap().clone(), conversation: None, configured_index: None, patch: None }]), ..Default::default() });
    };
    let row = |text: &str| json!([{ "role": "user", "data": text, "chatId": "other" }]);
    for (name, during) in [("edit first", edit(row("edited first"), 0, 1)), ("insert first", edit(row("inserted first"), 0, 0)), ("append", edit(row("appended"), 121, 0)),
        ("append with a macro", edit(row("appended {{user}}"), 121, 0)), ("edit first with a macro", edit(row("edited {{user}}"), 0, 1)), ("remove many", edit(json!([]), 0, 100)),
        ("remove all but one", edit(json!([]), 0, 120))] {
        for streaming in [false, true] {
            let whole = send(&plain, &json!({}), streaming, false, Some(&during)).await.unwrap();
            let part = send(&plain, &json!({}), streaming, true, Some(&during)).await.unwrap();
            let same = part.1 == whole.1 && part.2 == whole.2;
            let last = |sent: &(Value, Value, String)| sent.1["message"].as_array().map(|rows| (rows.len(), rows.iter().rev().take(2).map(|row| row["data"].as_str().unwrap().chars().take(24).collect::<String>()).collect::<Vec<_>>()));
            println!("REVIEW during {name} streaming {streaming}: same {same}\n  parts {} {:?} {}\n  whole {} {:?} {}", part.2, last(&part), part.1["scriptstate"], whole.2, last(&whole), whole.1["scriptstate"]);
        }
    }
}

/// A start script that waits while another writer changes the chat, and one that is stopped there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn review_o_a_start_script_that_waits_in_parts() {
    super::super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let code = format!("{NOTE} onStart = async(function(id) setChatVar(id, 'before', note(id)) setChatVar(id, 'waiting', 'yes') sleep(id, 900):await() setChatVar(id, 'after', note(id)) end)
        function onOutput(id) setChatVar(id, 'output', note(id)) end");
    let row = |text: &str| json!([{ "role": "user", "data": text, "chatId": "other" }]);
    let mut wrong = 0;
    for (name, change) in [("nothing", None), ("append", Some((row("appended"), 121, 0))), ("insert first", Some((row("inserted"), 0, 0))), ("edit first", Some((row("edited"), 0, 1))),
        ("remove many", Some((json!([]), 0, 100))), ("remove last", Some((json!([]), 120, 1))), ("stop", None)] {
        for race in [None, Some(0), Some(1), Some(2)] {
            if race.is_some() && !matches!(name, "append" | "insert first") { continue; }
            let mut ends = Vec::new();
            for parts in [true, false] {
                let release = Arc::new(Notify::new());
                let server = serve(vec![gated(&release, reply(r#""Synthetic reply.""#, None))]).await;
                let card = json!({ "triggerscript": [{ "comment": "", "type": "manual", "conditions": [], "effect": [{ "type": "triggerlua", "code": code }] }] });
                let mut harness = output_harness(&server.origin, &json!({ "messages": rows(121), "root": { "useStreaming": false }, "preset": { "maxContext": 700, "maxResponse": 64 }, "character": card }));
                let ticket = harness.store.generation_reserve_ollama_limited(&harness.intent, None, if parts { LIMIT } else { 1 << 24 }).unwrap().0;
                let task = harness.preparing(&ticket);
                let state = |harness: &Harness| harness.conversation()["scriptstate"].clone();
                while !task.is_finished() && state(&harness)["$waiting"] != "yes" { tokio::time::sleep(std::time::Duration::from_millis(5)).await; }
                let waiting = harness.store.review_readers();
                if name == "stop" { service::cancel_generation(&mut harness.store, &ticket).unwrap(); }
                if let Some((messages, start, delete)) = &change {
                    harness.commit(WorkingSetCommit { conversations: Some(vec![ConversationMutation::ReplaceRange { character_id: "character".into(), conversation_id: "conversation".into(),
                        start: *start, delete_count: *delete, messages: messages.as_array().unwrap().clone(), conversation: None, configured_index: None, patch: None }]), ..Default::default() });
                }
                if let Some(skip) = race { harness.store.review_write_at(skip); }
                let prepared = prepared(task).await;
                let text = |value: &Value| value["message"].as_array().unwrap().iter().rev().take(2).map(|row| row["data"].as_str().unwrap().chars().take(16).collect::<String>()).collect::<Vec<_>>();
                let end = match prepared {
                    Ok(ReadyPreparation::Ready(ready)) => {
                        let task = harness.execute(ready);
                        server.seen().await;
                        let sending = harness.store.review_readers();
                        release.notify_one();
                        let execution = finish(task).await;
                        println!("REVIEW start wait {name} {race:?} parts {parts}: readers in the wait {waiting}, at the network {sending}, written {:?}", harness.store.review_written_at());
                        let body: Value = serde_json::from_slice(&server.requests()[0].body).unwrap();
                        format!("{:?} {:?} {} {} {:?}", phase(&execution), execution.diagnostic, body["messages"], state(&harness), text(&harness.conversation()))
                    }
                    other => format!("{} {} {:?}", format!("{other:?}").chars().take(60).collect::<String>(), state(&harness), text(&harness.conversation())),
                };
                for _ in 0..200 { if harness.store.review_readers() == 0 { break; } tokio::time::sleep(std::time::Duration::from_millis(10)).await; }
                println!("REVIEW start wait {name} {race:?} parts {parts}: readers after {}", harness.store.review_readers());
                ends.push(end);
            }
            if ends[0] != ends[1] { wrong += 1; println!("REVIEW start wait differs {name} {race:?}\n  parts {}\n  whole {}", ends[0], ends[1]); }
            else { println!("REVIEW start wait equal {name} {race:?}: {}", ends[0].chars().take(40).collect::<String>()); }
        }
    }
    println!("REVIEW start wait differences {wrong}");
}

/// Whether the reader of a stream's display pass stays open while the reply arrives.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn review_p_readers_while_a_reply_streams() {
    let code = format!("{NOTE} listenEdit('editOutput', function(id, value) return value .. '!' .. #note(id) end)");
    for parts in [true, false] {
        let seen = std::cell::Cell::new((0, 0, 0));
        let during = |harness: &mut Harness| {
            let (readers, before) = (harness.store.review_readers(), harness.store.review_log());
            for at in 0..80 { harness.commit(WorkingSetCommit { root_mutations: Some(vec![RootMutation::Set { key: "globalChatVariables".into(), value: json!({ "toggle_other": format!("{at}{}", "y".repeat(128 * 1024)) }) }]), ..Default::default() }); }
            seen.set((readers, before, harness.store.review_log()));
        };
        let sent = send(&code, &json!({}), true, parts, Some(&during)).await;
        println!("REVIEW stream parts {parts}: readers, log before and after 80 commits {:?}, {:?}", seen.get(), sent.map(|sent| (sent.2, sent.1["message"].as_array().unwrap().last().unwrap()["data"].clone())));
    }
}

/// A start script names rows in a text it puts together, so the output stage may not use the suffix.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn review_s_a_late_row_cbs_and_the_received_reply() {
    let start = format!("{NOTE} function onStart(id) setChatVar(id, 'x', '{{' .. '{{lastchar' .. 'message}}}}' .. #tostring(getChatData(id, 0))) end");
    let both = format!("{start} function onOutput(id) setChatVar(id, 'output', getChatData(id, 0)) end listenEdit('editOutput', function(id, value) return value .. '!' end)");
    for (name, code) in [("start", &start), ("start and output", &both)] {
        for streaming in [false, true] {
            for parts in [false, true] {
                let sent = send(code, &json!({}), streaming, parts, None).await;
                println!("REVIEW late {name} streaming {streaming} parts {parts}: {:?}", sent.map(|sent| (sent.2, sent.1["scriptstate"].clone(), sent.1["message"].as_array().unwrap().len(), sent.1["message"].as_array().unwrap().last().unwrap()["data"].clone())));
            }
        }
    }
}
