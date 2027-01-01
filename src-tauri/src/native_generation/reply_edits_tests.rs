//! Edits of stored messages that a reply commits.

use super::*;
use crate::native_generation::{cbs::PluginCapture, host_port::HostPort, inputs::SendMode};
use crate::persistent_store::generation::test_rows::{add_unread, take_unread};
use futures::FutureExt;
use risunest_sync_wire::unit::UnitValue;
use std::panic::AssertUnwindSafe;

fn recorded(id: &str) -> (Value, Value) {
    let read = |text: &str| {
        let file: Value = serde_json::from_str(text).unwrap();
        file["cases"].as_array().unwrap().iter().find(|case| case["id"] == id).unwrap_or_else(|| panic!("no case {id}")).clone()
    };
    (read(include_str!("../../../tests/fixtures/rust-core/reply-edits/send.cases.json")),
        read(include_str!("../../../tests/fixtures/rust-core/reply-edits/send.expected.json"))["result"].clone())
}

// The replies of a case as the provider sends them.
pub(super) fn tape(case: &Value) -> Vec<Reply> {
    case["replies"].as_array().unwrap().iter().map(|answer| {
        if let Some(chunks) = answer["stream"].as_array() {
            return Reply::Stream(chunks.iter().enumerate().map(|(index, text)|
                (stream_line(&json!({"message":{"content":text},"done":index + 1 == chunks.len()})), None)).collect());
        }
        if let Some(choices) = answer["multiline"].as_array() {
            let choices: Vec<_> = choices.iter().enumerate().map(|(index, text)|
                json!({"index":index,"message":{"role":"assistant","content":text},"finish_reason":"stop"})).collect();
            return Reply::Respond { status: "200 OK", body: json!({"choices":choices}).to_string().into_bytes() };
        }
        reply(&answer["content"].to_string(), None)
    }).collect()
}

pub(super) fn case_harness(origin: &str, case: &Value) -> Harness {
    let answers = |kind: &str| case["replies"].as_array().unwrap().iter().any(|answer| answer.get(kind).is_some());
    let (choices, streaming) = (answers("multiline"), answers("stream"));
    let mut root = json!({"useStreaming":streaming});
    let mut preset = json!({"useStreaming":streaming});
    if choices {
        root["genTime"] = json!(2);
        root["openAIKey"] = json!("synthetic-key");
        preset["aiModel"] = json!("gpt-5.4");
    }
    let mut character = json!({});
    let mut triggers = Vec::new();
    if let Some(code) = case["lua"].as_str() {
        triggers.push(json!({"comment":"","type":"manual","conditions":[],"effect":[{"type":"triggerlua","code":code}]}));
    }
    if case["start"].is_array() {
        triggers.push(json!({"comment":"","type":"start","conditions":[],"effect":case["start"]}));
    }
    if case["effects"].is_array() {
        triggers.push(json!({"comment":"","type":"output","conditions":[],"effect":case["effects"]}));
    }
    if case["pressed"].is_array() {
        triggers.push(json!({"comment":"Synthetic button","type":"manual","conditions":[],"effect":case["pressed"]}));
    }
    if !triggers.is_empty() { character["triggerscript"] = json!(triggers); }
    for (target, field) in [(&mut root, "root"), (&mut preset, "preset"), (&mut character, "character")] {
        if let Some(patch) = case[field].as_object() { target.as_object_mut().unwrap().extend(patch.clone()); }
    }
    let mut messages = case["messages"].clone();
    add_unread(&mut messages);
    let mut harness = output_harness(origin, &json!({"second":case["second"],"root":root,"preset":preset,"character":character,
        "conversation":case["conversation"],"messages":messages}));
    if case["continue"] == true { harness.intent.mode = SendMode::Continue { used_continue_tokens: 0 }; }
    let host = harness.intent.host.as_mut().unwrap();
    if case["within"] == "plugin" { host.plugins = Some(PluginCapture { settled: true, edit_output: 1, ..Default::default() }); }
    host.page_calls |= case["within"] == "dialog";
    if case["paged"] == true { harness.page_history(); }
    harness
}

// Answers the plugin or the dialog of a case, whose first call takes until somebody has changed the fields.
async fn answer_page(case: &Value, store: &mut PersistentStore, port: &HostPort) {
    use super::plugin_editoutput::{answer, next_call, show_dialog};
    let (consumer, mut delivered) = (uuid::Uuid::new_v4(), None);
    for at in 0..case["replies"][0]["multiline"].as_array().map_or(1, Vec::len) {
        let (id, call) = next_call(port, consumer, &mut delivered).await;
        if case["within"] == "dialog" { show_dialog(port, consumer, id).await; }
        if at == 0 { crate::native_generation::interaction::tests::assign(store, &case["during"]); }
        let text = call["text"].as_str().map_or_else(|| "Edited.".into(), |text| format!("{text} Edited."));
        delivered = answer(port, consumer, id, &json!({"ok":true,"value":text}).to_string()).await;
    }
}

async fn ready(harness: &mut Harness, server: &loopback::Server) -> ReadyOllama {
    let ticket = harness.reserve();
    harness.store.generation_bind_reroll(&ticket, "live").unwrap();
    let mut ready = harness.ready_for(&ticket, RegistryLimits::PRODUCTION).await;
    if harness.store.read_root(None).unwrap().value["genTime"] == 2 {
        ready.set_openai_direct_test_url(format!("{}/v1/chat/completions", server.origin));
    }
    ready
}

// The conversation another connection reads, in the form the TypeScript recording keeps.
fn stored(harness: &Harness, case: &Value) -> Value {
    let other = harness.store.open_native_job_store().unwrap();
    let mut chat = other.read_conversation("character", "conversation", None).unwrap().unwrap().value;
    take_unread(&mut chat["message"], &case["messages"]);
    let former = case["conversation"]["rerollRecovery"]["original"].as_array();
    let known: Vec<_> = case["messages"].as_array().into_iter().chain(former).flatten().map(|row| row["chatId"].clone()).collect();
    let messages: Vec<_> = chat["message"].as_array().unwrap().iter().map(|row| {
        let mut row = row.clone();
        let variants = row.as_object_mut().unwrap().shift_remove("responseVariants");
        if row.get("generationInfo").is_some() {
            row = json!({"reply":true,"role":row["role"],"data":row["data"]});
        } else if !known.contains(&row["chatId"]) {
            assert!(row["chatId"].as_str().is_some_and(|id| !id.is_empty()), "{row}");
            row["chatId"] = json!("new");
        }
        if let Some(variants) = variants {
            row["variants"] = variants["candidates"].as_array().unwrap().iter().map(|candidate| candidate["messages"].as_array().unwrap().iter()
                .map(|row| json!({"role":row["role"],"data":row["data"]})).collect::<Vec<_>>()).collect();
        }
        row
    }).collect();
    let mut state = json!({"messages":messages,"note":chat.get("note"),"scriptstate":chat.get("scriptstate").cloned().unwrap_or(json!({}))});
    if case["records"] == true {
        let character = other.read_character("character", None).unwrap().unwrap().value;
        let texts = ["name", "desc", "firstMessage", "replaceGlobalNote", "backgroundHTML", "globalLore"].into_iter()
            .filter_map(|field| Some((field.to_owned(), character.get(field)?.clone()))).collect::<serde_json::Map<_, _>>();
        state["records"] = json!({"localLore":chat.get("localLore"),"character":texts,
            "persona":other.read_root(None).unwrap().value["personas"][0]["personaPrompt"]});
    }
    state
}

fn recorded_state(expected: &Value) -> Value {
    let mut state = json!({"messages":expected["messages"],"note":expected["note"],"scriptstate":expected["scriptstate"]});
    if let Some(records) = expected["records"].as_object() {
        state["records"] = json!({"localLore":records["localLore"],"character":records["character"],"persona":records["persona"]});
        // The page gives a character without a background an empty one when it opens it.
        let character = state["records"]["character"].as_object_mut().unwrap();
        if character.get("backgroundHTML").is_some_and(|html| html == "") { character.shift_remove("backgroundHTML"); }
    }
    state
}

fn wire(server: &loopback::Server) -> Vec<Value> {
    server.requests().iter().map(|request| serde_json::from_slice(&request.body).unwrap()).collect()
}

pub(super) fn resends(harness: &Harness, ticket: &Ticket) -> bool {
    let terminal = harness.store.generation_execution(ticket).unwrap().unwrap().terminal;
    matches!(terminal, Some(generation::TerminalDecision::Normal { resend_chat: true, .. }))
}

// Until a trigger or listener of the send stored that it waits.
async fn stored_waiting(store: &PersistentStore, waiting: &str, ended: impl Fn() -> bool) {
    while !ended() && !waits_as(store, waiting) {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

// Presses the button of a case, switches its toggle or edits its fields during a wait of the send.
async fn change_during_wait(id: &str, case: &Value, store: &mut PersistentStore, ended: impl Fn() -> bool) {
    use crate::native_generation::interaction::{tests, InteractionReply};
    for waiting in ["yes", "again"].into_iter().take(if case["during"] == "twice" { 2 } else { 1 }) {
        stored_waiting(store, waiting, &ended).await;
        if case["during"] == "toggle" { return tests::toggle(store); }
        if case["during"].is_object() { return tests::assign(store, &case["during"]); }
        let reply = tests::press(store, "Synthetic button").await;
        assert!(matches!(&reply, InteractionReply::Committed { end: Some(end), .. } if end.ran && end.failed.is_none()), "{id}: {reply:?}");
    }
}

// Runs a recorded send with the sends that follow it, and compares what it stored and asked with the recording.
async fn replay(id: &str) -> (Harness, Ticket, OwnerExecution) {
    let (case, expected) = recorded(id);
    replay_case(id, &case, &expected, Read::Paged).await;
    replay_case(id, &case, &expected, Read::Complete).await
}

/// All messages at once, the last one with the others on demand, or the explicit window that starts there.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Read { Complete, Paged, Window(usize) }

/// The case as the page leaves the conversation when it asks for another candidate of the last answer.
pub(super) fn begin_reroll(case: &Value) -> Value {
    let mut case = case.clone();
    let messages = case["messages"].as_array_mut().unwrap();
    let original = messages.pop().unwrap();
    let (start, anchor) = (messages.len(), messages.last().unwrap()["chatId"].clone());
    case["conversation"]["rerollRecovery"] = json!({"attemptId":"synthetic-reroll","phase":"generating","startIndex":start,"anchorId":anchor,
        "original":[original],"responseCount":1,"outputs":{}});
    case
}

async fn replay_case(id: &str, case: &Value, expected: &Value, read: Read) -> (Harness, Ticket, OwnerExecution) {
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let rerolls = case["reroll"] == true;
    let case = &if rerolls { begin_reroll(case) } else { case.clone() };
    let mut replies = tape(case);
    let during = !case["during"].is_null();
    // What waits is a trigger or listener before the request or one of the reply.
    let (mut starting, mut replying) = (during && id.starts_with("start-"), during && id.starts_with("output-"));
    let mut pressed = (!during && case["pressed"].is_array()).then(|| Arc::new(Notify::new()));
    if let Some(release) = &pressed {
        let first = replies.remove(0);
        replies.insert(0, gated(release, first));
    }
    let server = serve(replies).await;
    let mut harness = case_harness(&server.origin, case);
    if read == Read::Paged { harness.page_history(); }
    let window = match read { Read::Window(start) => Some(start), _ => None };
    harness.intent.history_window = window.map(|_| crate::native_generation::inputs::HistoryWindowRequest { multiplier: 1.0 });
    let mut next = if std::mem::take(&mut starting) {
        let ticket = harness.reserve();
        if rerolls { harness.store.generation_bind_reroll(&ticket, "live").unwrap(); }
        let (told, mut updates) = tokio::sync::mpsc::unbounded_channel();
        harness.host = harness.host.with_hypa_progress(Arc::new(move |update| { let _ = told.send(update); }));
        let reserved = harness.store.revision().unwrap();
        let held = id.ends_with("-late").then(|| harness.hold_wait("yes"));
        let task = harness.preparing(&ticket);
        change_during_wait(id, case, &mut harness.store, || task.is_finished()).await;
        drop(held);
        let shown = tokio::time::timeout(std::time::Duration::from_secs(10), updates.recv()).await;
        assert!(matches!(shown, Ok(Some(Some(owner::HypaProgress::Stored(revision)))) if revision > reserved), "{id}: {shown:?}");
        match prepared(task).await.unwrap() {
            ReadyPreparation::Ready(ready) => ready,
            other => panic!("{id}: {other:?}"),
        }
    } else { ready(&mut harness, &server).await };
    let journal: Value = serde_json::from_str(&harness.store.device_store().unwrap().connection().query_row(
        "SELECT value FROM device_settings WHERE key='native-generation-journal-v1'", [], |row| row.get::<_, String>(0)).unwrap()).unwrap();
    let record = &journal["journal"]["records"][next.ticket().sequence.0.to_string()];
    assert_eq!(record["preparation"]["window"]["start"].as_u64(), window.map(|start| start as u64), "{id}");
    let (ticket, execution) = loop {
        let ticket = next.ticket().clone();
        let port = case["within"].is_string().then(Arc::<HostPort>::default);
        if let Some(port) = &port { next.attach_host_port(|| Some(port.clone())); }
        let held = (replying && id.ends_with("-late")).then(|| harness.hold_wait("yes"));
        let task = harness.execute(next);
        if let Some(port) = &port {
            replying = false;
            answer_page(case, &mut harness.store, port).await;
        }
        if let Some(release) = pressed.take() {
            use crate::native_generation::interaction::{tests::press, InteractionReply};
            server.seen().await;
            let reply = press(&mut harness.store, "Synthetic button").await;
            assert!(matches!(&reply, InteractionReply::Committed { end: Some(end), .. } if end.ran && end.failed.is_none()), "{id}: {reply:?}");
            release.notify_one();
        }
        if std::mem::take(&mut replying) { change_during_wait(id, case, &mut harness.store, || task.is_finished()).await; }
        drop(held);
        let execution = finish(task).await;
        let follow_up = execution.result.as_ref().ok().and_then(|status| status.follow_up.clone());
        if let Some(crate::native_generation::operation::FollowUp::Continue { used_continue_tokens, .. }) = follow_up {
            harness.intent.mode = SendMode::Continue { used_continue_tokens };
            harness.intent.target.expected_revision = harness.store.revision().unwrap();
            let (child, ..) = service::reserve_ollama_with_route(&mut harness.store, &harness.intent, Some(&ticket)).unwrap();
            harness.store.generation_bind_reroll(&child, "live").unwrap();
            next = harness.ready_for(&child, RegistryLimits::PRODUCTION).await;
        } else if resends(&harness, &ticket) {
            harness.intent.target.expected_revision = harness.store.revision().unwrap();
            next = ready(&mut harness, &server).await;
        } else {
            break (ticket, execution);
        }
    };
    if rerolls {
        let conversation = harness.store.read_conversation("character", "conversation", None).unwrap().unwrap().value;
        let outputs: Vec<_> = conversation["message"].as_array().unwrap().iter()
            .filter(|row| row["chatId"].as_str().is_some_and(|id| conversation["rerollRecovery"]["outputs"].get(id).is_some())).map(|row| &row["data"]).collect();
        assert_eq!(json!(outputs), expected["outputs"], "{id}");
        let finished = harness.store.generation_finish_reroll(&ticket, generation::RerollAction::Commit, "live").unwrap();
        assert!(matches!(finished, generation::RerollDisposition::Projected(_)), "{id}: {finished:?}, {:?}", execution.diagnostic);
    }
    assert_eq!(stored(&harness, case), recorded_state(expected), "{id}: {:?}", execution.diagnostic);
    let requests = wire(&server);
    assert_eq!(requests.len(), expected["requests"], "{id}");
    let prompt = requests.last().unwrap()["messages"].as_array().unwrap();
    let last: Vec<_> = prompt[prompt.len().saturating_sub(3)..].iter()
        .map(|message| json!({"role":message["role"],"content":message["content"]})).collect();
    assert_eq!(json!(last), expected["lastPrompt"], "{id}");
    if let Some(recorded) = expected["records"]["prompt"].as_array() {
        let contents = |prompt: &[Value]| prompt.iter().map(|message| json!([message["role"], message["content"]])).collect::<Vec<_>>();
        assert_eq!(contents(prompt), contents(recorded), "{id}");
    }
    let outcome = match &expected["returned"] {
        Value::Bool(true) => Phase::Completed,
        Value::Bool(false) => Phase::Stale,
        _ => Phase::Failed,
    };
    assert_eq!(phase(&execution), outcome, "{id}: {:?}", execution.diagnostic);
    (harness, ticket, execution)
}

#[tokio::test]
async fn a_button_pressed_while_the_answer_is_awaited_writes_beside_the_send() {
    for id in ["pressed-append", "pressed-continue-append", "pressed-edit-cut"] { replay(id).await; }
}

// Every send that does not end as recorded, but for what `differs` changes in the recording.
async fn failing(ids: &[&'static str], differs: impl Fn(&str, &mut Value)) -> Vec<(&'static str, Read)> {
    let mut failed = Vec::new();
    for &id in ids {
        let (case, mut expected) = recorded(id);
        differs(id, &mut expected);
        for read in [Read::Complete, Read::Paged] {
            if AssertUnwindSafe(replay_case(id, &case, &expected, read)).catch_unwind().await.is_err() { failed.push((id, read)); }
        }
    }
    failed
}

// A lorebook that the send and another writer changed keeps the entries of both. TypeScript drops one side.
fn keeps_both_lorebooks(id: &str, expected: &mut Value) {
    if id == "output-wait-listener-lore" {
        let (_, own) = recorded("output-wait-lore-own");
        let own = own["records"]["localLore"].as_array().unwrap()[1..].to_vec();
        expected["records"]["localLore"].as_array_mut().unwrap().extend(own);
    }
    if !id.ends_with("-wait-lore-own") && !id.contains("-wait-lore-held") { return; }
    let (_, pressed) = recorded(&format!("{}-wait-lore-pressed", id.split('-').next().unwrap()));
    let theirs = pressed["records"]["localLore"].as_array().unwrap().iter().find(|entry| entry["comment"] == "Theirs").unwrap().clone();
    // A trigger stores none of its entries before its end.
    expected["records"]["localLore"].as_array_mut().unwrap().insert(1, theirs);
}

// The messages the trigger cut are gone and the one that somebody added stays. TypeScript drops the cut and ends the send,
// before its request when the start trigger made the cut.
fn makes_the_cut(id: &str, expected: &mut Value) {
    if !id.ends_with("-wait-own-cut") { return; }
    expected["messages"].as_array_mut().unwrap().remove(0);
    if id.starts_with("start-") {
        let (_, sent) = recorded("start-wait-variable");
        for field in ["requests", "lastPrompt"] { expected[field] = sent[field].clone(); }
        expected["messages"].as_array_mut().unwrap().push(sent["messages"].as_array().unwrap().last().unwrap().clone());
    }
    expected["returned"] = json!(true);
}

#[tokio::test]
async fn a_waiting_start_trigger_goes_on_with_what_others_stored() {
    let failed = failing(&["start-wait-variable", "start-wait-message", "start-wait-loop-pause", "start-wait-answer", "start-wait-message-edit",
        "start-wait-message-pause", "start-wait-script", "start-wait-script-message", "start-wait-toggle", "start-wait-fields", "start-wait-fields-over",
        "start-wait-fields-own", "start-wait-own-script", "start-wait-script-fields", "start-wait-script-desc", "start-wait-script-shared", "start-wait-lore-pressed", "start-wait-lore-own", "start-wait-lore-lacking",
        "start-wait-lore-held", "start-wait-lore-held-error", "start-wait-lore-held-trigger",
        "start-wait-note-pressed", "start-wait-moved-twice", "start-wait-own-cut", "start-wait-moved",
        "start-wait-moved-front", "start-wait-continue", "start-wait-listener", "start-wait-listener-fields", "start-wait-listener-twice", "start-wait-fields-extended",
        "start-wait-script-extended", "start-reroll-added", "start-reroll-added-before", "start-reroll-added-after", "start-reroll-added-edit",
        "start-reroll-asked-away", "start-reroll-taken-back", "start-reroll-listener", "start-reroll-listener-after", "start-reroll-listener-char",
        "start-reroll-listener-asked-away"], |id, expected| {
        keeps_both_lorebooks(id, expected);
        makes_the_cut(id, expected);
        // The macros of a script read the trigger's own description until another writer changes the stored one.
        if id == "start-wait-own-script" { expected["scriptstate"]["$macros"] = json!("theirs mine Synthetic description. Their persona."); }
        // The send goes on with the note that the page has now. TypeScript ends it with an error.
        if id == "start-wait-fields-own" {
            let (_, sent) = recorded("start-wait-fields");
            for field in ["messages", "requests", "returned", "lastPrompt"] { expected[field] = sent[field].clone(); }
            expected["records"]["prompt"] = sent["records"]["prompt"].clone();
        }
    }).await;
    assert!(failed.is_empty(), "{failed:?}");
}

#[tokio::test]
async fn a_waiting_output_trigger_goes_on_with_what_others_stored() {
    let failed = failing(&["output-wait-variable", "output-wait-message", "output-wait-loop-pause", "output-wait-answer", "output-wait-message-edit",
        "output-wait-message-pause", "output-wait-script", "output-wait-script-message", "output-wait-toggle", "output-wait-reply-edit",
        "output-wait-own-edit", "output-wait-stream", "output-wait-fields", "output-wait-fields-over", "output-wait-fields-own", "output-wait-own-script",
        "output-wait-script-fields", "output-wait-script-desc", "output-wait-script-shared",
        "output-wait-lore-pressed", "output-wait-lore-own", "output-wait-lore-lacking", "output-wait-lore-failed", "output-wait-note-pressed",
        "output-wait-lore-held", "output-wait-lore-held-error", "output-wait-lore-held-trigger", "output-wait-lore-held-failed",
        "output-wait-moved", "output-wait-moved-front", "output-wait-moved-twice", "output-wait-own-cut", "output-wait-continue",
        "output-wait-listener", "output-wait-listener-choices", "output-wait-listener-continue", "output-wait-listener-silent",
        "output-wait-listener-fields", "output-wait-listener-fields-choices", "output-wait-listener-lore", "output-wait-listener-persona",
        "output-wait-plugin-fields", "output-wait-plugin-choices", "output-wait-plugin-stream", "output-wait-dialog-stream",
        "output-wait-fields-extended", "output-wait-script-extended"], |id, expected| {
        keeps_both_lorebooks(id, expected);
        makes_the_cut(id, expected);
        if id == "output-wait-own-script" { expected["scriptstate"]["$macros"] = json!("theirs mine Their description. Their persona."); }
        // An edit of the reply itself ends the send with what it stored before.
        if id == "output-wait-reply-edit" {
            for name in ["$last", "$seen"] { expected["scriptstate"].as_object_mut().unwrap().remove(name); }
        }
        // TypeScript stores the same and then says that the reply could not be applied.
        if ["output-wait-message", "output-wait-message-pause", "output-wait-message-edit", "output-wait-script-message", "output-wait-stream",
            "output-wait-lore-pressed", "output-wait-lore-own", "output-wait-lore-held", "output-wait-lore-held-error", "output-wait-lore-held-trigger",
            "output-wait-note-pressed", "output-wait-moved", "output-wait-moved-front",
            "output-wait-moved-twice", "output-wait-continue"].contains(&id) { expected["returned"] = json!(true); }
    }).await;
    assert!(failed.is_empty(), "{failed:?}");
}

// TypeScript measures every write against what the wait stored.
#[tokio::test]
async fn a_run_that_puts_the_earlier_values_back_after_a_wait_leaves_them_stored() {
    let failed = failing(&["start-back-script", "start-back-script-twice", "start-back-script-again", "start-back-script-failed",
        "start-back-listener", "start-back-listener-twice", "start-back-listener-again", "start-back-listener-failed",
        "start-back-trigger", "start-back-trigger-twice", "start-back-late", "start-reroll-back", "output-reroll-back",
        "output-back-script", "output-back-script-twice", "output-back-script-again", "output-back-script-failed",
        "output-back-listener", "output-back-listener-twice", "output-back-listener-again", "output-back-listener-failed",
        "output-back-trigger", "output-back-trigger-twice", "output-back-listener-choices", "output-back-listener-stream",
        "output-back-script-stream", "output-back-script-continue", "output-back-late"], |_, _| {}).await;
    assert!(failed.is_empty(), "{failed:?}");
}

#[tokio::test]
async fn a_script_that_waits_during_a_stop_puts_the_earlier_values_back() {
    for id in ["start-back-script-stopped", "start-back-listener-stopped", "start-back-trigger-stopped", "output-back-script-stopped",
        "output-back-listener-stopped", "output-back-trigger-stopped",
        "output-back-choices-stopped", "output-back-continue-stopped", "output-back-dialog-stopped",
        "output-stopped-listeners", "output-stopped-listeners-asked", "output-stopped-listeners-continue"] {
        let (case, expected) = recorded(id);
        let server = serve(tape(&case)).await;
        let mut harness = case_harness(&server.origin, &case);
        if id.starts_with("start-") {
            let ticket = harness.reserve();
            let held = harness.hold_wait("yes");
            let task = harness.preparing(&ticket);
            stored_waiting(&harness.store, "yes", || task.is_finished()).await;
            service::cancel_generation(&mut harness.store, &ticket).unwrap();
            drop(held);
            let ended = prepared(task).await;
            assert!(matches!(&ended, Ok(ReadyPreparation::Existing(status)) if status.phase == Phase::Cancelled), "{id}: {ended:?}");
        } else {
            use super::plugin_editoutput::{answer, open_choice_dialog};
            let mut ready = ready(&mut harness, &server).await;
            let ticket = ready.ticket().clone();
            let port = case["within"].is_string().then(Arc::<HostPort>::default);
            if let Some(port) = &port { ready.attach_host_port(|| Some(port.clone())); }
            let held = port.is_none().then(|| harness.hold_wait("yes"));
            let task = harness.execute(ready);
            let consumer = uuid::Uuid::new_v4();
            let mut asked = None;
            if let Some(port) = &port { asked = Some(open_choice_dialog(port, consumer, "name?").await); }
            else { stored_waiting(&harness.store, "yes", || task.is_finished()).await; }
            service::cancel_generation(&mut harness.store, &ticket).unwrap();
            drop(held);
            if let (Some(port), Some(call)) = (&port, asked) {
                let edited = r#"{"ok":true,"value":"Edited."}"#;
                answer(port, consumer, call, edited).await;
                if id == "output-stopped-listeners-asked" {
                    let call = open_choice_dialog(port, consumer, "again?").await;
                    answer(port, consumer, call, edited).await;
                }
            }
            finish(task).await;
        }
        assert_eq!(stored(&harness, &case), recorded_state(&expected), "{id}");
        assert_eq!(wire(&server).len(), expected["requests"], "{id}");
    }
}

// The stop comes before each step of the send in turn, also between the end of a script and the commit of its last writes. What
// a script stored for the time of its wait never outlives a reply that the stop drops.
#[tokio::test]
async fn a_stop_before_any_step_leaves_nothing_that_a_script_stored_for_its_wait() {
    let mut failed = Vec::new();
    for id in ["start-back-script-stopped", "output-back-listener-stopped", "output-back-choices-stopped"] {
        let case: Value = serde_json::from_str(&recorded(id).0.to_string().replace("sleep(id, 400)", "sleep(id, 1)")).unwrap();
        let mut ends = Vec::new();
        for step in 0.. {
            let server = serve(tape(&case)).await;
            let mut harness = case_harness(&server.origin, &case);
            let reached = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let stop_at = |harness: &Harness, ticket: Ticket| {
                let reached = reached.clone();
                harness.faults(at(step, vec![Some(Fault::Before(Box::new(move |store| {
                    service::cancel_generation(store, &ticket).unwrap();
                    reached.store(true, std::sync::atomic::Ordering::SeqCst);
                })))]));
            };
            let prepared = if id.starts_with("start-") {
                let ticket = harness.reserve();
                stop_at(&harness, ticket.clone());
                match prepared(harness.preparing(&ticket)).await.unwrap() {
                    ReadyPreparation::Ready(ready) => Some(ready),
                    ReadyPreparation::Existing(_) | ReadyPreparation::Failed { .. } => None,
                }
            } else {
                let ready = ready(&mut harness, &server).await;
                stop_at(&harness, ready.ticket().clone());
                Some(ready)
            };
            if let Some(ready) = prepared { finish(harness.execute(ready)).await; }
            if !reached.load(std::sync::atomic::Ordering::SeqCst) { break; }
            let (rows, busy) = (harness.messages().len(), harness.conversation()["scriptstate"]["$busy"].clone());
            if rows == 3 && busy != "0" { failed.push(format!("{id}, stopped before step {step}: {busy}")); }
            ends.push(rows);
        }
        // The steps go from a send that has not begun to a stored reply.
        assert!(ends.len() > 4 && ends.first() == Some(&3) && ends.last() == Some(&4), "{id}: {ends:?}");
    }
    assert!(failed.is_empty(), "{failed:#?}");
}

#[tokio::test]
async fn a_start_trigger_that_fails_after_a_wait_sends_nothing_and_keeps_what_others_stored() {
    let id = "start-wait-lore-failed";
    let (case, expected) = recorded(id);
    let server = serve(tape(&case)).await;
    let mut harness = case_harness(&server.origin, &case);
    let ticket = harness.reserve();
    let task = harness.preparing(&ticket);
    change_during_wait(id, &case, &mut harness.store, || task.is_finished()).await;
    let ended = prepared(task).await;
    assert!(matches!(&ended, Ok(ReadyPreparation::Failed { status, .. }) if status.phase == Phase::Failed), "{ended:?}");
    assert!(server.requests().is_empty());
    assert_eq!(stored(&harness, &case), recorded_state(&expected));
}

#[tokio::test]
async fn an_output_trigger_stores_its_note_with_the_reply() {
    for id in ["note", "note-twice", "note-linked", "note-then-error"] { replay(id).await; }
}

// The queued writes of the note and its preset link, as another device receives them.
fn queued_note(store: &PersistentStore) -> Vec<lww::Change> {
    store.library_rows().prepare("SELECT key,stamp,value FROM lww_outbox WHERE key LIKE '[\"conversation\",%'
        AND (key LIKE '%\"note\"]' OR key LIKE '%\"authorNotePreset\"]') ORDER BY key").unwrap()
        .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?))).unwrap()
        .map(|row| {
            let (key, stamp, value) = row.unwrap();
            lww::Change { key: serde_json::from_value(json!(key)).unwrap(), stamp: serde_json::from_str(&stamp).unwrap(),
                value: serde_json::from_str(&value).unwrap() }
        }).collect()
}

#[tokio::test]
async fn a_note_after_a_reply_detaches_the_chat_from_its_note_preset() {
    let written = "A note from the reply.";
    // The second note repeats the text its link was made for, so only the link changes.
    for note in ["", written] {
        let (mut case, _) = recorded("note");
        case["root"] = json!({"authorNotePresets":[{"id":"preset-note","name":"Synthetic","text":"Preset note."}]});
        case["conversation"] = json!({"note":note,"authorNotePreset":{"id":"preset-note",
            "fingerprint":crate::persistent_store::author_note::fingerprint(note)}});
        let server = serve(tape(&case)).await;
        let mut harness = case_harness(&server.origin, &case);
        let mut device = case_harness(&server.origin, &case);
        let other = &mut device.store;
        for store in [&mut harness.store, &mut *other] { bind(store, SyncTarget::Server("synthetic-server".into())); }
        let ready = ready(&mut harness, &server).await;
        let ticket = ready.ticket().clone();
        let execution = finish(harness.execute(ready)).await;
        assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
        let chat = harness.conversation();
        assert_eq!((&chat["note"], chat.get("authorNotePreset")), (&json!(written), None), "{note}");
        assert_eq!(chat["scriptstate"]["$read"], written);
        assert_output_row(&harness, &ticket, &execution, "Synthetic reply.");
        let linked: i64 = harness.store.library_rows().query_row("SELECT (SELECT count(*) FROM conversations WHERE compact_detail LIKE '%authorNotePreset%'
            OR external_fields LIKE '%authorNotePreset%') + (SELECT count(*) FROM record_fields WHERE field='authorNotePreset')", [], |row| row.get(0)).unwrap();
        assert_eq!(linked, 0, "{note}");

        let changes = queued_note(&harness.store);
        let removed: Vec<_> = changes.iter().filter(|change| change.value == UnitValue::Deleted).map(|change| change.key.components()[3].clone()).collect();
        assert_eq!(removed, ["authorNotePreset"], "{note}");
        assert!(other.read_conversation("character", "conversation", None).unwrap().unwrap().value.get("authorNotePreset").is_some());
        let header = lww::Header { binding_authority: other.lww_binding_authority().unwrap(), request_id: uuid::Uuid::new_v4().to_string() };
        other.lww_stage_receive(&lww::StageReceive { header: header.clone(), changes,
            progress: lww::Progress { kind: "server".into(), cursor: 1.into(), writer_id: None }, admitted_time_upper_ms: u64::MAX.into() }).unwrap();
        other.lww_apply_receive(&lww::ApplyReceive { header: header.clone(), generating: Vec::new() }).unwrap();
        other.lww_finish_receive(&header).unwrap();
        let received = other.read_conversation("character", "conversation", None).unwrap().unwrap().value;
        assert_eq!((&received["note"], received.get("authorNotePreset")), (&json!(written), None), "{note}");
    }
}

#[tokio::test]
async fn an_output_trigger_moves_messages_around_the_stored_reply() {
    for id in ["cut-before", "cut-before-relative", "append-user", "append-char", "append-then-cut", "modify-around-cut", "v1-cut-impersonate",
        "append-then-error", "choices-append-cut", "stream-append-cut"] {
        replay(id).await;
    }
}

// The later effects of the trigger read what the command left. In TypeScript they still read the messages from before it.
#[tokio::test]
async fn a_command_of_an_output_trigger_moves_messages_around_the_stored_reply() {
    for (id, read) in [
        ("command-send", json!({"$after":"5","$seen":"Added by a command."})),
        ("command-send-as", json!({"$seen":"Asked by a command."})),
        ("command-comment", json!({"$seen":"Synthetic reply.<Comment>\nA remark.\n</Comment>"})),
        ("command-cut-before", json!({"$rows":"1","$seen":"First question."})),
        ("command-cut-reply", json!({})),
        ("command-del", json!({"$rows":"2"})),
        ("command-stream-send", json!({"$after":"5"})),
    ] {
        let (case, mut expected) = recorded(id);
        expected["scriptstate"].as_object_mut().unwrap().extend(read.as_object().unwrap().clone());
        for read in [Read::Complete, Read::Paged] { replay_case(id, &case, &expected, read).await; }
    }
}

#[tokio::test]
async fn an_output_script_moves_messages_around_the_stored_reply() {
    for id in ["lua-role", "lua-add-remove", "lua-insert-before", "lua-insert-tail", "lua-cut", "lua-reorder", "lua-full-chat-edit",
        "lua-append-then-error", "lua-then-effects"] {
        replay(id).await;
    }
}

#[tokio::test]
async fn an_output_trigger_moves_messages_around_a_continued_reply() {
    for id in ["continue-cut-before", "continue-append", "lua-continue-insert", "stream-continue-cut", "stream-continue-append"] {
        replay(id).await;
    }
}

#[tokio::test]
async fn the_rules_of_a_send_read_nested_macros_and_unset_toggles() {
    for id in ["rules-read-again", "rules-read-again-stream"] { replay(id).await; }
}

#[tokio::test]
async fn an_output_trigger_can_remove_the_reply_it_follows() {
    for id in ["cut-reply", "cut-everything", "append-twice-cut-reply", "continue-cut-reply", "stream-cut-reply",
        "lua-remove-reply", "lua-full-chat-drops-reply"] {
        let (mut harness, ticket, _) = replay(id).await;
        let saved = harness.conversation();
        restart_owner(&harness.store, &ticket);
        assert_eq!(harness.store.generation_recover(&ticket).unwrap().phase, Phase::Stale, "{id}");
        assert_eq!(harness.conversation(), saved, "{id}");
    }
}

#[tokio::test]
async fn the_requests_after_a_reply_read_the_messages_its_output_trigger_left() {
    for id in ["append-resend", "igp-after-append", "auto-continue-after-append", "auto-continue-after-cut",
        "auto-continue-started", "auto-continue-started-front", "auto-continue-started-cut", "auto-continue-started-request", "auto-continue-started-stream"] { replay(id).await; }
}

#[tokio::test]
async fn an_output_listener_moves_messages_before_the_reply_is_added() {
    for id in ["listen-text", "listen-role", "listen-add", "listen-insert-before", "listen-remove", "listen-remove-tail", "listen-cut",
        "listen-cut-everything", "listen-full-chat", "listen-add-then-error", "listen-add-then-effects", "listen-add-then-script"] {
        replay(id).await;
    }
}

#[tokio::test]
async fn an_output_listener_moves_messages_around_a_reply_that_has_its_row() {
    for id in ["listen-choices-add", "listen-choices-second-cut", "listen-continue-insert", "listen-continue-add",
        "listen-stream-add", "listen-stream-cut", "listen-stream-continue-insert"] {
        replay(id).await;
    }
}

#[tokio::test]
async fn an_output_listener_can_remove_the_reply_it_follows() {
    for id in ["listen-choices-second-removes-reply", "listen-continue-remove-tail", "listen-stream-remove-reply"] {
        let (mut harness, ticket, _) = replay(id).await;
        let saved = harness.conversation();
        restart_owner(&harness.store, &ticket);
        assert_eq!(harness.store.generation_recover(&ticket).unwrap().phase, Phase::Stale, "{id}");
        assert_eq!(harness.conversation(), saved, "{id}");
    }
}

// The next send to each of the two conversations.
async fn send_again(harness: &mut Harness, label: &str) {
    harness.faults(Vec::new());
    harness.intent.mode = SendMode::default();
    for conversation in ["conversation", "other"] {
        harness.intent.target.conversation_id = conversation.into();
        harness.intent.target.expected_revision = harness.store.revision().unwrap();
        let ticket = service::reserve_ollama(&mut harness.store, &harness.intent).unwrap_or_else(|error| panic!("{label}, {conversation}: {error:?}"));
        let prepared = harness.prepare(&ticket).await;
        assert!(matches!(prepared, Ok(ReadyPreparation::Ready(_))), "{label}, {conversation}: {prepared:?}");
    }
}

// The rows of a send without another writer, once that writer changed the text of the first message.
fn edited(rows: &Value) -> Value {
    let mut rows = rows.clone();
    for row in rows.as_array_mut().unwrap() { if row["chatId"] == "message-a" { row["data"] = json!("Edited elsewhere."); } }
    rows
}

fn edited_elsewhere() -> Vec<Option<Fault>> {
    vec![Some(Fault::Before(Box::new(|store| {
        let chat = store.read_conversation("character", "conversation", None).unwrap().unwrap().value;
        // The script can have cut it already.
        if chat["message"][0]["chatId"] == "message-a" { edit_first_message(store, "Edited elsewhere."); }
    })))]
}

const REMOVED: [&str; 7] = ["cut-reply", "cut-everything", "continue-cut-reply", "stream-cut-reply", "lua-remove-reply",
    "lua-full-chat-drops-reply", "listen-choices-second-removes-reply"];

// Another writer's edit at any point of the send leaves its end as it is without that writer, and no later send waits for it.
#[tokio::test]
async fn a_reply_that_is_gone_ends_the_send_the_same_beside_another_writer() {
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let mut cases: Vec<_> = REMOVED.iter().map(|id| (*id, recorded(id).0)).collect();
    let mut silent = recorded("append-user").0;
    silent["replies"] = json!([{"multiline":[]}]);
    cases.push(("no-answer", silent));
    // A replaced list holds the fields that a paged read leaves out of its rows.
    let mut paged = recorded("lua-full-chat-drops-reply").0;
    paged["paged"] = json!(true);
    cases.push(("lua-full-chat-drops-reply", paged));
    for (id, mut case) in cases {
        case["second"] = json!(true);
        let sent = Moved { case, replied: Value::Null, moved: Value::Null };
        let (alone, ticket, execution) = sent.run(|_, _| Vec::new()).await;
        let (rows, output) = (sent.rows(&alone), alone.evidence(&ticket).output);
        let end = (phase(&execution), format!("{:?}", execution.diagnostic));
        assert_eq!(end.0 == Phase::Stale, id != "no-answer", "{id}: {end:?}");
        for segment in 0.. {
            let label = format!("{id}, paged {}, edited before segment {segment}", sent.case["paged"]);
            let (mut harness, ticket, execution) = sent.run(|_, _|
                at(segment, edited_elsewhere())).await;
            if harness.access.faults.lock().unwrap().front().is_some() { assert!(segment > 2, "{label}"); break; }
            assert_eq!((phase(&execution), format!("{:?}", execution.diagnostic)), end, "{label}");
            // The edit can also come after the last write of the send.
            let expected = edited(&rows);
            assert_eq!(sent.rows(&harness), expected, "{label}");
            let evidence = harness.evidence(&ticket);
            assert_eq!((std::mem::discriminant(&evidence.output), evidence.status.pending_commit), (std::mem::discriminant(&output), false), "{label}");
            assert!(harness.store.generation_active().unwrap().is_empty(), "{label}");
            send_again(&mut harness, &label).await;
            assert_eq!(sent.rows(&harness), expected, "{label}");
        }
    }
}

// A button's message comes before the reply that the output trigger then cuts.
#[tokio::test]
async fn a_cut_reply_after_a_pressed_button_ends_the_send() {
    for (label, change) in [
        ("trigger", json!({"effects":[{"type":"v2CutChat","start":"0","startType":"value","end":"4","endType":"value","indent":0}]})),
        ("script", json!({"effects":null,"lua":"onOutput = async(function(id)\nremoveChat(id, -1)\nend)"})),
        ("streamed", json!({"effects":[{"type":"v2CutChat","start":"0","startType":"value","end":"4","endType":"value","indent":0}],
            "replies":[{"stream":["Synthetic ","reply."]}]})),
    ] {
        let (mut case, mut expected) = recorded("pressed-append");
        case.as_object_mut().unwrap().extend(change.as_object().unwrap().clone());
        case["second"] = json!(true);
        expected["messages"].as_array_mut().unwrap().pop();
        expected["returned"] = json!(false);
        for name in ["$rows", "$seen"] { expected["scriptstate"].as_object_mut().unwrap().remove(name); }
        let (mut harness, _, _) = replay_case(label, &case, &expected, Read::Complete).await;
        assert!(harness.store.generation_active().unwrap().is_empty(), "{label}");
        send_again(&mut harness, label).await;
    }
}

// The process ends after a commit of the send, and before it reads the receipt.
#[tokio::test]
async fn a_send_beside_another_writer_settles_after_a_restart_when_its_reply_is_gone() {
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    for id in ["cut-reply", "continue-cut-reply", "lua-remove-reply", "stream-cut-reply"] {
        let (mut case, expected) = recorded(id);
        case["second"] = json!(true);
        let sent = Moved { moved: edited(&expected["messages"]), replied: Value::Null, case };
        let mut removed = 0;
        for commit in 0.. {
            let label = format!("{id}, receipt {commit} lost");
            let server = serve(tape(&sent.case)).await;
            let mut harness = case_harness(&server.origin, &sent.case);
            let ready = ready(&mut harness, &server).await;
            let ticket = ready.ticket().clone();
            let mut faults = at(1, edited_elsewhere());
            faults.push(Some(Fault::EndAtCommit(commit)));
            harness.faults(faults);
            let mut limits = OwnerLimits::production();
            // No periodic save of a slow stream adds a commit to one attempt only.
            limits.stream_checkpoint_interval = std::time::Duration::from_secs(120);
            let _ = finish(harness.execute_with(ready, limits)).await;
            // The send has no more commits.
            if matches!(harness.access.faults.lock().unwrap().front(), Some(Some(Fault::EndAtCommit(_)))) { break; }
            restart_owner(&harness.store, &ticket);
            let recovered = harness.store.generation_recover(&ticket).unwrap_or_else(|error| panic!("{label}: {error:?}"));
            assert!(recovered.phase.terminal() && !recovered.pending_commit, "{label}: {recovered:?}");
            assert_eq!(harness.store.generation_recover(&ticket).unwrap(), recovered, "{label}");
            let rows = sent.rows(&harness);
            if recovered.checkpoint.0 != 0 && rows == sent.moved {
                assert_eq!(recovered.phase, Phase::Stale, "{label}");
                removed += 1;
            }
            assert_eq!(rows[0]["data"], "Edited elsewhere.", "{label}");
            send_again(&mut harness, &label).await;
        }
        assert!(removed > 0, "{id}");
    }
}

// The scripts of a send that reads only the newest messages count the older ones, and never change them.
#[tokio::test]
async fn edits_after_a_reply_keep_the_messages_before_the_history_window() {
    for (id, shifted) in [
        ("append-user", &[][..]),
        ("append-then-cut", &[(r#""start":"2""#, r#""start":"4""#), (r#""end":"5""#, r#""end":"7""#)]),
        ("stream-append-cut", &[(r#""start":"1""#, r#""start":"3""#), (r#""end":"5""#, r#""end":"7""#)]),
        ("continue-cut-before", &[(r#""start":"2""#, r#""start":"4""#), (r#""end":"4""#, r#""end":"6""#)]),
        ("lua-insert-before", &[("insertChat(id, 1,", "insertChat(id, 3,"), ("setChat(id, 0,", "setChat(id, 2,")]),
        ("lua-reorder", &[]),
        ("lua-full-chat-edit", &[]),
        ("listen-add", &[]),
        ("listen-cut", &[("cutChat(id, 1, 3)", "cutChat(id, 3, 5)")]),
        ("listen-choices-second-cut", &[("cutChat(id, 1, 9)", "cutChat(id, 3, 11)")]),
        ("listen-continue-insert", &[("insertChat(id, 0,", "insertChat(id, 2,")]),
        ("listen-stream-cut", &[("cutChat(id, 1, 9)", "cutChat(id, 3, 11)")]),
        ("output-reroll-char-user", &[]),
        ("output-reroll-before", &[("insertChat(id, 3,", "insertChat(id, 5,")]),
        ("output-reroll-listener", &[]),
    ] {
        let (case, mut expected) = recorded(id);
        let mut source = case.to_string();
        for (from, to) in shifted {
            assert!(source.contains(from), "{id}: {from}");
            source = source.replace(from, to);
        }
        let mut case: Value = serde_json::from_str(&source).unwrap();
        let older = [json!({"role":"user","data":"Older question.","chatId":"older-a"}), json!({"role":"char","data":"Older answer.","chatId":"older-b"})];
        for messages in [&mut case["messages"], &mut expected["messages"]] {
            let messages = messages.as_array_mut().unwrap();
            for row in messages.iter_mut().filter(|row| row["chatId"] == "message-a") { row["disabled"] = json!("allBefore"); }
            messages.splice(..0, older.clone());
        }
        replay_case(id, &case, &expected, Read::Window(older.len())).await;
    }
}

// The messages an earlier choice moved are stored while the listener of a later one waits for a dialog.
#[tokio::test]
async fn a_waiting_output_listener_keeps_the_messages_an_earlier_choice_moved() {
    use crate::native_generation::host_port::HostPort;
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let (mut case, expected) = recorded("listen-choices-add");
    case["lua"] = json!(case["lua"].as_str().unwrap().replace("return value ..",
        "if value == 'Second choice.' then alertInput(id, value):await() end\nreturn value .."));
    let mut waiting = expected["messages"].as_array().unwrap()[..5].to_vec();
    // The choice the listener has not finished is kept as the provider sent it.
    waiting[4]["variants"] = json!([[{"role":"char","data":"First choice. Heard."}], [{"role":"char","data":"Second choice."}]]);
    for answered in [true, false] {
        let server = serve(tape(&case)).await;
        let mut harness = case_harness(&server.origin, &case);
        harness.intent.host.as_mut().unwrap().page_calls = true;
        let mut ready = ready(&mut harness, &server).await;
        let ticket = ready.ticket().clone();
        let port = Arc::<HostPort>::default();
        ready.attach_host_port(|| Some(port.clone()));
        let task = harness.execute(ready);
        let consumer = uuid::Uuid::new_v4();
        let id = plugin_editoutput::open_choice_dialog(&port, consumer, "Second choice.").await;
        assert_eq!(stored(&harness, &case)["messages"], json!(waiting));
        if !answered { harness.faults(ends()); }
        assert!(plugin_editoutput::answer(&port, consumer, id, r#"{"ok":true,"value":""}"#).await.is_none());
        let execution = finish(task).await;
        if answered {
            assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
            assert_eq!(stored(&harness, &case)["messages"], expected["messages"]);
        } else {
            restart_owner(&harness.store, &ticket);
            let recovered = harness.store.generation_recover(&ticket).unwrap();
            assert_eq!(harness.store.generation_recover(&ticket).unwrap(), recovered);
            assert_eq!(stored(&harness, &case)["messages"], json!(waiting));
        }
        assert_eq!(server.requests().len(), 1);
    }
}

// The stored forms of a send whose output trigger or listener moves messages after the reply is stored.
struct Moved { case: Value, replied: Value, moved: Value }

impl Moved {
    fn new(id: &str) -> Self {
        let (case, expected) = recorded(id);
        let mut replied = case["messages"].as_array().unwrap().clone();
        replied.push(expected["messages"].as_array().unwrap().iter().find(|row| row["reply"] == true).unwrap().clone());
        Self { replied: json!(replied), moved: expected["messages"].clone(), case }
    }

    async fn run(&self, faults: impl FnOnce(&Harness, &Ticket) -> Vec<Option<Fault>>) -> (Harness, Ticket, OwnerExecution) {
        let server = serve(tape(&self.case)).await;
        let mut harness = case_harness(&server.origin, &self.case);
        let ready = ready(&mut harness, &server).await;
        let ticket = ready.ticket().clone();
        harness.faults(faults(&harness, &ticket));
        let execution = finish(harness.execute(ready)).await;
        assert_eq!(server.requests().len(), 1);
        (harness, ticket, execution)
    }

    fn rows(&self, harness: &Harness) -> Value { stored(harness, &self.case)["messages"].clone() }

    // The store segments that write the reply and then the edits of its trigger.
    async fn writes(&self) -> (usize, usize) {
        let (mut reply, mut edits) = (None, None);
        for ended in 2..16 {
            let (mut harness, ticket, _) = self.run(|_, _| at(ended, ends())).await;
            restart_owner(&harness.store, &ticket);
            for _ in 0..2 {
                harness.store.generation_recover(&ticket).unwrap();
                let rows = self.rows(&harness);
                if rows == self.moved { edits.get_or_insert(ended - 1); }
                else if rows == self.replied { reply.get_or_insert(ended - 1); }
                else { assert_eq!((rows, reply), (self.case["messages"].clone(), None), "{ended}"); }
            }
            if edits.is_some() { break; }
        }
        (reply.expect("the reply was never stored alone"), edits.expect("the edits were never stored"))
    }
}

fn at(segment: usize, faults: Vec<Option<Fault>>) -> Vec<Option<Fault>> {
    (0..segment).map(|_| None).chain(faults).collect()
}

// Nothing of the process reaches the store any more.
fn ends() -> Vec<Option<Fault>> { (0..32).map(|_| Some(Fault::Unavailable)).collect() }

#[tokio::test]
async fn a_reply_outlives_a_process_that_ends_before_the_edits_after_it() {
    // A trigger that cuts the first two messages and adds one after the reply, and a listener that adds one before it.
    for id in ["append-then-cut", "listen-add"] {
        let sent = Moved::new(id);
        let (reply, edits) = sent.writes().await;
        assert!(reply < edits, "{id}");
        for (segment, rows) in [(reply, &sent.replied), (edits, &sent.moved)] {
            // The write lands, but the process ends before it reads the receipt.
            let (mut harness, ticket, _) = sent.run(|_, _| at(segment, std::iter::once(Some(Fault::LoseReply)).chain(ends()).collect())).await;
            let mut reopened = PersistentStore::open(harness.directory.path()).unwrap();
            restart_owner(&reopened, &ticket);
            let recovered = reopened.generation_recover(&ticket).unwrap();
            assert_eq!((&sent.rows(&harness), recovered.pending_commit), (rows, false), "{id}");
            let revision = reopened.revision().unwrap();
            assert_eq!(reopened.generation_recover(&ticket).unwrap(), recovered);
            assert_eq!(service::resolve_owner(&mut harness.store, &ticket).unwrap(), recovered);
            assert_eq!(harness.store.revision().unwrap(), revision, "{id}: nothing is written twice");
        }
    }
}

#[tokio::test]
async fn the_edits_of_an_output_trigger_follow_a_change_before_them() {
    let sent = Moved::new("append-then-cut");
    let (_, edits) = sent.writes().await;
    for race in [true, false] {
        let (harness, ticket, execution) = sent.run(|harness, _| {
            let mut other = harness.store.open_native_job_store().unwrap();
            at(edits, vec![Some(if race { Fault::Race(Box::new(move || edit_first_message(&mut other, "Edited in the race."))) }
                else { Fault::Before(Box::new(|store| edit_first_message(store, "Edited in the race."))) })])
        }).await;
        // The trigger cuts the message that changed.
        assert_eq!((phase(&execution), sent.rows(&harness)), (Phase::Completed, sent.moved.clone()), "{:?}", execution.diagnostic);
        assert!(matches!(harness.evidence(&ticket).output, OutputState::Committed(_)));
    }
    // A write outside the conversation leaves the positions valid.
    let (harness, _, execution) = sent.run(|harness, _| {
        let mut other = harness.store.open_native_job_store().unwrap();
        at(edits, vec![Some(Fault::Race(Box::new(move || {
            other.commit(&WorkingSetCommit { expected_revision: other.revision().unwrap(),
                root_mutations: Some(vec![RootMutation::Set { key: "language".into(), value: json!("ko") }]), ..Default::default() }).unwrap();
        })))])
    }).await;
    assert_eq!((phase(&execution), sent.rows(&harness)), (Phase::Completed, sent.moved.clone()), "{:?}", execution.diagnostic);
    // Stop drops the edits, as it drops the variables of the same run, and keeps the reply.
    let (harness, ticket, execution) = sent.run(|_, ticket| {
        let ticket = ticket.clone();
        at(edits, vec![Some(Fault::Before(Box::new(move |store| { service::cancel_generation(store, &ticket).unwrap(); })))])
    }).await;
    assert_eq!((phase(&execution), sent.rows(&harness)), (Phase::Cancelled, sent.replied.clone()), "{:?}", execution.diagnostic);
    assert!(matches!(harness.evidence(&ticket).output, OutputState::Committed(_)));
}

// `setFullChat` gives a message without an ID one. Beside another writer it cannot be found again.
#[tokio::test]
async fn a_replaced_list_stores_a_message_without_an_id_once_beside_another_writer() {
    let (mut case, _) = recorded("lua-full-chat-edit");
    case["messages"][1] = json!({"role":"char","data":"First answer.","chatId":"","disabled":true});
    case["lua"] = json!("onOutput = async(function(id)\nlocal chat = getFullChat(id) chat[1].data = 'Edited.' table.insert(chat, 2, { role = 'user', data = 'New row.' }) setFullChat(id, chat)\nend)");
    let mut replied = case["messages"].as_array().unwrap().clone();
    replied.push(json!({"reply":true,"role":"char","data":"Synthetic reply."}));
    let mut moved = replied.clone();
    moved[0]["data"] = json!("Edited.");
    moved[1] = json!({"role":"char","data":"First answer.","chatId":"new"});
    moved.insert(1, json!({"role":"user","data":"New row.","chatId":"new"}));
    let sent = Moved { case, replied: json!(replied), moved: json!(moved) };
    let (_, edits) = sent.writes().await;
    let mut other = sent.case["messages"][2].clone();
    other["data"] = json!("Edited elsewhere.");
    moved[2] = sent.case["messages"][1].clone();
    moved[3] = other;
    let (harness, _, execution) = sent.run(|_, _| at(edits, vec![Some(Fault::Before(Box::new(|store| {
        let mut other = store.read_conversation("character", "conversation", None).unwrap().unwrap().value["message"][2].clone();
        other["data"] = json!("Edited elsewhere.");
        store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(), conversations: Some(vec![ConversationMutation::ReplaceRange {
            character_id: "character".into(), conversation_id: "conversation".into(), start: 2, delete_count: 1, messages: vec![other],
            conversation: None, configured_index: None, patch: None }]), ..Default::default() }).unwrap();
    })))])).await;
    assert_eq!((phase(&execution), sent.rows(&harness)), (Phase::Completed, json!(moved)), "{:?}", execution.diagnostic);
}

#[tokio::test]
async fn a_rerolled_reply_keeps_its_variants_when_its_output_trigger_moves_messages() {
    let original = json!({"role":"char","data":"Original.","chatId":"original"});
    let (mut case, _) = recorded("append-then-cut");
    case["messages"][2]["chatId"] = json!("anchor");
    case["conversation"] = json!({"rerollRecovery":{"attemptId":"synthetic-reroll","phase":"generating","startIndex":3,"anchorId":"anchor",
        "original":[original],"responseCount":1,"outputs":{}}});
    let server = serve(tape(&case)).await;
    let mut harness = case_harness(&server.origin, &case);
    let ticket = harness.reserve();
    harness.store.generation_bind_reroll(&ticket, "live").unwrap();
    let ready = harness.ready_for(&ticket, RegistryLimits::PRODUCTION).await;
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
    let chat = harness.conversation();
    let rows = chat["message"].as_array().unwrap().clone();
    assert_eq!(rows.iter().map(|row| &row["data"]).collect::<Vec<_>>(), ["Second question.", "Synthetic reply.", "Appended question."]);
    let id = rows[1]["chatId"].as_str().unwrap();
    assert_eq!((&chat["rerollRecovery"]["startIndex"], &chat["rerollRecovery"]["outputs"][id]), (&json!(1), &rows[1]));
    let finished = harness.store.generation_finish_reroll(&ticket, generation::RerollAction::Commit, "live").unwrap();
    assert!(matches!(finished, generation::RerollDisposition::Projected(_)), "{finished:?}");
    let finished = harness.messages();
    assert_eq!(finished.len(), 3);
    assert_eq!((&finished[0], &finished[2]), (&rows[0], &rows[2]));
    let candidates = finished[1]["responseVariants"]["candidates"].as_array().unwrap();
    assert_eq!(candidates.iter().map(|candidate| &candidate["messages"][0]["data"]).collect::<Vec<_>>(), ["Original.", "Synthetic reply."]);
}

#[tokio::test]
async fn a_rerolled_reply_takes_the_messages_of_its_send_into_its_candidate() {
    let failed = failing(&["output-reroll-char", "output-reroll-user", "output-reroll-char-user", "output-reroll-user-char", "output-reroll-remark",
        "output-reroll-edited", "output-reroll-cut", "output-reroll-char-wait", "output-reroll-stream", "output-reroll-choices", "output-reroll-chosen",
        "output-reroll-before", "output-reroll-listener", "output-reroll-listener-before", "output-reroll-listener-front", "output-reroll-listener-stream",
        "output-reroll-listener-choices", "output-reroll-begun-moved", "output-reroll-continue", "output-reroll-continue-twice",
        "output-reroll-begun-continue", "output-reroll-begun-continue-request", "output-reroll-begun-continue-stream"], |id, expected| {
        // The question stays before the candidate. TypeScript takes it in, and the next reroll asks without it.
        if id == "output-reroll-begun-moved" {
            let candidate = expected["messages"].as_array_mut().unwrap().last_mut().unwrap()["variants"][1].as_array_mut().unwrap();
            assert_eq!(candidate.remove(0)["data"], "Second question.");
        }
    }).await;
    assert!(failed.is_empty(), "{failed:?}");
}

// A button adds its message between two of the trigger, which then writes on it. The page that asked for the candidate can be gone when the send ends.
#[tokio::test]
async fn a_rerolled_reply_leaves_the_messages_of_others_behind_its_candidate() {
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let id = "output-reroll-char-wait";
    let (mut case, _) = recorded(id);
    case["effects"] = Value::Null;
    case["lua"] = json!("onOutput = async(function(id)
    addChat(id, 'char', 'Said.') setChatVar(id, 'waiting', 'yes')
    for i = 1, 100 do
        sleep(id, 50):await()
        if getChatVar(id, 'picked') == 'yes' then
            for index, row in ipairs(getFullChat(id)) do
                if row.data == 'Added by a button.' then setChat(id, index - 1, 'Added by a button, read.') end
            end
            addChat(id, 'char', 'Said later.') break
        end
    end
end)");
    case["pressed"] = json!([{"type":"v2Impersonate","role":"char","value":"Added by a button.","valueType":"value","indent":0},
        {"type":"v2SetVar","var":"picked","operator":"=","value":"yes","valueType":"value","indent":0}]);
    let case = begin_reroll(&case);
    for gone in [false, true] {
        let server = serve(tape(&case)).await;
        let mut harness = case_harness(&server.origin, &case);
        let ready = ready(&mut harness, &server).await;
        let ticket = ready.ticket().clone();
        let task = harness.execute(ready);
        change_during_wait(id, &case, &mut harness.store, || task.is_finished()).await;
        let execution = finish(task).await;
        assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
        let texts = |rows: &Value| rows.as_array().unwrap().iter().map(|row| row["data"].clone()).collect::<Vec<_>>();
        assert_eq!(texts(&json!(harness.messages()))[3..], ["Synthetic reply.", "Added by a button, read.", "Said.", "Said later."]);
        let mut store = PersistentStore::open(harness.directory.path()).unwrap();
        let finished = if gone { store.generation_finish_reroll(&ticket, generation::RerollAction::Recover, "replacement") }
            else { store.generation_finish_reroll(&ticket, generation::RerollAction::Commit, "live") }.unwrap();
        assert!(matches!(finished, generation::RerollDisposition::Projected(_)), "{gone}: {finished:?}");
        let rows = &stored(&harness, &case)["messages"];
        assert_eq!(texts(rows)[3..], ["Synthetic reply.", "Said.", "Said later.", "Added by a button, read."], "{gone}");
        assert_eq!(rows[5]["variants"].as_array().unwrap().iter().map(&texts).collect::<Vec<_>>(),
            [vec!["Original."], vec!["Synthetic reply.", "Said.", "Said later."]], "{gone}");
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Ending { Stop, Ends, LostReceipt }

fn add_theirs(store: &mut PersistentStore) {
    let chat = store.read_conversation("character", "conversation", None).unwrap().unwrap().value;
    store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(), conversations: Some(vec![ConversationMutation::ReplaceRange {
        character_id: "character".into(), conversation_id: "conversation".into(), start: chat["message"].as_array().unwrap().len() as i64, delete_count: 0,
        messages: vec![json!({"role":"user","data":"Theirs.","chatId":"theirs"})], conversation: None, configured_index: None, patch: None }]),
        ..Default::default() }).unwrap();
}

// Sends the case with its automatic Continues, until only `after` of the faults are left. Also tells which segment ended each request.
async fn send_until(case: &Value, after: usize, faults: impl FnOnce(&Arc<Mutex<Option<Ticket>>>) -> Vec<Option<Fault>>) -> (Harness, Ticket, bool, Vec<usize>) {
    use crate::native_generation::operation::FollowUp;
    let mut replies = tape(case);
    // The first text of a stream reads the store before it shows. A text that arrives together with the last one never does.
    let mut rests: VecDeque<_> = replies.iter_mut().map(|reply| match reply {
        Reply::Stream(steps) => Some(steps[1].1.insert(Arc::default()).clone()),
        _ => None,
    }).collect();
    let server = serve(replies).await;
    let mut harness = case_harness(&server.origin, case);
    let sending = Arc::new(Mutex::new(None));
    let faults = faults(&sending);
    let given = faults.len();
    harness.faults(faults);
    let left = |harness: &Harness| harness.access.faults.lock().unwrap().len();
    let (mut ticket, mut answered) = (harness.reserve(), Vec::new());
    loop {
        *sending.lock().unwrap() = Some(ticket.clone());
        harness.store.generation_bind_reroll(&ticket, "live").unwrap();
        let Ok(ReadyPreparation::Ready(ready)) = harness.prepare(&ticket).await else { break };
        let mut limits = OwnerLimits::production();
        // No periodic save of a slow stream adds a segment to one attempt only.
        limits.stream_checkpoint_interval = std::time::Duration::from_secs(120);
        let task = harness.execute_with(ready, limits);
        if let Some(rest) = rests.pop_front().flatten() {
            let scope = owner::scope(&harness.store).unwrap();
            while !task.is_finished() {
                if let Some(live) = owner::stream_output(&scope, &ticket) { live.wait_for_publication(0).await; break; }
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
            rest.notify_one();
        }
        let execution = finish(task).await;
        answered.push(given - left(&harness) - 1);
        let follow_up = execution.result.as_ref().ok().and_then(|status| status.follow_up.clone());
        let Some(FollowUp::Continue { used_continue_tokens, .. }) = follow_up.filter(|_| left(&harness) > after) else { break };
        harness.intent.mode = SendMode::Continue { used_continue_tokens };
        harness.intent.target.expected_revision = harness.store.revision().unwrap();
        ticket = service::reserve_ollama_with_route(&mut harness.store, &harness.intent, Some(&ticket)).unwrap().0;
    }
    let ended = left(&harness) <= after;
    (harness, ticket, ended, answered)
}

// Where the send stored something and where a reply ended, somebody stops it or the process ends, also before it read the receipt.
#[tokio::test]
async fn a_send_that_goes_on_by_itself_takes_back_only_its_replies_after_a_stop_or_a_restart() {
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let text = |row: &Value| row["data"].as_str().unwrap().to_owned();
    let is_reply = |row: &Value| "Unfinished reply and its end.".starts_with(&text(row));
    // The start trigger of the second request leaves the question last, and the reply goes on from that.
    let moved = "onStart = async(function(id)
    if getChatVar(id, 'begun') == 'yes' then local chat = getFullChat(id) table.insert(chat, 1, table.remove(chat)) setFullChat(id, chat) end
    setChatVar(id, 'begun', 'yes')
end)";
    for (id, lua) in [("output-reroll-begun-continue-stream", None), ("output-reroll-begun-continue", Some(moved)), ("output-reroll-continue", None),
        ("auto-continue-started", None)] {
        let (mut case, _) = recorded(id);
        if let Some(lua) = lua { (case["start"], case["lua"]) = (Value::Null, json!(lua)); }
        let rerolls = case["reroll"] == true;
        if rerolls { case = begin_reroll(&case); }
        let revisions = Arc::new(Mutex::new(Vec::new()));
        let (sent, _, _, answered) = send_until(&case, 0, |_| (0..200).map(|_| {
            let revisions = revisions.clone();
            Some(Fault::After(Box::new(move |store| revisions.lock().unwrap().push(store.revision().unwrap()))))
        }).collect()).await;
        let stored: Vec<_> = revisions.lock().unwrap().windows(2).enumerate().filter(|(_, pair)| pair[0] != pair[1]).map(|(at, _)| at + 1).collect();
        assert!(answered.len() == 2 && stored.len() > 3 && sent.messages().iter().any(|row| text(row).ends_with(" and its end.")), "{id}: {answered:?}, {stored:?}");
        for ending in [Ending::Stop, Ending::Ends, Ending::LostReceipt] {
            let steps = stored.iter().chain(answered.iter().filter(|_| ending != Ending::LostReceipt));
            for (nth, step) in steps.copied().enumerate() {
                let beside = (nth + ending as usize) % 2 == 1;
                let label = format!("{id}, moved {}, {ending:?} at {step} of {stored:?}, beside another writer {beside}", lua.is_some());
                let seen = Arc::new(Mutex::new(Vec::new()));
                let slot = seen.clone();
                let after = if ending == Ending::Stop { 0 } else { ends().len() };
                let (mut harness, ticket, ended, _) = send_until(&case, after, |sending| {
                    let sending = sending.clone();
                    let mut faults = vec![match ending {
                        Ending::Stop => Some(Fault::After(Box::new(move |store| {
                            if beside { add_theirs(store); }
                            let chat = store.read_conversation("character", "conversation", None).unwrap().unwrap().value;
                            *slot.lock().unwrap() = chat["message"].as_array().unwrap().clone();
                            let ticket = sending.lock().unwrap().clone().unwrap();
                            service::cancel_generation_for(store, &ticket, generation::CancelReason::User).unwrap();
                        }))),
                        Ending::Ends => None,
                        Ending::LostReceipt => Some(Fault::LoseReply),
                    }];
                    if ending != Ending::Stop { faults.extend(ends()); }
                    at(step, faults)
                }).await;
                // A streamed reply can be stored in other segments this time.
                if harness.access.store.is_poisoned() { continue; }
                assert!(ended, "{label}");
                if ending != Ending::Stop {
                    restart_owner(&harness.store, &ticket);
                    if beside { add_theirs(&mut harness.store); }
                    *seen.lock().unwrap() = harness.messages();
                    harness.store.generation_recover(&ticket).unwrap_or_else(|error| panic!("{label}: {error:?}"));
                }
                let status = harness.store.generation_status(&ticket).unwrap();
                assert!(status.phase.terminal() && !status.pending_commit, "{label}: {status:?}");
                let chat = harness.conversation();
                if rerolls {
                    // The page takes back what the record holds, unless the reroll became a candidate.
                    let outputs = chat["rerollRecovery"]["outputs"].as_object().unwrap();
                    assert!(outputs.values().all(is_reply), "{label}: {outputs:?}");
                    let (action, document) = if ending == Ending::Stop { (generation::RerollAction::Release, "live") } else { (generation::RerollAction::Recover, "replacement") };
                    harness.store.generation_finish_reroll(&ticket, action, document).unwrap_or_else(|error| panic!("{label}: {error:?}"));
                }
                let mut rows: Vec<_> = harness.messages().iter().map(text).collect();
                for row in seen.lock().unwrap().iter().filter(|row| !rerolls || !is_reply(row)).map(text) {
                    let kept = rows.iter().position(|kept| *kept == row).or_else(|| rows.iter().position(|kept| kept.starts_with(&row)));
                    rows.remove(kept.unwrap_or_else(|| panic!("{label}: {row} is gone from {rows:?}")));
                }
            }
        }
    }
}
