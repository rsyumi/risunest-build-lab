//! The same send over a chat that is in memory as a whole and over one that holds only its last message.
use super::*;
use super::plugin_editoutput::{answer, next_call, show_dialog};
use super::reply_edits::{begin_reroll, case_harness, resends, tape};
use crate::native_generation::{cbs::PluginCapture, host_port::{HostExchange, HostPort}, inputs::{HistoryWindowRequest, SendMode},
    interaction::tests::assign, operation::FollowUp};
use crate::native_media::SendMedia;
use crate::persistent_store::generation::ROW_READS;
use futures::{FutureExt, StreamExt};
use std::{panic::AssertUnwindSafe, path::PathBuf, time::Duration};

/// Messages of the user and the character in turn. The user has the last one of an odd number.
fn chat(count: usize, change: impl FnOnce(&mut Vec<Value>)) -> Value {
    let mut rows = (0..count).map(|index| json!({"role":if index % 2 == 0 { "user" } else { "char" },"data":format!("Row {index}."),
        "chatId":format!("row-{index}"),"time":1_600_000_000_000_u64 + 61_000 * index as u64})).collect();
    change(&mut rows);
    json!(rows)
}

/// `sees` are texts that the request or the library of the complete read holds.
fn case(id: &str, messages: Value, fields: Value, sees: &[&str]) -> Value {
    let mut case = json!({"id":id,"messages":messages,"replies":[{"content":"Synthetic reply."}],"sees":sees});
    case.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
    case
}

/// Names what a run draws anew by its first appearance: the IDs it made, and the times around now.
fn settle(value: &mut Value, made: &mut Vec<String>) {
    match value {
        Value::Object(fields) => {
            fields.shift_remove("stageTiming");
            *fields = std::mem::take(fields).into_iter().map(|(mut key, mut value)| {
                name_made(&mut key, made);
                settle(&mut value, made);
                (key, value)
            }).collect();
        }
        Value::Array(values) => values.iter_mut().for_each(|value| settle(value, made)),
        Value::Number(number) => if number.as_u64().is_some_and(|time| time.abs_diff(now_millis()) < 86_400_000) { *value = json!("now"); },
        Value::String(text) => name_made(text, made),
        _ => {}
    }
}

fn name_made(text: &mut String, made: &mut Vec<String>) {
    let mut at = 0;
    while at + 36 <= text.len() {
        let Some(id) = text.get(at..at + 36).filter(|id| id.as_bytes()[8] == b'-' && uuid::Uuid::try_parse(id).is_ok()).map(str::to_owned) else { at += 1; continue };
        let place = made.iter().position(|known| *known == id).unwrap_or_else(|| { made.push(id); made.len() - 1 });
        let name = format!("made-{place}");
        text.replace_range(at..at + 36, &name);
        at += name.len();
    }
}

/// The page and the other writers of the library during a send.
struct Beside { consumer: uuid::Uuid, port: Option<Arc<HostPort>>, release: Arc<Notify>, met: bool, shown: Arc<Mutex<Vec<String>>> }

/// What `other` stores: changes of messages by their place, then the variable that a waiting script looks for.
fn meddle(store: &mut PersistentStore, other: &Value) {
    change_rows(store, other);
    assign(store, &json!({"variables":{"go":"yes"}}));
}

fn change_rows(store: &mut PersistentStore, other: &Value) {
    for edit in other["edits"].as_array().into_iter().flatten() {
        let rows = store.read_conversation("character", "conversation", None).unwrap().unwrap().value["message"].as_array().unwrap().clone();
        let at = edit[1].as_u64().unwrap() as usize;
        let set = |field: &str| { let mut row = rows[at].clone(); row[field] = edit[2].clone(); (at, 1, vec![row]) };
        let (start, delete_count, messages) = match edit[0].as_str().unwrap() {
            "edit" => set("data"),
            "disable" => set("disabled"),
            "insert" => (at, 0, vec![json!({"role":"user","data":edit[2],"chatId":format!("other-{at}")})]),
            "remove" => (at, 1, Vec::new()),
            "move" => {
                let to = edit[2].as_u64().unwrap() as usize;
                let first = at.min(to);
                let mut part = rows[first..=at.max(to)].to_vec();
                let row = part.remove(at - first);
                part.insert(to - first, row);
                (first, part.len(), part)
            }
            change => panic!("no change {change}"),
        };
        store.waiting_for_admission(|store| store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(),
            conversations: Some(vec![ConversationMutation::ReplaceRange { character_id: "character".into(), conversation_id: "conversation".into(),
                start: start as i64, delete_count: delete_count as i64, messages, conversation: None, configured_index: None, patch: None }]),
            ..Default::default() })).unwrap();
    }
}

/// `other` acts before the segment of this half of the send that `other.segment` others precede. The number of segments is counted.
fn between_segments(other: &Value, begun: &Arc<AtomicUsize>) -> Vec<Option<Fault>> {
    let segment = other["segment"].as_u64().unwrap() as usize;
    (0..64).map(|_| {
        let (other, begun) = (other.clone(), begun.clone());
        Some(Fault::Before(Box::new(move |store| if begun.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == segment { change_rows(store, &other); })))
    }).collect()
}

/// From here on the store cannot read the message at `index`.
fn refuse(store: &PersistentStore, index: &Value) {
    ROW_READS.lock().unwrap().entry(database(store)).or_default().refused = index.as_u64().map(|index| index as usize);
}

fn database(store: &PersistentStore) -> PathBuf {
    store.repository_root().join("persistent").join(crate::persistent_store::DATABASE_FILE)
}

/// Awaits one half of a send. The page answers its calls, and `other` acts once at its moment: when a script waits, when the
/// provider has the request `held`, or at the first call to the page. `None` once the process has ended there.
async fn beside<T: Send + 'static>(case: &Value, harness: &mut Harness, ticket: &Ticket, server: &loopback::Server, page: &mut Beside,
    task: tokio::task::JoinHandle<T>) -> Option<T> {
    let other = &case["other"];
    let mut delivered = None;
    let started = std::time::Instant::now();
    while !task.is_finished() {
        assert!(started.elapsed() < Duration::from_secs(30), "half of the send does not end");
        let call = match &page.port {
            Some(port) => match delivered.take() {
                Some(call) => Some(call),
                None => Some(port.exchange(page.consumer, true, None, None, Duration::from_millis(20)).await.unwrap()),
            }.filter(|call| matches!(call, HostExchange::Call { .. })),
            None => { tokio::time::sleep(Duration::from_millis(5)).await; None }
        };
        let call = match (&page.port, call) {
            (Some(port), Some(call)) => {
                let (id, call) = next_call(port, page.consumer, &mut Some(call)).await;
                page.shown.lock().unwrap().push(format!("page: {call}"));
                if call["deferred"] == true { show_dialog(port, page.consumer, id).await; }
                Some((port, id, call))
            }
            _ => None,
        };
        let due = !page.met && match other["at"].as_str() {
            Some("wait") => harness.conversation()["scriptstate"]["$waiting"] == "yes",
            Some("request") => server.requests().len() as u64 > other["held"].as_u64().unwrap_or(0),
            Some("call") => call.is_some(),
            _ => false,
        };
        if due {
            page.met = true;
            if other["ends"] == true {
                task.abort();
                let _ = task.await;
                return None;
            }
            if other["stop"] == true { service::cancel_generation(&mut harness.store, ticket).unwrap(); }
            else if other["refuses"].is_u64() { refuse(&harness.store, &other["refuses"]); }
            else { meddle(&mut harness.store, other); }
            page.release.notify_one();
        }
        if let Some((port, id, call)) = call {
            let value = match call["text"].as_str() {
                Some(text) => json!({"ok":true,"value":format!("{text} By a plugin.")}),
                None if call["kind"] == "dialog" => json!({"ok":true,"value":"Synthetic answer"}),
                None => json!({"ok":true}),
            };
            delivered = answer(port, page.consumer, id, &value.to_string()).await;
        }
    }
    Some(task.await.unwrap())
}

/// Everything that the provider, the library and the user get from a send and the sends that follow it.
async fn send(case: &Value, paged: bool) -> Value {
    let case = if case["reroll"] == true { begin_reroll(case) } else { case.clone() };
    let release = Arc::<Notify>::default();
    let mut replies = tape(&case);
    if case["other"]["at"] == "request" {
        let held = case["other"]["held"].as_u64().unwrap_or(0) as usize;
        let reply = replies.remove(held);
        replies.insert(held, gated(&release, reply));
    }
    let server = serve(replies).await;
    let case = &serde_json::from_str::<Value>(&case.to_string().replace("{origin}", &server.origin)).unwrap();
    let mut harness = case_harness(&server.origin, case);
    let host = harness.intent.host.as_mut().unwrap();
    host.cbs = Some(page_cbs());
    if case["within"] == "plugins" {
        host.plugins = Some(PluginCapture { settled: true, edit_process: 1, edit_output: 1, replacer_before_request: 1, replacer_after_request: 1, ..Default::default() });
    }
    harness.intent.history_window = case["window"].as_f64().map(|multiplier| HistoryWindowRequest { multiplier });
    // Neither way depends on how the product reads a chat of this size.
    if paged { harness.page_history(); } else { harness.hold_history(); }
    // A limit can leave no message to page, and the last message is always there. The older kinds of memory need every message.
    let whole = case["character"]["supaMemory"] == true && case["root"]["hypaV3"] != true;
    let pages = paged && !whole && !case["window"].is_f64() && harness.messages().len() > 1;
    let shown = Arc::new(Mutex::new(Vec::new()));
    let mut page = Beside { consumer: uuid::Uuid::new_v4(), port: case["within"].is_string().then(Default::default), release, met: false, shown: shown.clone() };
    let show = |kind: &'static str| { let shown = shown.clone(); move |text: String| shown.lock().unwrap().push(format!("{kind}: {text}")) };
    let (progress, request, output, trigger, inlay) = (show("progress"), show("request listener"), show("output listener"), show("output trigger"), show("inlay"));
    harness.host = harness.host.clone().with_hypa_progress(Arc::new(move |update| progress(match update {
        Some(owner::HypaProgress::Stored(_)) => "stored".into(),
        update => format!("{update:?}"),
    }))).with_listener_notices(Arc::new(move |notice| request(format!("{notice:?}"))), Arc::new(move |notice| output(format!("{notice:?}"))),
        Arc::new(move |notice| trigger(format!("{notice:?}"))));
    harness.host.inlays = Some(Arc::new(move |key, _, _, _, _| {
        inlay(key.to_string());
        Ok(if key == "photo" { SendMedia::Stored { kind: "image".into(), mime: "image/png".into(), bytes: b"synthetic".to_vec(), width: Some(1), height: Some(1) } }
            else { SendMedia::Missing })
    }));
    refuse(&harness.store, &case["refuses"]);
    if case["scratch"] == "refused" {
        let scratch = harness.store.repository_root().join("external-storage").join("scratch");
        std::fs::create_dir_all(&scratch).unwrap();
        std::fs::remove_dir(&scratch).unwrap();
        std::fs::write(&scratch, "").unwrap();
    }
    let readers = harness.store.active_revision_readers();
    let (mut ended, mut parent, mut lost) = (Vec::new(), None::<Ticket>, case["lost"].as_u64());
    let begun = Arc::<AtomicUsize>::default();
    while ended.len() < 8 {
        harness.intent.target.expected_revision = harness.store.revision().unwrap();
        let ticket = match service::reserve_ollama_with_route(&mut harness.store, &harness.intent, parent.as_ref()) {
            Ok((ticket, ..)) => ticket,
            Err(error) => { ended.push(format!("refused: {error:?}")); break; }
        };
        harness.store.generation_bind_reroll(&ticket, "live").unwrap();
        if case["other"]["at"] == "preparation" { harness.faults(between_segments(&case["other"], &begun)); }
        let task = tokio::spawn(service::prepare_ready_ollama_async(ticket.clone(), harness.host.clone(), harness.access.clone(), Arc::default(), None,
            page.port.clone()));
        let mut ready = match beside(case, &mut harness, &ticket, &server, &mut page, task).await.expect("a preparation goes on") {
            Ok(ReadyPreparation::Ready(ready)) => ready,
            Ok(ReadyPreparation::Failed { error, status }) => { ended.push(format!("{:?}: {error:?}", status.phase)); break; }
            Ok(ReadyPreparation::Existing(status)) => { ended.push(format!("{:?} before the request", status.phase)); break; }
            Err(error) => { ended.push(format!("not prepared: {error:?}")); break; }
        };
        if case["other"]["at"] == "preparation" { harness.faults(Vec::new()); }
        if harness.store.read_root(None).unwrap().value["genTime"] == 2 {
            ready.set_openai_direct_test_url(format!("{}/v1/chat/completions", server.origin));
        }
        if let Some(port) = page.port.clone() { ready.attach_host_port(|| Some(port)); }
        if let Some(commit) = lost { harness.faults(vec![Some(Fault::EndAtCommit(commit as usize))]); }
        if case["other"]["at"] == "reply" { harness.faults(between_segments(&case["other"], &begun)); }
        let mut limits = OwnerLimits::production();
        // The save of a slow stream would add a commit to one of the two sends.
        limits.stream_checkpoint_interval = Duration::from_secs(120);
        let task = harness.execute_with(ready, limits);
        let execution = beside(case, &mut harness, &ticket, &server, &mut page, task).await;
        assert!(!matches!(harness.access.faults.lock().unwrap().front(), Some(Some(Fault::EndAtCommit(_)))), "the send ends before the commit");
        harness.faults(Vec::new());
        if execution.is_none() || lost.take().is_some() {
            restart_owner(&harness.store, &ticket);
            let recovered = harness.store.generation_recover(&ticket).unwrap();
            assert_eq!(harness.store.generation_recover(&ticket).unwrap(), recovered);
            ended.push(format!("restarted: {:?} {}", recovered.phase, recovered.pending_commit));
            parent = None;
            continue;
        }
        let evidence = harness.evidence(&ticket);
        let output = match evidence.output {
            OutputState::Committed(receipt) => format!("stored {} {} at {}", receipt.source_sequence, receipt.output_hash, receipt.receipt_revision),
            output => format!("{output:?}"),
        };
        ended.push(format!("{:?}, {output}, {:?} {:?} {:?}", evidence.status.phase, evidence.status.follow_up, evidence.failure, execution.unwrap().diagnostic));
        if let Some(FollowUp::Continue { used_continue_tokens, .. }) = evidence.status.follow_up {
            harness.intent.mode = SendMode::Continue { used_continue_tokens };
            parent = Some(ticket);
        } else if resends(&harness, &ticket) { parent = None; } else { break; }
    }
    assert_eq!(harness.store.active_revision_readers(), readers, "a reader stays open after the send");
    let read = ROW_READS.lock().unwrap().remove(&database(&harness.store)).unwrap().read;
    assert!(if paged { !pages || !read.is_empty() } else { read.is_empty() }, "the way the chat is read");
    if case["other"]["segment"].as_u64().is_some_and(|segment| begun.load(std::sync::atomic::Ordering::SeqCst) as u64 > segment) {
        for edit in case["other"]["edits"].as_array().unwrap() {
            assert!(harness.messages().iter().any(|row| row["data"] == edit[2]), "the edit of another writer is lost");
        }
    }
    let store = PersistentStore::open(harness.directory.path()).unwrap();
    let seen = json!({
        "ended":ended,
        "chat":store.read_conversation("character", "conversation", None).unwrap().unwrap().value,
        "character":store.read_character("character", None).unwrap().unwrap().value,
        "root":store.read_root(None).unwrap().value,
        "requests":server.requests().iter().map(|request| json!([request.path, String::from_utf8(request.body.clone()).unwrap()])).collect::<Vec<_>>(),
        "shown":*shown.lock().unwrap(),
    });
    let mut seen: Value = serde_json::from_str(&seen.to_string().replace(&server.origin, "{origin}")).unwrap();
    settle(&mut seen, &mut Vec::new());
    if seen["requests"].as_array().unwrap().iter().any(|request| request[1].as_str().unwrap().contains("made-")) {
        // The token numbers depend on the letters of the drawn IDs that the request lists.
        for row in seen["chat"]["message"].as_array_mut().unwrap() {
            let Some(info) = row.get_mut("generationInfo").and_then(Value::as_object_mut) else { continue };
            for field in ["inputTokens", "tokenBreakdown"] { info.shift_remove(field); }
        }
    }
    seen
}

fn differences(path: &str, complete: &Value, paged: &Value, found: &mut Vec<String>) {
    match (complete, paged) {
        (Value::Object(one), Value::Object(other)) => for key in one.keys().chain(other.keys().filter(|key| !one.contains_key(*key))) {
            match (one.get(key), other.get(key)) {
                (Some(one), Some(other)) => differences(&format!("{path}/{key}"), one, other, found),
                (one, other) => found.push(format!("{path}/{key}: {one:?} / {other:?}")),
            }
        },
        (Value::Array(one), Value::Array(other)) => {
            if one.len() != other.len() { found.push(format!("{path}: {} / {} entries, {complete} / {paged}", one.len(), other.len())); return; }
            for (index, (one, other)) in one.iter().zip(other).enumerate() { differences(&format!("{path}/{index}"), one, other, found); }
        }
        (Value::String(one), Value::String(other)) if one != other => {
            let at = one.chars().zip(other.chars()).take_while(|(one, other)| one == other).count();
            let part = |text: &str| text.chars().skip(at.saturating_sub(40)).take(240).collect::<String>();
            found.push(format!("{path} at {at}: {:?} / {:?}", part(one), part(other)));
        }
        _ => if complete != paged { found.push(format!("{path}: {complete} / {paged}")); },
    }
}

/// Runs each case both ways and names every difference of the table at once, the complete read first.
async fn compare(cases: Vec<Value>) {
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let failed: Vec<_> = futures::stream::iter(&cases).map(|case| async move {
        let id = case["id"].as_str().unwrap();
        let ran = AssertUnwindSafe(async {
            let complete = send(case, false).await;
            println!("{id}: {}", complete["ended"]);
            let ends = case["ends"].as_str().unwrap_or("Completed");
            assert!(complete["ended"].as_array().unwrap().last().is_some_and(|end| end.as_str().unwrap().starts_with(ends)), "the complete read ends {}", complete["ended"]);
            let text = complete.to_string();
            for sees in case["sees"].as_array().unwrap() { assert!(text.contains(sees.as_str().unwrap()), "the complete read lacks {sees}: {complete}"); }
            let mut found = Vec::new();
            differences("", &complete, &send(case, true).await, &mut found);
            found
        }).catch_unwind().await;
        let found = ran.unwrap_or_else(|panic| vec![panic.downcast_ref::<String>().cloned()
            .or_else(|| panic.downcast_ref::<&str>().map(|text| (*text).to_owned())).unwrap_or_default()]);
        (!found.is_empty()).then(|| format!("{id}:\n    {}", found.join("\n    ")))
    }).buffered(8).filter_map(|failed| async { failed }).collect().await;
    assert!(failed.is_empty(), "{} of {} cases differ\n{}", failed.len(), cases.len(), failed.join("\n"));
}

fn streamed(parts: &[&str]) -> Value { json!([{"stream":parts}]) }

#[tokio::test]
async fn each_way_to_send_is_the_same_from_pages() {
    let short = json!({"maxContext":400});
    let unfinished = json!([{"content":"Unfinished reply"},{"content":" and its end."}]);
    let unfinished_stream = json!([{"stream":["Unfinished"," reply"]},{"stream":[" and"," its end."]}]);
    let automatic = json!({"autoContinueChat":true});
    compare(vec![
        case("plain", chat(41, |_| {}), json!({}), &["Row 0.", "Row 40.", "Synthetic reply."]),
        case("one message", chat(1, |_| {}), json!({}), &["Row 0."]),
        case("no message", json!([]), json!({}), &["Synthetic greeting."]),
        case("streamed", chat(41, |_| {}), json!({"replies":streamed(&["Synthetic ", "reply."])}), &["Row 0.", "Synthetic reply."]),
        case("short context", chat(41, |_| {}), json!({"preset":short}), &["Row 40."]),
        case("no answer", chat(41, |_| {}), json!({"replies":[{"multiline":[]}],"ends":"Failed"}), &["Row 40."]),
        case("choices", chat(41, |_| {}), json!({"replies":[{"multiline":["First answer.","Second answer."]}]}), &["First answer.", "Second answer."]),
        case("continue", chat(40, |_| {}), json!({"continue":true}), &["Row 39.Synthetic reply."]),
        case("continue, streamed", chat(40, |_| {}), json!({"continue":true,"replies":streamed(&[" More", " text."])}), &["Row 39. More text."]),
        case("continue, short context", chat(40, |_| {}), json!({"continue":true,"preset":short}), &["Row 39.Synthetic reply."]),
        case("reroll", chat(42, |_| {}), json!({"reroll":true}), &["Row 41.", "Synthetic reply."]),
        case("reroll, streamed", chat(42, |_| {}), json!({"reroll":true,"replies":streamed(&["Synthetic ", "reply."])}), &["Row 41.", "Synthetic reply."]),
        case("reroll with choices", chat(42, |_| {}), json!({"reroll":true,"replies":[{"multiline":["First answer.","Second answer."]}]}), &["Second answer."]),
        case("automatic continue", chat(41, |_| {}), json!({"root":automatic,"replies":unfinished}), &["Unfinished reply and its end."]),
        case("automatic continue, streamed", chat(41, |_| {}), json!({"root":automatic,"replies":unfinished_stream}), &["Unfinished reply and its end."]),
        case("reroll with automatic continue", chat(42, |_| {}), json!({"reroll":true,"root":automatic,"replies":unfinished}), &["Unfinished reply and its end."]),
        case("continue with automatic continue", chat(40, |rows| rows[39]["data"] = json!("Begun")), json!({"continue":true,"root":automatic,
            "replies":[{"content":" and not ended"},{"content":" and ended."}]}), &["Begun and not ended and ended."]),
    ]).await;
}

/// Texts of the preset, the card, the chat and its messages that read or write by CBS.
#[tokio::test]
async fn macros_over_old_messages_are_the_same_from_pages() {
    let main = |text: &str| json!({"preset":{"mainPrompt":text}});
    let rule = |from: &str, to: &str| json!([{"comment":"","type":"editprocess","in":from,"out":to}]);
    let says = |index: usize, text: &'static str| move |rows: &mut Vec<Value>| rows[index]["data"] = json!(text);
    let both = |old: (usize, &'static str), new: (usize, &'static str)| move |rows: &mut Vec<Value>| for (index, text) in [old, new] { rows[index]["data"] = json!(text); };
    let short = json!({"maxContext":400});
    let calm = "{{setvar::mood::calm}}Row old.";
    let asks = "The mood is {{getvar::mood}}.";
    compare(vec![
        case("first message", chat(41, |_| {}), main("Main {{previous_chat_log::0}}"), &["Main Row 0."]),
        case("first message in the card and the chat", chat(41, |_| {}), json!({"character":{"desc":"Card {{previous_chat_log::1}}","firstMessage":"Greets {{previous_chat_log::2}}"},
            "conversation":{"note":"Notes {{previous_chat_log::3}}"}}), &["Card Row 1.", "Greets Row 2.", "Notes Row 3."]),
        case("outside the chat", chat(41, |_| {}), main("Main {{previous_chat_log::41}}|{{previous_chat_log::-1}}|{{previous_chat_log::x}}"), &["Out of range"]),
        case("positions", chat(41, |_| {}), main("Main {{lastmessageid}}|{{lastmessage}}|{{chat_index}}|{{isfirstmsg}}|{{firstmsgindex}}|{{role}}"), &["Main 40|Row 40."]),
        case("positions of messages", chat(41, |rows| for index in [0, 1, 2, 20, 39, 40] { rows[index]["data"] = json!("At {{chat_index}} {{role}} {{isfirstmsg}} {{lastmessageid}}"); }),
            json!({}), &["At -1 null 0 40"]),
        case("lists", chat(13, |_| {}), json!({"preset":{"mainPrompt":"Main {{history}}","globalNote":"Roles {{history::role}}"},"character":{"desc":"Card {{userhistory}}"},
            "conversation":{"note":"Notes {{charhistory}}"}}), &["Row 0."]),
        case("lists of more messages than calls", chat(41, |_| {}), main("Main {{userhistory}}"), &["Main"]),
        case("last message of a role far back", chat(41, |rows| for row in &mut rows[2..] { row["role"] = json!("user"); }),
            main("Main {{previouscharchat}}|{{lastcharmessage}}|{{previoususerchat}}|{{lastusermessage}}"), &["Main Row 1."]),
        case("no message of a role", chat(41, |rows| for row in rows { row["role"] = json!("user"); }),
            main("Main {{previouscharchat}}|{{lastcharmessage}}"), &["Main Synthetic greeting."]),
        case("last messages of a role inside messages", chat(41, both((5, "Before me {{previouscharchat}}|{{previoususerchat}}"), (40, "Before me {{previouscharchat}}|{{previoususerchat}}"))),
            json!({}), &["Before me"]),
        case("times", chat(41, both((3, "Then {{message_time}} {{message_date}}"), (40, "Now {{message_idle_duration}}"))), main("Main {{message_unixtime_array}}"), &["1600000000000"]),
        case("variable of an old message", chat(41, both((1, calm), (38, asks))), json!({}), &["The mood is calm."]),
        case("variable of a disabled message", chat(41, |rows| { both((1, calm), (38, asks))(rows); rows[1]["disabled"] = json!(true); }), json!({}), &["The mood is"]),
        case("variable of a message before a reset", chat(41, |rows| { both((1, calm), (38, asks))(rows); rows[10]["disabled"] = json!("allBefore"); }), json!({}), &["The mood is"]),
        case("variable of the greeting", chat(41, says(0, asks)), json!({"character":{"firstMessage":"{{setvar::mood::calm}}Greets."}}), &["The mood is null."]),
        case("every message counts", chat(41, |rows| {
            for row in &mut *rows { row["data"] = json!("{{addvar::count::1}}Row."); }
            rows[0]["data"] = json!("{{setvar::count::0}}Row.");
            rows[40]["data"] = json!("Count {{getvar::count}}.");
        }), json!({"preset":short}), &["Count 39."]),
        case("variable of an old message, continued", chat(40, both((1, calm), (38, asks))), json!({"continue":true,"preset":short}), &["The mood is calm."]),
        case("variable of an old message, rerolled", chat(42, both((1, calm), (38, asks))), json!({"reroll":true,"preset":short}), &["The mood is calm."]),
        case("variable of an old message, streamed", chat(41, both((1, calm), (38, asks))), json!({"preset":short,"replies":streamed(&["Synthetic ", "reply."])}), &["The mood is calm."]),
        case("old message that reads an older one", chat(41, both((5, "Reads {{previous_chat_log::0}}"), (39, "Reads {{previous_chat_log::5}}"))), json!({"preset":short}), &["Reads "]),
        case("identity", chat(41, |rows| for index in [0, 7, 39] { rows[index]["data"] = json!("<char> and {{user}}, <bot> and <user>."); }), json!({}), &["Synthetic character and Synthetic user"]),
        case("draws by place", chat(41, |rows| for index in [0, 7, 39] { rows[index]["data"] = json!("{{pick::a::b::c::d}} {{rollp::3d6}}"); }), json!({}), &[]),
        case("condition over the first message", chat(41, says(40, "{{#if {{equal::{{previous_chat_log::0}}::Row 0.}}}}It began.{{/if}}")), json!({}), &["It began."]),
        case("rule with places", chat(41, |_| {}), json!({"character":{"customscript":rule("Row (\\d+)", "Row $1 at {{chat_index}} by {{role}}")}}), &["Row 0 at 0 by user"]),
        case("rule that writes", chat(41, says(40, "Count {{getvar::seen}}.")), json!({"preset":short,"character":{"customscript":rule("Row", "{{addvar::seen::1}}Row")}}), &["{{addvar::seen::1}}Row 39."]),
        case("rule that reads an old message", chat(41, |_| {}), json!({"character":{"customscript":rule("Row 40", "After {{previous_chat_log::0}}")}}), &["After Row 0."]),
    ]).await;
}

/// Messages that are left out, that lack an ID or share one, or that hold more than text.
#[tokio::test]
async fn unusual_old_messages_are_the_same_from_pages() {
    let set = |field: &'static str, places: &'static [usize], value: Value| move |rows: &mut Vec<Value>| for index in places { rows[*index][field] = value.clone(); };
    let lacks = |places: &'static [usize]| move |rows: &mut Vec<Value>| for index in places { rows[*index].as_object_mut().unwrap().shift_remove("chatId"); };
    let marker = json!("{{lastmessageid}}|{{previous_chat_log::0}}");
    let main = json!({"preset":{"mainPrompt":"Main {{lastmessageid}}|{{previous_chat_log::0}}"}});
    let keeps = |depth: i64| json!({"preset":{"promptSettings":{"maxThoughtTagDepth":depth}}});
    let thinks = |rows: &mut Vec<Value>| for index in [1, 3, 37, 39] { rows[index]["data"] = json!(format!("<Thoughts>Hidden {index}.</Thoughts>Said {index}.")); };
    compare(vec![
        case("disabled", chat(41, set("disabled", &[0, 5, 38], json!(true))), main.clone(), &["Main 40|Row 0.", "Row 39."]),
        case("disabled before the last", chat(41, set("disabled", &[37, 38, 39], json!(true))), main.clone(), &["Row 36."]),
        case("last disabled", chat(41, set("disabled", &[40], json!(true))), main.clone(), &["Row 39."]),
        case("all disabled", chat(41, |rows| for row in rows { row["disabled"] = json!(true); }), main.clone(), &["Main 40|Row 0."]),
        case("other values of disabled", chat(41, |rows| for (index, value) in [json!(false), json!(null), json!(""), json!("yes"), json!(1)].into_iter().enumerate() {
            rows[index]["disabled"] = value; }), json!({}), &["Row 40."]),
        case("reset", chat(41, set("disabled", &[10], json!("allBefore"))), main.clone(), &["Main 40|Row 0.", "Row 11."]),
        case("two resets", chat(41, set("disabled", &[10, 30], json!("allBefore"))), main.clone(), &["Row 31."]),
        case("reset at the start", chat(41, set("disabled", &[0], json!("allBefore"))), main.clone(), &["Row 1."]),
        case("reset before the last", chat(41, set("disabled", &[39], json!("allBefore"))), main.clone(), &["Row 40."]),
        case("reset at the last", chat(41, set("disabled", &[40], json!("allBefore"))), main.clone(), &["Main 40|Row 0."]),
        case("without IDs", chat(41, lacks(&[0, 5, 39])), main.clone(), &["made-2"]),
        case("last without an ID", chat(41, lacks(&[40])), main.clone(), &["made-0"]),
        case("none has an ID", chat(13, lacks(&[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12])), main.clone(), &["made-12"]),
        case("empty and null IDs", chat(41, |rows| { set("chatId", &[0, 7], json!(null))(rows); set("chatId", &[5, 40], json!(""))(rows); }), main.clone(), &["Row 40."]),
        case("without IDs, disabled and before a reset", chat(41, |rows| { lacks(&[0, 5, 39])(rows); set("disabled", &[5], json!(true))(rows); set("disabled", &[20], json!("allBefore"))(rows); }),
            main.clone(), &["Row 40."]),
        case("without IDs, continued", chat(40, lacks(&[0, 5, 39])), json!({"continue":true}), &["Row 39.Synthetic reply."]),
        case("without IDs, rerolled", chat(42, lacks(&[0, 5, 39])), json!({"reroll":true}), &["Synthetic reply."]),
        case("a list of messages without IDs", chat(13, lacks(&[0, 5])), json!({"preset":{"mainPrompt":"Main {{history}}"}}), &["Row 0."]),
        case("doubled IDs", chat(41, set("chatId", &[3, 4, 30], json!("twice"))), main.clone(), &["Row 30."]),
        case("the last shares its ID", chat(41, set("chatId", &[3, 40], json!("twice"))), main.clone(), &["Row 40."]),
        case("the last shares its ID, continued", chat(40, set("chatId", &[3, 39], json!("twice"))), json!({"continue":true}), &["Row 39.Synthetic reply."]),
        case("IDs that are no text", chat(41, |rows| for (index, id) in [json!(7), json!(true), json!({"a":1}), json!([1])].into_iter().enumerate() { rows[index]["chatId"] = id; }),
            main.clone(), &["Row 40."]),
        case("the last ID is no text", chat(41, set("chatId", &[40], json!(7))), main.clone(), &["Row 40."]),
        case("texts that are no text", chat(41, |rows| for (index, text) in [json!(7), json!(null), json!({"a":1}), json!([1])].into_iter().enumerate() { rows[index]["data"] = text; }),
            json!({"preset":{"mainPrompt":"Main {{previous_chat_log::0}}"}}), &["Row 40."]),
        case("roles that are none", chat(41, |rows| { set("role", &[2], json!("system"))(rows); set("role", &[4], json!(null))(rows); }), json!({}), &["Row 40."]),
        case("inlays", chat(41, set("data", &[1, 2, 39], json!("Look {{inlay::photo}} and {{inlayed::other}}."))), json!({}), &["Look"]),
        case("thoughts", chat(41, thinks), json!({}), &["Said 1.", "Hidden 1."]),
        case("thoughts near the end", chat(41, thinks), keeps(5), &["Said 1."]),
        case("no thoughts", chat(41, thinks), keeps(0), &["Said 1."]),
        case("names and comments", chat(41, |rows| { set("name", &[2, 38], json!("Guest"))(rows); set("isComment", &[5, 39], json!(true))(rows); set("saying", &[7], json!("somebody"))(rows); }),
            json!({"preset":{"promptSettings":{"sendName":true}}}), &["Row 40."]),
        case("a macro in each unusual message", chat(41, |rows| {
            set("data", &[0, 5, 9, 10, 40], marker.clone())(rows);
            lacks(&[0])(rows);
            set("disabled", &[5], json!(true))(rows);
            set("disabled", &[9], json!("allBefore"))(rows);
        }), json!({}), &["40|"]),
    ]).await;
}

/// An effect of the current trigger editor, whose named texts are values.
fn v2(kind: &str, fields: Value) -> Value {
    let mut effect = json!({"type":kind,"indent":0});
    for (name, value) in fields.as_object().unwrap() {
        effect[name] = value.clone();
        if value.is_string() && !["var", "outputVar", "operator", "role", "condition"].contains(&name.as_str()) { effect[format!("{name}Type")] = json!("value"); }
    }
    effect
}

fn keeps(value: &str) -> Value { v2("v2SetVar", json!({"var":"read","operator":"=","value":value})) }

/// A script waits until another writer has stored `go`.
const WAIT: &str = r#"local function wait(id)
    setChatVar(id, 'waiting', 'yes')
    for i = 1, 400 do
        sleep(id, 25):await()
        if getChatVar(id, 'go') == 'yes' then return end
    end
    error('nobody came')
end
local function reads(id, ...)
    local all = {}
    for i, index in ipairs({...}) do all[i] = getChatData(id, index) end
    all[#all + 1] = string.format('%d', getChatLength(id))
    return table.concat(all, '|')
end
"#;

/// What scripts do with old messages, as `(name, code, texts that show it)`.
const SCRIPTS: &[(&str, &str, &[&str])] = &[
    ("reads places", "setChatVar(id, 'read', reads(id, 0, 20, -41, 99, -99) .. getChatRole(id, 1) .. getChat(id, 3).chatId .. tostring(getChat(id, 99)) .. tostring(getChat(id, -99)))",
        &["Row 0.|Row 20.|", "charrow-3"]),
    ("reads lists", "local all, last = getFullChat(id), getRecentChats(id, 35) setChatVar(id, 'read', all[1].data .. all[40].data .. string.format('%d', #all) .. last[1].data .. string.format('%d', #last) .. all[2].role)",
        &["Row 0.Row 39.", "35char"]),
    ("reads by macro", "setChatVar(id, 'read', cbs('{{previous_chat_log::0}}{{lastmessageid}}{{previouscharchat}}'))", &["Row 0."]),
    ("reads named messages", "setChatVar(id, 'read', getCharacterFirstMessage(id) .. getCharacterLastMessage(id) .. getUserLastMessage(id))", &["Synthetic greeting."]),
    ("reads each", "local n, length = 0, getChatLength(id) for i = 0, length - 1 do n = n + #getChatData(id, i) end setChatVar(id, 'read', string.format('%d', n))", &["$read"]),
    ("reads named messages of one role", "for i = 1, 40 do setChatRole(id, i, 'user') end setChatVar(id, 'read', getCharacterLastMessage(id) .. getUserLastMessage(id))", &["$read"]),
    ("changes", "setChat(id, 0, 'First changed.') setChatRole(id, 1, 'user') setChat(id, -40, 'Changed from the end.') setChat(id, 99, 'Nowhere.') setChatVar(id, 'read', reads(id, 0, 1, 2))",
        &["First changed.", "Changed from the end."]),
    ("inserts", "insertChat(id, 0, 'user', 'In front.') insertChat(id, 21, 'char', 'Between.') addChat(id, 'user', 'At the end.') setChatVar(id, 'read', reads(id, 0, 1, 21, 22))",
        &["In front.|Row 0.|Between.|"]),
    ("inserts from the end", "insertChat(id, -3, 'user', 'Near the end.') insertChat(id, 99, 'user', 'Far away.') setChatVar(id, 'read', reads(id, 0, 38))", &["Near the end."]),
    ("removes", "removeChat(id, 3) removeChat(id, 0) removeChat(id, -5) removeChat(id, 99) setChatVar(id, 'read', reads(id, 0, 1, 2, 30))", &["Row 1.|Row 2.|Row 4.|"]),
    ("cuts the front", "cutChat(id, 2, 99) setChatVar(id, 'read', reads(id, 0, 1))", &["Row 2.|Row 3.|"]),
    ("cuts the end", "cutChat(id, 0, 6) setChatVar(id, 'read', reads(id, 0, 5, 6))", &["Row 0.|Row 5.||"]),
    ("cuts the middle out", "cutChat(id, 10, 30) setChatVar(id, 'read', reads(id, 0, 19))", &["Row 10.|Row 29.|20"]),
    ("cuts everything", "cutChat(id, 0, 0) setChatVar(id, 'read', reads(id, 0))", &["|0"]),
    ("moves one", "local row = getChat(id, 5) removeChat(id, 5) insertChat(id, 30, row.role, row.data) setChatVar(id, 'read', reads(id, 5, 29, 30, 31))", &["Row 6.|Row 30.|Row 5.|Row 31."]),
    ("turns the chat around", "local all, back = getFullChat(id), {} for i = #all, 1, -1 do back[#back + 1] = all[i] end setFullChat(id, back) setChatVar(id, 'read', reads(id, 39, 40))", &["Row 0."]),
    ("sets the chat with one change", "local all = getFullChat(id) all[4].data = 'Set anew.' setFullChat(id, all) setChatVar(id, 'read', reads(id, 2, 3, 4))", &["Row 2.|Set anew.|Row 4."]),
    ("sets a part of the chat", "local all = getFullChat(id) setFullChat(id, { all[2], all[3], all[30] }) setChatVar(id, 'read', reads(id, 0, 1, 2))", &["Row 1.|Row 2.|Row 29.|3"]),
    ("sets a message twice", "local all = getFullChat(id) all[#all + 1] = all[1] setFullChat(id, all) setChatVar(id, 'read', reads(id, 0, -1))", &["Row 0.|Row 0."]),
    ("sets unknown messages", "local all = getFullChat(id) table.insert(all, 3, { role = 'user', data = 'New here.' }) table.insert(all, 5, { role = 'char', data = 'Named anew.', chatId = 'unknown' }) setFullChat(id, all) setChatVar(id, 'read', reads(id, 2, 4, 5))",
        &["New here.|Named anew.|"]),
    ("sets no message", "setFullChat(id, {}) setChatVar(id, 'read', reads(id, 0))", &["$read"]),
    ("reads what it wrote", "insertChat(id, 0, 'user', 'In front.') setChat(id, 5, 'Changed.') removeChat(id, 10) setChatVar(id, 'read', reads(id, 4, 5, 9, 10, 39) .. getFullChat(id)[11].data)", &["Row 3.|Changed.|Row 8.|Row 10.|"]),
    ("fails after a change", "setChat(id, 0, 'Changed before.') insertChat(id, 7, 'user', 'Inserted before.') setChatVar(id, 'read', getChatData(id, 0)) error('synthetic')", &["$read"]),
];

/// What effects of a trigger do with old messages.
fn effects() -> Vec<(&'static str, Value, &'static [&'static str])> {
    vec![
        ("reads", json!([v2("v2GetMessageAtIndex", json!({"index":"0","outputVar":"first"})), v2("v2GetMessageAtIndex", json!({"index":"99","outputVar":"none"})),
            v2("v2GetMessageCount", json!({"outputVar":"count"})), v2("v2GetFirstMessage", json!({"outputVar":"greeting"})),
            v2("v2GetLastUserMessage", json!({"outputVar":"user"})), v2("v2GetLastCharMessage", json!({"outputVar":"char"})), v2("v2GetLastMessage", json!({"outputVar":"last"})),
            keeps("{{getvar::first}}|{{getvar::none}}|{{getvar::greeting}}|{{previous_chat_log::1}}")]), &["Row 0.|null|Synthetic greeting.|Row 1."][..]),
        ("searches", json!([v2("v2QuickSearchChat", json!({"value":"Row 1.","condition":"loose","depth":"41","outputVar":"deep"})),
            v2("v2QuickSearchChat", json!({"value":"Row 1.","condition":"loose","depth":"5","outputVar":"shallow"})),
            v2("v2QuickSearchChat", json!({"value":"^Row \\d+\\.","condition":"regex","depth":"40","outputVar":"regex"})),
            v2("v2QuickSearchChat", json!({"value":"2.","condition":"strict","depth":"41","outputVar":"word"})),
            keeps("{{getvar::deep}}{{getvar::shallow}}{{getvar::regex}}{{getvar::word}}")]), &["1011"]),
        ("changes", json!([v2("v2ModifyChat", json!({"index":"0","value":"First changed."})), v2("v2ModifyChat", json!({"index":"7","value":"Changed {{previous_chat_log::0}}"})),
            v2("v2GetMessageAtIndex", json!({"index":"7","outputVar":"read"}))]), &["Changed First changed."]),
        ("cuts the front", json!([v2("v2CutChat", json!({"start":"5","end":"99"})), v2("v2GetMessageAtIndex", json!({"index":"0","outputVar":"read"}))]), &["Row 5."]),
        ("cuts the end", json!([v2("v2CutChat", json!({"start":"0","end":"6"})), v2("v2GetMessageAtIndex", json!({"index":"5","outputVar":"read"}))]), &["Row 5."]),
        ("cuts and changes", json!([v2("v2CutChat", json!({"start":"3","end":"99"})), v2("v2ModifyChat", json!({"index":"1","value":"Changed after the cut."})),
            v2("v2GetMessageAtIndex", json!({"index":"2","outputVar":"read"}))]), &["Changed after the cut.", "Row 5."]),
        ("adds", json!([v2("v2Impersonate", json!({"role":"user","value":"Added by a trigger."})), v2("v2Impersonate", json!({"role":"char","value":"Added after {{lastmessage}}"})),
            v2("v2GetMessageCount", json!({"outputVar":"read"}))]), &["Added after Added by a trigger."]),
        ("commands", json!([v2("v2Command", json!({"value":"/cut 0"})), v2("v2Command", json!({"value":"/send Sent by a command."})), v2("v2GetMessageAtIndex", json!({"index":"0","outputVar":"read"}))]),
            &["Sent by a command."]),
        ("old effects", json!([{"type":"modifychat","index":"0","value":"First changed."}, {"type":"cutchat","start":"0","end":"30"},
            {"type":"impersonate","role":"user","value":"Added by a trigger."}, {"type":"setvar","operator":"=","var":"read","value":"{{previous_chat_log::0}}{{lastmessageid}}"}]), &["First changed.30"]),
        ("a script and effects", json!([{"type":"triggerlua","indent":0,"code":"function onStart(id) setChat(id, 0, 'By the script.') insertChat(id, 3, 'user', 'Put in.') end function onOutput(id) onStart(id) end"},
            v2("v2GetMessageAtIndex", json!({"index":"3","outputVar":"read"})), v2("v2ModifyChat", json!({"index":"4","value":"By the trigger."}))]), &["Put in.", "By the trigger."]),
    ]
}

/// The scripts and effects before a request and after a reply, over `rows` old messages.
fn edits(stage: &str, change: fn(&mut Vec<Value>)) -> Vec<Value> {
    let (function, field) = if stage == "start" { ("onStart", "start") } else { ("onOutput", "effects") };
    // A start script runs after the main prompt and before the messages are read.
    let rows = || chat(41, |rows| { rows[36]["data"] = json!("Read {{getvar::read}}"); change(rows); });
    let mut cases: Vec<_> = SCRIPTS.iter().map(|(name, code, sees)| {
        case(&format!("a script {name}"), rows(), json!({"lua":format!("{WAIT}function {function}(id)\n{code}\nend")}), sees)
    }).collect();
    cases.extend(effects().into_iter().map(|(name, effects, sees)| {
        let mut fields = json!({});
        fields[field] = effects;
        case(&format!("a trigger {name}"), rows(), fields, sees)
    }));
    // These take the reply out of the chat.
    let cuts = ["a script cuts the end", "a script cuts the middle out", "a script cuts everything", "a script sets a part of the chat", "a script sets no message",
        "a trigger cuts the end", "a trigger commands", "a trigger old effects"];
    for case in cases.iter_mut().filter(|case| stage == "output" && cuts.contains(&case["id"].as_str().unwrap())) { case["ends"] = json!("Stale"); }
    cases
}

#[tokio::test]
async fn edits_of_old_messages_before_a_request_are_the_same_from_pages() { compare(edits("start", |_| {})).await; }

/// Nothing but the comparison says what the edits do to these.
#[tokio::test]
async fn edits_of_unusual_old_messages_before_a_request_are_the_same_from_pages() { compare(unusual(edits("start", change_ids))).await; }

#[tokio::test]
async fn edits_of_old_messages_after_a_reply_are_the_same_from_pages() { compare(edits("output", |_| {})).await; }

#[tokio::test]
async fn edits_of_unusual_old_messages_after_a_reply_are_the_same_from_pages() { compare(unusual(edits("output", change_ids))).await; }

fn change_ids(rows: &mut Vec<Value>) {
    for index in [0, 5, 39] { rows[index].as_object_mut().unwrap().shift_remove("chatId"); }
    for index in [3, 4, 30] { rows[index]["chatId"] = json!("twice"); }
    rows[2]["chatId"] = json!(7);
    rows[6]["disabled"] = json!(true);
    rows[8]["disabled"] = json!("allBefore");
}

fn unusual(mut cases: Vec<Value>) -> Vec<Value> {
    for case in &mut cases { case["sees"] = json!([]); case["ends"] = json!(""); }
    cases
}

fn triggers(kind: &str, effect: Value) -> Value { json!([{"comment":"","type":kind,"conditions":[],"effect":effect}]) }

/// Conditions, the edits of a request, listeners, plugins and the kinds of sends that follow a reply.
#[tokio::test]
async fn listeners_and_conditions_over_old_messages_are_the_same_from_pages() {
    let exists = |value: &str, kind: &str, depth: i64| json!({"type":"exists","value":value,"type2":kind,"depth":depth});
    let conditional = |condition: Value| json!({"preset":{"mainPrompt":"Main {{getvar::read}}"},
        "character":{"triggerscript":[{"comment":"","type":"start","conditions":[condition],"effect":[{"type":"setvar","operator":"=","var":"read","value":"It is."}]}]}});
    let requests = |value: &str| json!({"character":{"triggerscript":triggers("request", json!([v2("v2SetRequestState", json!({"index":"0","value":value}))]))}});
    let listener = |stage: &str, body: &str| format!("{WAIT}listenEdit('{stage}', function(id, value)\n{body}\nreturn value\nend)");
    compare(vec![
        case("a condition over the whole chat", chat(41, |_| {}), conditional(exists("Row 0.", "loose", 41)), &["It is."]),
        case("a condition over a part", chat(41, |_| {}), conditional(exists("Row 0.", "loose", 40)), &["Main"]),
        case("a condition by a rule", chat(41, |_| {}), conditional(exists("^Row 1\\.", "regex", 40)), &["It is."]),
        case("a condition over a word", chat(41, |_| {}), conditional(exists("3.", "strict", 41)), &["It is."]),
        case("a condition over the length", chat(41, |_| {}), conditional(json!({"type":"chatindex","value":"41","operator":"="})), &["It is."]),
        case("a condition with a macro", chat(41, |_| {}), conditional(json!({"type":"value","var":"{{previous_chat_log::0}}","value":"Row 0.","operator":"="})), &["It is."]),
        case("a request trigger", chat(41, |_| {}), requests("Request {{previous_chat_log::0}} {{lastmessageid}}"), &["Request Row 0. 40"]),
        case("a request listener that reads", chat(41, |_| {}), json!({"lua":listener("editRequest", "value[1].content = value[1].content .. reads(id, 0, 20)")}), &["Row 0.|Row 20.|41"]),
        case("a request listener that writes", chat(41, |_| {}), json!({"lua":listener("editRequest", "setChat(id, 2, 'By the listener.') insertChat(id, 0, 'user', 'In front.') value[1].content = value[1].content .. reads(id, 0, 3)")}),
            &["In front.|By the listener.|42"]),
        case("a request listener that moves", chat(41, |_| {}), json!({"lua":listener("editRequest", "local row = getChat(id, 1) removeChat(id, 1) insertChat(id, 9, row.role, row.data) cutChat(id, 3, 99)")}), &["Row 40."]),
        case("plugins", chat(41, |_| {}), json!({"within":"plugins"}), &["Row 0. By a plugin.", "replacerBeforeRequest"]),
        case("plugins and choices", chat(41, |_| {}), json!({"within":"plugins","replies":[{"multiline":["First answer.","Second answer."]}]}), &["Second answer."]),
        case("a dialog before the request", chat(41, |_| {}), json!({"within":"dialog","preset":{"mainPrompt":"Main {{getvar::read}}"},
            "lua":format!("{WAIT}onStart = async(function(id) setChatVar(id, 'read', reads(id, 0) .. alertInput(id, getChatData(id, 1)):await() .. reads(id, 2)) end)")}), &["Row 0.|41Synthetic answerRow 2.|41"]),
        case("a dialog of a trigger", chat(41, |_| {}), json!({"within":"dialog","preset":{"mainPrompt":"Main {{getvar::read}}"},
            "start":[v2("v2GetAlertInput", json!({"display":"Asks {{previous_chat_log::0}}","outputVar":"read"})), v2("v2ModifyChat", json!({"index":"0","value":"{{getvar::read}}"}))]}), &["Asks Row 0.", "Synthetic answer"]),
    ]).await;
}

/// The same after the reply.
#[tokio::test]
async fn listeners_after_a_reply_are_the_same_from_pages() {
    let listener = |body: &str| format!("{WAIT}listenEdit('editOutput', function(id, value)\n{body}\nreturn value .. ' Heard.'\nend)");
    let rule = |to: &str| json!([{"comment":"","type":"editoutput","in":"reply","out":to}]);
    let short = json!({"maxContext":400});
    compare(vec![
        case("a macro in the reply", chat(41, |_| {}), json!({"replies":[{"content":"Says {{previous_chat_log::0}} {{chat_index}} {{role}} {{setvar::mood::calm}}."}],"character":{"customscript":rule("$&")}}), &["Says"]),
        case("a rule that reads an old message", chat(41, |_| {}), json!({"character":{"customscript":rule("reply to {{previous_chat_log::0}}")}}), &["reply to Row 0."]),
        case("a rule that reads an old message, streamed", chat(41, |_| {}), json!({"replies":streamed(&["Synthetic ","reply."]),"character":{"customscript":rule("reply to {{previous_chat_log::0}}")}}), &["reply to Row 0."]),
        // More than a copy of the messages holds in memory.
        case("a rule that reads an old message, streamed without a place for a copy", chat(41, |rows| rows[1]["promptInfo"] = json!({"promptName":"a".repeat(5 << 20)})),
            json!({"scratch":"refused","replies":streamed(&["Synthetic ","reply."]),"character":{"customscript":rule("reply to {{previous_chat_log::0}}")}}), &["reply to Row 0."]),
        case("a listener that reads", chat(41, |_| {}), json!({"lua":listener("value = value .. reads(id, 0, 20)")}), &["Row 0.|Row 20."]),
        case("a listener that writes", chat(41, |_| {}), json!({"lua":listener("setChat(id, 2, 'By the listener.') insertChat(id, 0, 'user', 'In front.') value = value .. reads(id, 0, 3)")}), &["In front.|By the listener."]),
        case("a listener that cuts", chat(41, |_| {}), json!({"lua":listener("cutChat(id, 5, 99) value = value .. reads(id, 0)")}), &["Row 5."]),
        case("a listener that sets the chat", chat(41, |_| {}), json!({"lua":listener("local all = getFullChat(id) table.remove(all, 1) setFullChat(id, all) value = value .. reads(id, 0)")}), &["Row 1."]),
        case("a listener of choices", chat(41, |_| {}), json!({"replies":[{"multiline":["First answer.","Second answer."]}],"lua":listener("insertChat(id, 0, 'user', value) value = value .. reads(id, 0, 1, 2)")}), &["Second answer."]),
        case("a listener, streamed", chat(41, |_| {}), json!({"replies":streamed(&["Synthetic ","reply."]),"lua":listener("setChat(id, 2, value) value = value .. reads(id, 2, 3)")}), &["Row 3."]),
        case("a listener, continued", chat(40, |_| {}), json!({"continue":true,"lua":listener("setChat(id, 2, 'Heard.') value = value .. reads(id, 1, 2)")}), &["Row 1.|Heard."]),
        case("a listener, rerolled", chat(42, |_| {}), json!({"reroll":true,"lua":listener("setChat(id, 2, 'Heard.') value = value .. reads(id, 1, 2)")}), &["Row 1.|Heard."]),
        case("a script, rerolled", chat(42, |_| {}), json!({"reroll":true,"lua":format!("{WAIT}function onOutput(id) insertChat(id, 3, 'user', 'Put in.') setChatVar(id, 'read', reads(id, 0, 3, 4)) end")}), &["Row 0.|Put in.|Row 3."]),
        case("a cut and an automatic continue", chat(41, |_| {}), json!({"preset":short,"root":{"autoContinueChat":true},"replies":[{"content":"Unfinished reply"},{"content":" and its end."}],
            "lua":format!("{WAIT}function onOutput(id) if getChatVar(id, 'read') == 'null' then cutChat(id, 10, 99) end setChatVar(id, 'read', reads(id, 0)) end")}), &["Row 10.", " and its end."]),
        case("a command that sends again", chat(41, |_| {}), json!({"replies":[{"content":"Synthetic reply."},{"content":"Another reply."}],
            "lua":format!("{WAIT}function onOutput(id) if getChatVar(id, 'read') == 'null' then setChatVar(id, 'read', reads(id, 0)) setChat(id, 0, 'Changed.') addChat(id, 'user', 'Asked again.') end end")}), &["Asked again."]),
        case("the status after the reply", chat(41, |_| {}), json!({"root":{"igpPrompt":"<|im_start|>user\nSummarize {{previous_chat_log::0}} {{lastmessage}}<|im_end|>"},"preset":{"subModel":"ollama-hosted"},
            "replies":[{"content":"Synthetic reply."},{"content":" <status>"}]}), &["Summarize Row 0."]),
        case("a dialog after the reply", chat(41, |_| {}), json!({"within":"dialog","lua":format!("{WAIT}onOutput = async(function(id) setChatVar(id, 'read', reads(id, 0) .. alertInput(id, getChatData(id, 1)):await() .. reads(id, 2)) end)")}), &["Synthetic answerRow 2."]),
        case("a dialog of a choice", chat(41, |_| {}), json!({"within":"dialog","replies":[{"multiline":["First answer.","Second answer."]}],
            "lua":listener("value = value .. alertInput(id, getChatData(id, 1)):await() setChat(id, 1, value)")}), &["Synthetic answer"]),
    ]).await;
}

/// Another writer changes the chat while a script, a trigger, a dialog or a model call of the send waits.
fn waits(stage: &str) -> Vec<Value> {
    let function = if stage == "start" { "onStart" } else { "onOutput" };
    let field = if stage == "start" { "start" } else { "effects" };
    let changes = [
        ("an edit", json!([["edit",5,"Edited by another."]])),
        ("an added first message", json!([["insert",0,"Added in front."]])),
        ("an added last message", json!([["insert",41,"Added at the end."]])),
        ("a removed message", json!([["remove",5]])),
        ("a removed first message", json!([["remove",0]])),
        ("a moved message", json!([["move",5,30]])),
        ("a message moved to the front", json!([["move",30,0]])),
        ("a disabled message", json!([["disable",5,true]])),
        ("a reset", json!([["disable",20,"allBefore"]])),
        ("many changes", json!([["remove",2],["insert",7,"Added between."],["move",12,3],["edit",30,"Edited by another."]])),
    ];
    let rows = || chat(41, |rows| rows[36]["data"] = json!("Read {{getvar::read}}"));
    let script = |code: &str| json!({"lua":format!("{WAIT}{function} = async(function(id)\n{code}\nend)")});
    let reads = "local before = reads(id, 0, 5, 30) wait(id) setChatVar(id, 'read', before .. '/' .. reads(id, 0, 4, 5, 6, 30))";
    let writes = "setChat(id, 9, 'Mine before.') insertChat(id, 1, 'char', 'Put in before.') wait(id) setChat(id, 10, 'Mine after.') removeChat(id, 15) setChatVar(id, 'read', reads(id, 0, 1, 5, 6, 10, 15))";
    let same = "setChat(id, 5, 'Mine.') wait(id) setChatVar(id, 'read', reads(id, 5, 6))";
    let whole = "local all = getFullChat(id) wait(id) all[4].data = 'Mine.' setFullChat(id, all) setChatVar(id, 'read', reads(id, 0, 3, 5))";
    let effects = json!([v2("v2ModifyChat", json!({"index":"9","value":"Mine before."})), v2("v2SetVar", json!({"var":"waiting","operator":"=","value":"yes"})),
        v2("v2LoopNTimes", json!({"value":"400"})), {"type":"v2Wait","value":"0.025","valueType":"value","indent":1},
        {"type":"v2IfAdvanced","condition":"=","source":"go","sourceType":"var","target":"yes","targetType":"value","indent":1},
        {"type":"v2BreakLoop","indent":2}, {"type":"v2EndIndent","indent":2}, {"type":"v2EndIndent","indent":1,"endOfLoop":true},
        v2("v2GetMessageAtIndex", json!({"index":"5","outputVar":"read"})), v2("v2ModifyChat", json!({"index":"7","value":"Mine after."}))]);
    let mut cases = Vec::new();
    for (change, edits) in &changes {
        let other = |at: &str| json!({"at":at,"edits":edits});
        for (name, code) in [("reads", reads), ("writes", writes), ("writes the same", same), ("sets the chat", whole)] {
            let mut fields = script(code);
            fields["other"] = other("wait");
            cases.push(case(&format!("a script {name} around {change}"), rows(), fields, &["$read"]));
        }
        let mut fields = json!({"other":other("wait")});
        fields[field] = effects.clone();
        cases.push(case(&format!("a trigger around {change}"), rows(), fields, &["Mine before."]));
        let mut fields = script("local before = reads(id, 5) setChatVar(id, 'read', before .. alertInput(id, 'name?'):await() .. reads(id, 5, 6))");
        fields["other"] = other("call");
        fields["within"] = json!("dialog");
        cases.push(case(&format!("a dialog around {change}"), rows(), fields, &["Synthetic answer"]));
        let mut fields = script("local before = reads(id, 5) setChatVar(id, 'read', before .. LLM(id, {{ role = 'user', content = getChatData(id, 1) }}).result .. reads(id, 5, 6))");
        fields["other"] = other("request");
        fields["other"]["held"] = json!(u8::from(stage != "start"));
        fields["character"] = json!({"lowLevelAccess":true});
        fields["replies"] = json!([{"content":"One answer."},{"content":"Another answer."}]);
        cases.push(case(&format!("a model call around {change}"), rows(), fields, &["One answer.", "Another answer."]));
    }
    // What the send makes of a change is the business of other tests.
    for case in &mut cases { case["ends"] = json!(""); }
    cases
}

#[tokio::test]
async fn changes_of_others_while_a_script_before_the_request_waits_are_the_same_from_pages() { compare(waits("start")).await; }

#[tokio::test]
async fn changes_of_others_while_a_script_after_the_reply_waits_are_the_same_from_pages() { compare(waits("output")).await; }

/// A script hands back the whole list of old messages, which hold fields that it does not see.
#[tokio::test]
async fn a_whole_list_that_a_script_sets_is_the_same_from_pages() {
    let edits = json!([["edit",5,"Edited by another."]]);
    let mut cases = Vec::new();
    for (name, change) in [("unchanged", ""), ("with one changed", "all[4].data = 'Mine.'"), ("with one removed", "table.remove(all, 11)"),
        ("with one inserted", "table.insert(all, 3, { role = 'user', data = 'Mine.' })")] {
        let script = |function: &str, code: &str| json!({"lua":format!("{WAIT}{function} = async(function(id)\n{code}\nend)")});
        let code = format!("local all = getFullChat(id) {change} setFullChat(id, all) setChatVar(id, 'read', reads(id, 2, 5, -1))");
        for (stage, half, fields) in [("a start script", "preparation", script("onStart", &code)), ("an output script", "reply", script("onOutput", &code)),
            ("an output listener", "reply", json!({"lua":format!("{WAIT}listenEdit('editOutput', function(id, value)\n{code}\nreturn value end)")}))] {
            cases.push(case(&format!("a list {name} by {stage}"), chat(41, |_| {}), fields.clone(), &["$read"]));
            for segment in 0..6 {
                let mut fields = fields.clone();
                fields["other"] = json!({"at":half,"segment":segment,"edits":edits});
                cases.push(case(&format!("a list {name} by {stage}, an edit before segment {segment}"), chat(41, |_| {}), fields, &["$read"]));
            }
        }
        for (stage, function) in [("before the request", "onStart"), ("after the reply", "onOutput")] {
            // The list from before the wait holds the old text and writes it over the edit.
            for (beside, edits) in [("", json!([])), (", an edit meanwhile", edits.clone())] {
                let mut fields = script(function, &format!("local all = getFullChat(id) wait(id) {change} setFullChat(id, all) setChatVar(id, 'read', reads(id, 2, 5, -1))"));
                fields["other"] = json!({"at":"wait","edits":edits});
                cases.push(case(&format!("a list {name} around a wait {stage}{beside}"), chat(41, |_| {}), fields, &["$read"]));
            }
        }
    }
    for (field, half) in [("start", "preparation"), ("effects", "reply")] {
        for segment in 0..6 {
            let mut fields = json!({"other":{"at":half,"segment":segment,"edits":edits}});
            fields[field] = json!([v2("v2ModifyChat", json!({"index":"9","value":"Mine."})), v2("v2CutChat", json!({"start":"2","end":"50"}))]);
            cases.push(case(&format!("{field} of a trigger, an edit before segment {segment}"), chat(41, |_| {}), fields, &["Mine."]));
        }
    }
    compare(cases).await;
}

/// Another writer changes the chat while the provider answers.
#[tokio::test]
async fn changes_of_others_while_the_provider_answers_are_the_same_from_pages() {
    let mut cases = Vec::new();
    for (change, edits) in [("nothing", json!([])), ("an edit", json!([["edit",5,"Edited by another."]])), ("an added first message", json!([["insert",0,"Added in front."]])),
        ("an added last message", json!([["insert",41,"Added at the end."]])), ("a removed message", json!([["remove",5]])),
        ("a moved message", json!([["move",5,30]])), ("the last message edited", json!([["edit",40,"Edited by another."]])),
        ("the last message removed", json!([["remove",40]]))] {
        for (name, fields) in [("a reply", json!({})), ("a streamed reply", json!({"replies":streamed(&["Synthetic ","reply."])})),
            ("a script", json!({"lua":format!("{WAIT}function onOutput(id) setChat(id, 4, 'Mine.') setChatVar(id, 'read', reads(id, 0, 5)) end")})),
            ("choices", json!({"replies":[{"multiline":["First answer.","Second answer."]}]}))] {
            let mut fields = fields;
            fields["other"] = json!({"at":"request","edits":edits});
            fields["ends"] = json!("");
            cases.push(case(&format!("{name} beside {change}"), chat(41, |_| {}), fields, &["$go"]));
        }
    }
    compare(cases).await;
}

fn entry(key: &str, content: &str) -> Value {
    json!({"key":key,"secondkey":"","insertorder":100,"comment":key,"content":content,"mode":"normal","alwaysActive":key.is_empty(),"selective":false})
}

/// Lorebook entries that look for their keys far back.
#[tokio::test]
async fn lore_over_old_messages_is_the_same_from_pages() {
    let keys = |rows: &mut Vec<Value>| for (index, text) in [(3, "An amber key."), (60, "A cobalt door."), (150, "A jade lamp."), (168, "A quartz bell.")] { rows[index]["data"] = json!(text); };
    let book = |entries: Vec<Value>, depth: i64, recursive: bool| json!({"character":{"globalLore":entries,
        "loreSettings":{"tokenBudget":2000,"scanDepth":depth,"recursiveScanning":recursive}}});
    let all = || vec![entry("amber", "Amber lore."), entry("cobalt", "Cobalt lore."), entry("jade", "Jade lore."), entry("quartz", "Quartz lore.")];
    let mut started = book(vec![entry("key given", "Found lore.")], 1000, false);
    started["lua"] = json!("function onStart(id) setChat(id, 1, 'A key given by a script.') end");
    let mut active = book(all(), 2, false);
    active["lua"] = json!("function onStart(id) upsertLocalLoreBook(id, 'Added', 'Added lore.', { alwaysActive = true }) upsertLocalLoreBook(id, 'Asked', 'Asked lore.', { key = 'amber' }) end");
    let mut always = book(all(), 2, false);
    always["start"] = json!([{"type":"v2SetLorebookAlwaysActive","index":"0","indexType":"value","value":true,"indent":0}]);
    let mut asked = book(all(), 1000, false);
    asked["lua"] = json!("listenEdit('editRequest', function(id, value) value[1].content = value[1].content .. json.encode(loadLoreBooks(id)) return value end)");
    asked["character"]["lowLevelAccess"] = json!(true);
    let mut rule = entry("/a\\w+ key/i", "Rule lore.");
    rule["useRegex"] = json!(true);
    let mut two = entry("amber", "Both lore.");
    two["selective"] = json!(true);
    two["secondkey"] = json!("cobalt");
    let mut lacking = two.clone();
    lacking["content"] = json!("Lacking lore.");
    lacking["secondkey"] = json!("obsidian");
    let mut trimmed = book(all(), 1000, false);
    trimmed["preset"] = json!({"maxContext":500});
    let mut cases = vec![
        case("a depth of an entry up to the message", chat(170, keys), book(vec![entry("amber", "@@scan_depth 167\nAmber lore."), entry("cobalt", "@@scan_depth 110\nCobalt lore.")], 2, false), &["Amber lore."]),
        case("a depth of an entry before the message", chat(170, keys), book(vec![entry("amber", "@@scan_depth 166\nAmber lore."), entry("cobalt", "@@scan_depth 109\nCobalt lore.")], 2, false), &["Synthetic main."]),
        case("the whole chat", chat(170, keys), book(all(), 1000, false), &["Amber lore.", "Quartz lore."]),
        case("a part of the chat", chat(170, keys), book(all(), 129, false), &["Cobalt lore."]),
        case("few messages", chat(170, keys), book(all(), 5, false), &["Quartz lore."]),
        case("no message", chat(170, keys), book(all(), 0, false), &["Row 169."]),
        case("entries that name others", chat(170, keys), book(vec![entry("amber", "Amber lore with an onyx ring."), entry("onyx", "Onyx lore with a pearl."), entry("pearl", "Pearl lore.")], 1000, true), &["Pearl lore."]),
        case("entries that name others, not followed", chat(170, keys), book(vec![entry("amber", "@@unrecursive\nAmber lore with an onyx ring."), entry("onyx", "Onyx lore."), entry("cobalt", "@@recursive\nCobalt lore with a pearl."), entry("pearl", "Pearl lore.")], 1000, false), &["Amber lore"]),
        case("rules and second keys", chat(170, keys), book(vec![rule, two, lacking], 1000, false), &["Rule lore.", "Both lore."]),
        case("excluded keys and whole words", chat(170, keys), book(vec![entry("amber", "@@exclude_keys cobalt\nExcluded lore."), entry("amb", "@@match_full_word\nPart lore."), entry("nothing", "@@additional_keys amber\nAdditional lore.")], 1000, false), &["Additional lore."]),
        case("entries by the length of the chat", chat(170, keys), book(vec![entry("", "@@activate_only_after 169\nAfter lore."), entry("", "@@activate_only_after 171\nLate lore."), entry("", "@@activate_only_every 5\nEvery lore.")], 5, false), &["After lore."]),
        case("entries that stay and entries that come once", chat(170, keys), book(vec![entry("amber", "@@keep_activate_after_match\nKept lore."), entry("cobalt", "@@dont_activate_after_match\nOnce lore.")], 1000, false), &["Kept lore.", "Once lore."]),
        case("entries at a depth", chat(170, keys), book(vec![entry("amber", "@@depth 3\nDeep lore."), entry("cobalt", "@@reverse_depth 2\nFront lore."), entry("jade", "@@role user\n@@depth 0\nSaid lore.")], 1000, false), &["Deep lore."]),
        case("entries with macros", chat(170, keys), book(vec![entry("amber", "Amber lore after {{previous_chat_log::3}} {{lastmessageid}}")], 1000, false), &["Amber lore after An amber key."]),
        case("a message that a script gives a key", chat(170, keys), started, &["A key given by a script."]),
        case("entries that a script adds", chat(170, keys), active, &["Row 169."]),
        case("an entry that a trigger activates", chat(170, keys), always, &["Row 169."]),
        case("entries that a script asks for", chat(170, keys), asked, &["Amber lore."]),
        case("keys in disabled messages", chat(170, |rows| { keys(rows); rows[3]["disabled"] = json!(true); rows[59]["disabled"] = json!("allBefore"); }), book(all(), 1000, false), &["Row 169."]),
        case("keys in macros of messages", chat(170, |rows| { rows[3]["data"] = json!("{{setvar::stone::amber}}Row."); rows[100]["data"] = json!("The {{getvar::stone}} key."); }), book(all(), 1000, false), &["Row 169."]),
        case("a short context", chat(170, keys), trimmed, &["Row 169."]),
        case("continued", chat(170, keys), { let mut fields = book(all(), 1000, false); fields["continue"] = json!(true); fields }, &["Amber lore."]),
        case("rerolled", chat(170, keys), { let mut fields = book(all(), 1000, false); fields["reroll"] = json!(true); fields }, &["Amber lore."]),
    ];
    let mut local = book(Vec::new(), 1000, false);
    local["conversation"] = json!({"localLore":all()});
    cases.push(case("the lorebook of the chat", chat(170, keys), local, &["Amber lore.", "Quartz lore."]));
    compare(cases).await;
}

fn summary(text: &str, rows: std::ops::Range<usize>) -> Value {
    json!({"text":text,"chatMemos":rows.map(|index| format!("row-{index}")).collect::<Vec<_>>(),"isImportant":false})
}

/// Long-term memory with stored summaries of the old messages and without.
#[tokio::test]
async fn memory_over_old_messages_is_the_same_from_pages() {
    let answers = json!((0..24).map(|index| json!({"content":format!("Synthetic text {index}.")})).collect::<Vec<_>>());
    let memory = |settings: Value, summaries: Value, context: u64| {
        let mut chosen = json!({"summarizationModel":"subModel","summarizationPrompt":"Summarize.","memoryTokensRatio":0.2,"recentMemoryRatio":1,"similarMemoryRatio":0,
            "queryChatCount":3,"maxChatsPerSummary":6,"preserveOrphanedMemory":false});
        chosen.as_object_mut().unwrap().extend(settings.as_object().unwrap().clone());
        json!({"root":{"hypaV3":true,"supaModelType":"subModel","hypaV3Settings":chosen},"preset":{"subModel":"ollama-hosted","maxContext":context},
            "character":{"supaMemory":true},"conversation":{"hypaV3Data":{"summaries":summaries}},"replies":answers})
    };
    let covered = json!([summary("First summary.", 0..12), summary("Second summary.", 12..30)]);
    let elsewhere = json!([{"text":"Lost summary.","chatMemos":["gone-1","gone-2"],"isImportant":false}]);
    let without_last = json!([summary("First summary.", 0..12), {"text":"Second summary.","chatMemos":["row-12","row-13","gone"],"isImportant":false}]);
    let mut cases = Vec::new();
    for experimental in [false, true] {
        let kind = if experimental { "experimental" } else { "standard" };
        for (name, summaries, sees) in [("covering the old messages", covered.clone(), &["First summary."][..]), ("covering nothing", elsewhere.clone(), &[]),
            ("without the last message", without_last.clone(), &[]), ("naming no message", json!([{"text":"Bare summary.","chatMemos":[],"isImportant":false}]), &[]),
            ("important", json!([{"text":"Kept summary.","chatMemos":["row-0","row-1"],"isImportant":true}, summary("Second summary.", 2..20)]), &["Kept summary."]), ("absent", json!([]), &[])] {
            for context in [400, 4000] {
                for orphans in [false, true] {
                    let settings = json!({"useExperimentalImpl":experimental,"preserveOrphanedMemory":orphans});
                    let mut row = case(&format!("{kind}, summaries {name}, context {context}, orphans kept {orphans}"), chat(41, |_| {}), memory(settings, summaries.clone(), context), sees);
                    row["ends"] = json!("");
                    cases.push(row);
                }
            }
        }
        let settings = json!({"useExperimentalImpl":experimental});
        let odd = |rows: &mut Vec<Value>| { rows[33]["disabled"] = json!(true); rows[34].as_object_mut().unwrap().shift_remove("chatId"); rows[35]["data"] = json!("{{setvar::mood::calm}}Row."); rows[38]["data"] = json!("The mood is {{getvar::mood}}."); };
        cases.push(case(&format!("{kind}, unusual messages"), chat(41, odd), memory(settings.clone(), covered.clone(), 400), &["The mood is calm."]));
        let variables = |rows: &mut Vec<Value>| { rows[2]["data"] = json!("{{setvar::mood::calm}}Row."); rows[38]["data"] = json!("The mood is {{getvar::mood}}."); };
        cases.push(case(&format!("{kind}, a variable of a covered message"), chat(41, variables), memory(settings.clone(), covered.clone(), 400), &["The mood is"]));
        for (name, index) in [("an earlier", 3), ("a later", 35)] {
            let shares = |rows: &mut Vec<Value>| rows[index]["chatId"] = json!("row-29");
            cases.push(case(&format!("{kind}, {name} message shares the ID of the last covered one"), chat(41, shares), memory(settings.clone(), covered.clone(), 400), &["Second summary."]));
        }
        let mut continued = memory(settings.clone(), covered.clone(), 400);
        continued["continue"] = json!(true);
        cases.push(case(&format!("{kind}, continued"), chat(40, |_| {}), continued, &["First summary."]));
        let mut rerolled = memory(settings.clone(), covered.clone(), 400);
        rerolled["reroll"] = json!(true);
        cases.push(case(&format!("{kind}, rerolled"), chat(42, |_| {}), rerolled, &["First summary."]));
        let mut quiet = memory(json!({"useExperimentalImpl":experimental,"doNotSummarizeUserMessage":true,"processRegexScript":true}), json!([]), 400);
        quiet["ends"] = json!("");
        cases.push(case(&format!("{kind}, without the messages of the user"), chat(41, |_| {}), quiet, &[]));
    }
    for (name, root) in [("supa", json!({})), ("older hypa", json!({"hypav2":true})), ("a limit of a summary", json!({"maxSupaChunkSize":200}))] {
        for context in [400, 4000] {
            let mut fields = json!({"root":{"supaModelType":"subModel","supaMemoryPrompt":"Summarize."},"preset":{"subModel":"ollama-hosted","maxContext":context},
                "character":{"supaMemory":true},"replies":answers,"ends":""});
            fields["root"].as_object_mut().unwrap().extend(root.as_object().unwrap().clone());
            cases.push(case(&format!("{name}, context {context}"), chat(41, |_| {}), fields, &[]));
        }
    }
    let stored = |rows: &mut Vec<Value>| rows[5]["data"] = json!("Old row.");
    cases.push(case("supa with a stored summary", chat(41, stored), json!({"root":{"supaModelType":"subModel","supaMemoryPrompt":"Summarize."},"preset":{"subModel":"ollama-hosted","maxContext":400},
        "character":{"supaMemory":true},"conversation":{"supaMemoryData":"row-30\nStored summary."},"replies":answers,"ends":""}), &["Stored summary."]));
    compare(cases).await;
}

/// The explicit limit of the messages that a send reads.
#[tokio::test]
async fn a_limit_of_messages_is_the_same_from_pages() {
    let short = json!({"maxContext":400});
    let script = format!("{WAIT}function onStart(id) setChat(id, 38, 'By a script.') setChatVar(id, 'read', reads(id, 0, 38)) end");
    let mut cases = Vec::new();
    for window in [None, Some(1.0), Some(2.0), Some(1000.0)] {
        for (name, count, fields, sees) in [
            ("plain", 41, json!({"preset":short}), &["Row 40."][..]),
            ("a long context", 41, json!({}), &["Row 0."]),
            ("continued", 40, json!({"preset":short,"continue":true}), &["Row 39.Synthetic reply."]),
            ("rerolled", 42, json!({"preset":short,"reroll":true}), &["Synthetic reply."]),
            ("streamed", 41, json!({"preset":short,"replies":streamed(&["Synthetic ","reply."])}), &["Synthetic reply."]),
            ("a macro", 41, json!({"preset":{"maxContext":400,"mainPrompt":"Main {{previous_chat_log::0}}|{{lastmessageid}}"}}), &["Main"]),
            ("a script", 41, json!({"preset":{"maxContext":400,"mainPrompt":"Main {{getvar::read}}"},"lua":script}), &["By a script."]),
            ("a trigger", 41, json!({"preset":{"maxContext":400,"mainPrompt":"Main {{getvar::read}}"},"start":[v2("v2GetMessageAtIndex", json!({"index":"0","outputVar":"read"})),
                v2("v2ModifyChat", json!({"index":"39","value":"By a trigger."}))]}), &["By a trigger."]),
            ("lore", 41, json!({"preset":short,"character":{"globalLore":[entry("Row 0", "Old lore."), entry("Row 39", "New lore.")],
                "loreSettings":{"tokenBudget":100,"scanDepth":1000,"recursiveScanning":false}}}), &["New lore."]),
            ("memory", 41, json!({"root":{"hypaV3":true,"supaModelType":"subModel","hypaV3Settings":{"summarizationModel":"subModel","memoryTokensRatio":0.2,"recentMemoryRatio":1,"similarMemoryRatio":0,
                "queryChatCount":1,"preserveOrphanedMemory":false}},"preset":{"subModel":"ollama-hosted","maxContext":400},"character":{"supaMemory":true},
                "conversation":{"hypaV3Data":{"summaries":[summary("First summary.", 0..12), summary("Second summary.", 12..30)]}}}), &["First summary."]),
        ] {
            let mut fields = fields;
            fields["window"] = json!(window);
            cases.push(case(&format!("{name}, {}", window.map_or("no limit".into(), |window| format!("limit {window}"))), chat(count, |_| {}), fields, sees));
        }
    }
    compare(cases).await;
}

/// One old message that cannot be read, in each place that reads it. The complete read has no such end, so this says what is right.
#[tokio::test]
async fn a_message_that_no_place_can_read_never_reads_as_empty() {
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    // The prompt begins after the broken message, so only the named place reads it.
    let begins = |rows: &mut Vec<Value>| rows[20]["disabled"] = json!("allBefore");
    let main = |text: &str| json!({"preset":{"mainPrompt":text}});
    let script = |code: &str| json!({"preset":{"mainPrompt":"Main {{getvar::read}}"},"lua":format!("{WAIT}function onStart(id)\nsetChatVar(id, 'read', 'before')\n{code}\nsetChatVar(id, 'read', 'after')\nend")});
    let trigger = |effect: Value| json!({"start":[effect, keeps("after {{getvar::seen}}")]});
    let lore = json!({"character":{"globalLore":[entry("Row 3", "Old lore.")],"loreSettings":{"tokenBudget":500,"scanDepth":1000,"recursiveScanning":false}}});
    let memory = json!({"root":{"hypaV3":true,"supaModelType":"subModel","hypaV3Settings":{"summarizationModel":"subModel","memoryTokensRatio":0.2,"recentMemoryRatio":1,"similarMemoryRatio":0,"queryChatCount":1}},
        "preset":{"subModel":"ollama-hosted","maxContext":400},"character":{"supaMemory":true},"conversation":{"hypaV3Data":{"summaries":[]}}});
    let listener = format!("{WAIT}listenEdit('editRequest', function(id, value) value[1].content = value[1].content .. reads(id, 3) setChatVar(id, 'read', 'after') return value end)");
    // Whether the send goes on without the script that read.
    let mut cases = vec![
        ("the prompt of a continued reply", chat(40, |_| {}), json!({"continue":true}), false),
        ("the prompt of a reroll", chat(42, |_| {}), json!({"reroll":true}), false),
        ("a macro", chat(41, begins), main("Main {{previous_chat_log::3}}"), false),
        ("a macro over a list", chat(41, begins), main("Main {{history}}"), false),
        ("a macro in a message", chat(41, |rows| { begins(rows); rows[30]["data"] = json!("After {{previous_chat_log::3}}"); }), json!({}), false),
        ("the lorebook", chat(41, |_| {}), lore, false),
        ("the memory", chat(41, |_| {}), memory, false),
        ("a trigger", chat(41, begins), trigger(v2("v2GetMessageAtIndex", json!({"index":"3","outputVar":"seen"}))), false),
        ("a search of a trigger", chat(41, begins), trigger(v2("v2QuickSearchChat", json!({"value":"Row 3","condition":"loose","depth":"41","outputVar":"seen"}))), false),
        ("a change by a trigger", chat(41, begins), trigger(v2("v2ModifyChat", json!({"index":"3","value":"Changed."}))), false),
        ("a condition", chat(41, begins), json!({"character":{"triggerscript":[{"comment":"","type":"start","conditions":[{"type":"exists","value":"Row 3.","type2":"loose","depth":41}],"effect":[keeps("after")]}]}}), false),
        ("a request trigger", chat(41, begins), json!({"character":{"triggerscript":triggers("request", json!([v2("v2SetRequestState", json!({"index":"0","value":"Request {{previous_chat_log::3}}"}))]))}}), false),
        ("a request listener", chat(41, begins), json!({"lua":listener}), true),
    ];
    for (name, code) in [("getChatData", "getChatData(id, 3)"), ("getChat", "getChat(id, 3)"), ("getChatRole", "getChatRole(id, 3)"), ("getFullChat", "getFullChat(id)"),
        ("getRecentChats", "getRecentChats(id, 40)"), ("setChat", "setChat(id, 3, 'Changed.')"), ("setChatRole", "setChatRole(id, 3, 'user')"),
        ("cbs", "cbs('{{previous_chat_log::3}}')"), ("pcall", "pcall(function() getFullChat(id) end)")] {
        cases.push((name, chat(41, begins), script(code), true));
    }
    let mut failed = Vec::new();
    for (name, messages, fields, goes_on) in cases {
        let mut case = case(name, messages, fields, &[]);
        case["refuses"] = json!(3);
        let seen = AssertUnwindSafe(send(&case, true)).catch_unwind().await;
        let Ok(seen) = seen else { failed.push(format!("{name}: panics")); continue };
        let (ended, requests, shown) = (seen["ended"].to_string(), seen["requests"].as_array().unwrap().len(), seen["shown"].to_string());
        println!("{name}: {requests} requests, {ended}, {shown}");
        let right = if goes_on { ended.contains("Completed") && requests == 1 && shown.contains("a message of the chat cannot be read") } else { !ended.contains("Completed") && requests == 0 };
        // Nothing after the read ran, and no text stands where the message was.
        let read = seen["chat"]["scriptstate"]["$read"].as_str().unwrap_or("before");
        if !right || read != "before" { failed.push(format!("{name}: {requests} requests, {ended}, read {read}, {shown}")); }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

/// The message breaks once the provider has the request, so the reply's side reads it first.
#[tokio::test]
async fn a_message_that_a_reply_cannot_read_never_reads_as_empty() {
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let output = |code: &str| json!({"lua":format!("{WAIT}function onOutput(id)\nsetChatVar(id, 'read', 'before')\n{code}\nsetChatVar(id, 'read', 'after')\nend")});
    let mut failed = Vec::new();
    for (name, fields) in [
        ("getFullChat", output("getFullChat(id)")), ("setChat", output("setChat(id, 3, 'Changed.')")),
        ("a listener", json!({"lua":format!("{WAIT}listenEdit('editOutput', function(id, value) setChatVar(id, 'read', 'before') local seen = reads(id, 3) setChatVar(id, 'read', 'after') return seen end)")})),
        ("a trigger", json!({"effects":[keeps("before"), v2("v2GetMessageAtIndex", json!({"index":"3","outputVar":"seen"})), keeps("after")]})),
        ("a macro", json!({"character":{"customscript":[{"comment":"","type":"editoutput","in":"reply","out":"reply to {{previous_chat_log::3}}"}]}})),
    ] {
        let mut case = case(name, chat(41, |_| {}), fields, &[]);
        case["other"] = json!({"at":"request","refuses":3});
        let seen = AssertUnwindSafe(send(&case, true)).catch_unwind().await;
        let Ok(seen) = seen else { failed.push(format!("{name}: panics")); continue };
        println!("{name}: {}, {}", seen["ended"], seen["shown"]);
        let read = seen["chat"]["scriptstate"]["$read"].as_str().unwrap_or("before");
        let last = seen["chat"]["message"].as_array().unwrap().last().unwrap()["data"].as_str().unwrap();
        if seen["requests"].as_array().unwrap().len() != 1 || read != "before" || last.contains("reply to") || last.starts_with('|') {
            failed.push(format!("{name}: {}, read {read}, last {last}, {}", seen["ended"], seen["shown"]));
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

/// The cases a stop or the end of the process meets.
fn interrupted() -> Vec<(&'static str, usize, Value)> {
    let script = |function: &str| format!("{WAIT}{function} = async(function(id) setChat(id, 2, 'Mine.') insertChat(id, 5, 'user', 'Put in.') wait(id) setChat(id, 3, 'Mine after.') end)");
    vec![
        ("plain", 41, json!({})),
        ("streamed", 41, json!({"replies":streamed(&["Synthetic ","reply."])})),
        ("continued", 40, json!({"continue":true})),
        ("rerolled", 42, json!({"reroll":true})),
        ("choices", 41, json!({"replies":[{"multiline":["First answer.","Second answer."]}]})),
        ("a script before the request", 41, json!({"lua":"function onStart(id) setChat(id, 2, 'Mine.') insertChat(id, 5, 'user', 'Put in.') end"})),
        ("a variable of an old message", 41, json!({"preset":{"maxContext":400}})),
        ("a script after the reply", 41, json!({"lua":"function onOutput(id) setChat(id, 2, 'Mine.') insertChat(id, 5, 'user', 'Put in.') end"})),
        ("a trigger after the reply", 41, json!({"effects":[v2("v2ModifyChat", json!({"index":"2","value":"Mine."})), v2("v2CutChat", json!({"start":"1","end":"99"}))]})),
        ("a waiting script before the request", 41, json!({"lua":script("onStart")})),
        ("a waiting script after the reply", 41, json!({"lua":script("onOutput")})),
    ]
}

#[tokio::test]
async fn a_stop_is_the_same_from_pages() {
    let mut cases = Vec::new();
    for (name, count, fields) in interrupted() {
        let mut fields = fields;
        fields["other"] = json!({"at":if name.starts_with("a waiting") { "wait" } else { "request" },"stop":true});
        fields["ends"] = json!("");
        cases.push(case(name, chat(count, |_| {}), fields, &[]));
    }
    compare(cases).await;
}

/// The process ends while the provider answers, or after a commit of the reply. Another send follows.
#[tokio::test]
async fn a_restart_is_the_same_from_pages() {
    let mut cases = Vec::new();
    for (name, count, fields) in interrupted().into_iter().filter(|(name, ..)| !name.starts_with("a waiting")) {
        let mut fields = fields;
        fields["ends"] = json!("");
        let first = fields["replies"].as_array().map_or(json!({"content":"Synthetic reply."}), |replies| replies[0].clone());
        fields["replies"] = json!([first, {"content":"Next reply."}, {"content":"Last reply."}]);
        let mut held = fields.clone();
        held["other"] = json!({"at":"request","ends":true});
        cases.push(case(&format!("{name}, while the provider answers"), chat(count, |_| {}), held, &["restarted"]));
        // The edits of a reply are a commit of their own.
        for commit in 0..=u64::from(name.ends_with("after the reply")) {
            let mut lost = fields.clone();
            lost["lost"] = json!(commit);
            cases.push(case(&format!("{name}, after commit {commit}"), chat(count, |_| {}), lost, &["restarted"]));
        }
    }
    compare(cases).await;
}

/// The recorded sends that a stop meets while a script, a trigger, a listener or a dialog waits.
#[tokio::test]
async fn a_recorded_stop_during_a_wait_is_the_same_from_pages() {
    let file: Value = serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/reply-edits/send.cases.json")).unwrap();
    // open: output-back-listener-stopped, when another writer holds the store for a moment
    let cases = file["cases"].as_array().unwrap().iter().filter(|case| case["during"] == "stop").map(|case| {
        let mut case = case.clone();
        case["ends"] = json!("");
        case["sees"] = json!([]);
        case["other"] = json!({"at":if case["within"].is_string() { "call" } else { "wait" },"stop":true});
        case
    }).collect::<Vec<_>>();
    assert_eq!(cases.len(), 12);
    compare(cases).await;
}
