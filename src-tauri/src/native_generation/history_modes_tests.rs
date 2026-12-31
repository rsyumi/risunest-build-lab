//! Long histories, request budgets and send modes.
use super::{
    buffered_oracle, buffered_oracle_database, finish, journal, phase, serve, service, setup_database, Harness, PersistentStore, Phase,
    ReadyPreparation, RegistryLimits, Reply, Ticket,
};
use crate::{
    native_generation::{inputs::{HistoryWindowRequest, PreparationError, SendMode}, operation::FollowUp},
    persistent_store::{generation::{test_rows::{add_unread, read_bytes}, RowReads, ROW_READS}, ConversationMutation, WorkingSetCommit},
};
use serde_json::{json, Value};
use std::{process::Command, sync::Arc};
use tokio::sync::Notify;

const RESTART_ROOT: &str = "RISUNEST_REROLL_RECORD_RESTART_ROOT";
const RESTART_TICKET: &str = "RISUNEST_REROLL_RECORD_RESTART_TICKET";

fn reroll_records() -> (Value, Value) {
    buffered_oracle(
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/reroll-record.cases.json"),
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/reroll-record.expected.json"),
    )
}

fn oracle_harness(origin: &str, first: &Value, result: &Value, mode: &Value) -> Harness {
    let mut database = buffered_oracle_database(first, result, origin);
    let url = json!(format!("{origin}/v1/chat/completions"));
    database["botPresets"][0]["forceReplaceUrl"] = url.clone();
    database["forceReplaceUrl"] = url;
    let mut harness = setup_database(database);
    if mode == "continue" { harness.intent.mode = SendMode::Continue { used_continue_tokens: 0 }; }
    harness
}

/// Names each generated row by its order of appearance, as the capture does.
fn name(known: &mut Vec<String>, given: usize, id: &str) -> String {
    let index = known.iter().position(|name| name == id).unwrap_or_else(|| { known.push(id.into()); known.len() - 1 });
    if index < given { id.into() } else { format!("{{reply-{}}}", index - given + 1) }
}

/// Sends each recorded round, compares its request, and hands over what it stored.
async fn replay(id: &str, first: &Value, result: &Value, requests: &[Value], mode: &Value, paged: bool, mut check: impl FnMut(usize, &Value)) {
    let server = serve(requests.iter().map(|request| Reply::Respond {
        status: "200 OK", body: serde_json::to_vec(&request["reply"]).unwrap(),
    }).collect()).await;
    let mut harness = oracle_harness(&server.origin, first, result, mode);
    if paged { harness.page_history(); }
    let recorded = &result["database"]["character"]["chats"][0];
    assert_eq!((&harness.conversation()["message"], harness.conversation().get("rerollRecovery")),
        (&recorded["message"], recorded.get("rerollRecovery")), "{id}");
    let mut parent: Option<Ticket> = None;
    for (index, request) in requests.iter().enumerate() {
        harness.intent.target.expected_revision = harness.store.revision().unwrap();
        let reserved = service::reserve_ollama_with_route(&mut harness.store, &harness.intent, parent.as_ref());
        let (ticket, ..) = reserved.unwrap_or_else(|error| panic!("{id} round {index}: admission failed: {error:?}"));
        let ready = harness.ready_for(&ticket, RegistryLimits::PRODUCTION).await;
        let execution = finish(harness.execute(ready)).await;
        assert_eq!(phase(&execution), Phase::Completed, "{id} round {index}: {execution:?}");
        let sent = server.requests();
        assert_eq!(sent.len(), index + 1, "{id}");
        assert_eq!(std::str::from_utf8(&sent[index].body).unwrap(), request["body"].as_str().unwrap(), "{id} round {index}");

        let mut reopened = harness.store.open_native_job_store().unwrap();
        check(index, &reopened.read_conversation("character", "conversation", None).unwrap().unwrap().value);
        let status = service::resolve_owner(&mut reopened, &ticket).unwrap();
        assert_eq!(status.follow_up.is_some(), index + 1 < requests.len(), "{id} round {index}");
        if let Some(FollowUp::Continue { used_continue_tokens, .. }) = status.follow_up {
            harness.intent.mode = SendMode::Continue { used_continue_tokens };
            parent = Some(ticket);
        }
    }
}

#[tokio::test]
async fn sends_over_a_reroll_record_match_the_typescript_oracle() {
    let (definitions, oracle) = reroll_records();
    let first = &oracle["cases"][0]["result"];
    // TypeScript tracks these replies in a record that names no usable attempt. Native leaves such a record alone.
    let kept = ["send-no-response-count", "send-no-response-count-auto", "continue-no-response-count", "send-long-attempt",
        "continue-no-output"];
    let mut seen = Vec::new();
    for (definition, record) in definitions["cases"].as_array().unwrap().iter().zip(oracle["cases"].as_array().unwrap()) {
        let id = record["id"].as_str().unwrap();
        assert_eq!(definition["id"], id);
        seen.push(id);
        let result = &record["result"];
        let (requests, rounds) = (result["requests"].as_array().unwrap(), result["rounds"].as_array().unwrap());
        assert_eq!(requests.len(), rounds.len(), "{id}");
        let mut known: Vec<String> = definition["messages"].as_array().unwrap().iter()
            .chain(definition["record"]["original"].as_array().unwrap())
            .chain(definition["record"]["outputs"].as_object().unwrap().values())
            .map(|row| row["chatId"].as_str().unwrap().to_owned()).collect();
        let given = known.len();
        // While the reroll runs, its record is there and takes the reply.
        for paged in [false, true] { replay(id, first, result, requests, &definition["mode"], paged, |index, stored| {
            let round = &rounds[index];
            let rows = stored["message"].as_array().unwrap();
            let named: Vec<Value> = rows.iter().map(|row| json!({
                "id": name(&mut known, given, row["chatId"].as_str().unwrap()), "role": row["role"], "data": row["data"],
            })).collect();
            assert_eq!(json!(named), round["rows"], "{id} round {index}");
            let recovery = &stored["rerollRecovery"];
            if round["tracked"] == false || kept.contains(&id) {
                assert_eq!(recovery, &definition["record"], "{id} round {index}");
                if definition["record"]["phase"] != "prepared" {
                    let recovered = round["recoveredUntracked"].as_array().unwrap();
                    let has = |value: &Value| recovered.iter().any(|row| &row["id"] == value);
                    assert!(has(&named.last().unwrap()["id"]), "{id} round {index}: recovery loses the paid reply");
                    assert!(has(&json!("original")), "{id} round {index}: recovery loses the former response");
                }
                return;
            }
            assert_eq!(recovery["startIndex"], round["startIndex"], "{id} round {index}");
            let first = &recovery["firstOutput"];
            assert_eq!(json!({ "id": name(&mut known, given, first["id"].as_str().unwrap()), "offset": first["offset"] }),
                round["firstOutput"], "{id} round {index}");
            // Recovery reads only the outputs that are still rows. TypeScript also keeps the IDs that Continue replaced.
            let outputs: Vec<Value> = rows.iter().zip(&named).filter_map(|(row, named)| recovery["outputs"].get(row["chatId"].as_str().unwrap())
                .map(|output| json!({ "id": named["id"], "data": output["data"] }))).collect();
            let expected: Vec<Value> = named.iter().filter_map(|row| round["outputs"].as_array().unwrap().iter()
                .find(|output| output["id"] == row["id"]).cloned()).collect();
            assert_eq!(outputs, expected, "{id} round {index}");
            assert!(!outputs.is_empty(), "{id} round {index}");
        }).await; known.truncate(given); }

        // After the reroll ended without settling its record, the page settles it before it chooses the route.
        let left = &result["left"];
        let mut settled = result.clone();
        let conversation = settled["database"]["character"]["chats"][0].as_object_mut().unwrap();
        conversation.insert("message".into(), left["settled"].clone());
        conversation.remove("rerollRecovery");
        replay(id, first, &settled, left["requests"].as_array().unwrap(), &definition["mode"], false, |index, stored| {
            assert!(stored.get("rerollRecovery").is_none(), "{id} round {index}");
            let rows: Vec<Value> = stored["message"].as_array().unwrap().iter().map(|row| json!({
                "role": row["role"], "data": row["data"],
                "candidates": row["responseVariants"]["candidates"].as_array().map(|candidates| candidates.iter()
                    .map(|candidate| candidate["messages"].as_array().unwrap().iter().map(|row| row["data"].clone()).collect::<Vec<_>>())
                    .collect::<Vec<_>>()),
            })).collect();
            assert_eq!(json!(rows), left["rounds"][index], "{id} left round {index}");
        }).await;
    }
    assert_eq!(seen, [
        "send-prepared-auto", "continue-prepared", "continue-prepared-auto", "send-unknown-phase", "continue-unknown-phase",
        "send-no-response-count", "send-no-response-count-auto", "continue-no-response-count", "send-long-attempt",
        "continue-tracked-partial", "continue-tracked-partial-auto", "continue-no-output", "continue-edited-partial",
        "send-tracked-partial", "send-edited-partial-auto", "send-lost-first-output-auto", "send-start-past-the-end-auto",
        "send-start-past-the-end-owned-auto",
    ]);
}

#[tokio::test]
async fn a_restart_before_dispatch_leaves_the_reroll_record_and_a_new_continue_is_served() {
    const TEST: &str = "a_restart_before_dispatch_leaves_the_reroll_record_and_a_new_continue_is_served";
    if let Some(root) = std::env::var_os(RESTART_ROOT) {
        let ticket: Ticket = serde_json::from_str(&std::env::var(RESTART_TICKET).unwrap()).unwrap();
        let mut store = PersistentStore::open(std::path::Path::new(&root)).unwrap();
        assert_eq!(service::resolve_owner(&mut store, &ticket).unwrap().phase, Phase::Interrupted);
        return;
    }
    let (definitions, oracle) = reroll_records();
    for id in ["continue-prepared", "continue-tracked-partial"] {
        let cases = oracle["cases"].as_array().unwrap();
        let index = cases.iter().position(|case| case["id"] == id).unwrap();
        let (definition, result) = (&definitions["cases"][index], &cases[index]["result"]);
        let server = serve(vec![Reply::Respond { status: "200 OK", body: serde_json::to_vec(&result["requests"][0]["reply"]).unwrap() }]).await;
        let mut harness = oracle_harness(&server.origin, &cases[0]["result"], result, &definition["mode"]);
        let before = harness.conversation();
        let ticket = service::reserve_ollama(&mut harness.store, &harness.intent).unwrap();
        assert!(matches!(harness.prepare(&ticket).await, Ok(ReadyPreparation::Ready(_))), "{id}");
        let module = module_path!().split_once("::").unwrap().1;
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("{module}::{TEST}"), "--nocapture"])
            .env(RESTART_ROOT, harness.directory.path()).env(RESTART_TICKET, serde_json::to_string(&ticket).unwrap())
            .status().expect("start isolated Rust test process");
        assert!(status.success(), "{id}: restarted process failed: {status}");
        assert!(server.requests().is_empty(), "{id}");
        let stored = harness.conversation();
        assert_eq!((&stored["message"], &stored["rerollRecovery"]), (&before["message"], &before["rerollRecovery"]), "{id}");
        let ready = harness.ready().await;
        assert_eq!(phase(&finish(harness.execute(ready)).await), Phase::Completed, "{id}");
        assert_eq!(harness.messages().last().unwrap()["data"], result["rounds"][0]["rows"][1]["data"], "{id}");
        assert_eq!(server.requests().len(), 1, "{id}");
    }
}

/// The whole conversation, at once and in pages, the window the device setting asks for, and what a send reads of a
/// conversation it cannot hold.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Read { Complete, Paged, Window, PastTheLimit }

/// The rows a send reads end at the newest one, so what a request takes from the older ones is all it can lose.
#[tokio::test]
async fn sends_over_a_long_history_match_the_typescript_oracle() {
    let (definitions, oracle) = buffered_oracle(
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/long-history.cases.json"),
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/long-history.expected.json"),
    );
    let first = &oracle["cases"][0]["result"];
    // A window leaves out an older row that a macro or a lore entry names.
    let window_loses = ["lore-own-depth", "cbs-old-row"];
    let mut windowed = 0;
    for (definition, record) in definitions["cases"].as_array().unwrap().iter().zip(oracle["cases"].as_array().unwrap()) {
        let id = record["id"].as_str().unwrap();
        assert_eq!(definition["id"], id);
        let result = &record["result"];
        let requests = result["requests"].as_array().unwrap();
        for read in [Read::Complete, Read::Paged, Read::Window, Read::PastTheLimit] {
            let window = matches!(read, Read::Window | Read::PastTheLimit);
            let server = serve(requests.iter().map(|request| Reply::Respond {
                status: "200 OK", body: serde_json::to_vec(&request["reply"]).unwrap(),
            }).collect()).await;
            let mut harness = oracle_harness(&server.origin, first, result, &definition["mode"]);
            harness.intent.host = Some(super::output_host(false));
            if read == Read::Paged { harness.page_history(); }
            if read == Read::Window { harness.intent.history_window = Some(HistoryWindowRequest { multiplier: 2.0 }); }
            let mut parent: Option<Ticket> = None;
            for (index, request) in requests.iter().enumerate() {
                harness.intent.target.expected_revision = harness.store.revision().unwrap();
                let reserved = if read == Read::PastTheLimit {
                    let bytes = read_bytes(&harness.messages());
                    harness.store.generation_reserve_ollama_limited(&harness.intent, parent.as_ref(), bytes - 1)
                } else { service::reserve_ollama_with_route(&mut harness.store, &harness.intent, parent.as_ref()) };
                let (ticket, ..) = reserved.unwrap_or_else(|error| panic!("{id} {read:?} round {index}: admission failed: {error:?}"));
                let journal: Value = serde_json::from_str(&journal(&harness.store)).unwrap();
                let preparation = &journal["journal"]["records"][ticket.sequence.0.to_string()]["preparation"];
                let start = &preparation["window"]["start"];
                assert_eq!(start.as_u64().is_some_and(|start| start > 0), window, "{id} round {index}: {start}");
                if read == Read::Paged { assert_eq!(preparation["lua_history"], true, "{id} round {index}"); }
                windowed += usize::from(window);
                let ready = harness.ready_for(&ticket, RegistryLimits::PRODUCTION).await;
                let execution = finish(harness.execute(ready)).await;
                assert_eq!(phase(&execution), Phase::Completed, "{id} {read:?} round {index}: {execution:?}");
                let sent = server.requests();
                assert_eq!(sent.len(), index + 1, "{id} {read:?}");
                let (body, expected) = (std::str::from_utf8(&sent[index].body).unwrap(), request["body"].as_str().unwrap());
                assert_eq!(body == expected, !(window && window_loses.contains(&id)), "{id} {read:?} round {index}:\n{body}\n{expected}");
                let status = service::resolve_owner(&mut harness.store, &ticket).unwrap();
                assert_eq!(status.follow_up.is_some(), index + 1 < requests.len(), "{id} {read:?} round {index}");
                if let Some(FollowUp::Continue { used_continue_tokens, .. }) = status.follow_up {
                    harness.intent.mode = SendMode::Continue { used_continue_tokens };
                    parent = Some(ticket);
                }
            }
            let messages = harness.messages();
            let last = messages.last().unwrap();
            assert_eq!((json!(messages.len()), &last["role"], &last["data"]),
                (result["count"].clone(), &result["last"]["role"], &result["last"]["data"]), "{id} {read:?}");
        }
    }
    assert_eq!(windowed, 28);
}

/// A window that starts after a summary of the greeting sends and stores what the whole conversation does.
#[tokio::test]
async fn a_summary_that_begins_with_the_greeting_gives_the_same_send_from_a_window() {
    let row = |id: &str, role: &str| json!({ "role": role, "data": format!("Message {id}."), "chatId": id });
    let messages = json!([row("first", "user"), row("older", "char"), row("boundary", "user"), row("recent", "char"), row("question", "user")]);
    let summaries = json!([{ "text": "First summary.", "chatMemos": [null, "first"], "isImportant": false },
        { "text": "Second summary.", "chatMemos": ["older", "boundary"], "isImportant": false }]);
    let mut sends = Vec::new();
    for windowed in [false, true] {
        let server = serve(vec![super::reply(r#""A reply.""#, None)]).await;
        let mut harness = super::output_harness(&server.origin, &json!({
            "root": { "hypaV3": true, "supaModelType": "subModel", "hypaV3Settings": { "summarizationModel": "subModel", "memoryTokensRatio": 0.2,
                "recentMemoryRatio": 1, "similarMemoryRatio": 0, "queryChatCount": 1, "preserveOrphanedMemory": false } },
            "preset": { "subModel": "ollama-hosted" }, "character": { "supaMemory": true, "firstMessage": "A greeting." },
            "conversation": { "hypaV3Data": { "summaries": summaries } }, "messages": messages,
        }));
        let ticket = if windowed {
            let bytes = messages.as_array().unwrap()[2..].iter().map(|row| row.to_string().len()).sum();
            harness.store.generation_reserve_ollama_limited(&harness.intent, None, bytes).unwrap().0
        } else { harness.reserve() };
        let journal: Value = serde_json::from_str(&journal(&harness.store)).unwrap();
        let start = &journal["journal"]["records"][ticket.sequence.0.to_string()]["preparation"]["window"]["start"];
        assert_eq!(start.as_u64(), windowed.then_some(2));
        let ready = harness.ready_for(&ticket, RegistryLimits::PRODUCTION).await;
        assert_eq!(phase(&finish(harness.execute(ready)).await), Phase::Completed);
        let body: Value = serde_json::from_slice(&server.requests()[0].body).unwrap();
        let stored = harness.conversation();
        assert_eq!((&stored["message"].as_array().unwrap()[..5], stored["message"].as_array().unwrap().len()), (&messages.as_array().unwrap()[..], 6));
        sends.push((body, stored["hypaV3Data"].clone()));
    }
    assert_eq!(sends[0], sends[1]);
    let kept: Vec<&Value> = sends[1].1["summaries"].as_array().unwrap().iter().map(|summary| &summary["text"]).collect();
    assert_eq!(kept, ["First summary.", "Second summary."]);
    assert!(sends[1].0["messages"].to_string().contains("First summary."));
}

/// Stored prompts and other candidates past every limit on a conversation stay on each message a send writes.
#[tokio::test]
async fn a_send_writes_heavy_messages_back_with_what_it_did_not_read() {
    const HEAVY: usize = 6 * 1024 * 1024;
    let mut messages = json!((0..12).map(|index| json!({ "role": if index % 2 == 0 { "user" } else { "char" },
        "data": format!("Message {index}."), "chatId": format!("row-{index}") })).collect::<Vec<_>>());
    messages[0].as_object_mut().unwrap().remove("chatId");
    messages[3]["chatId"] = json!("");
    add_unread(&mut messages);
    let heavy = "a".repeat(HEAVY);
    for row in messages.as_array_mut().unwrap() { row["promptInfo"]["promptText"][0]["content"] = json!(heavy); }
    let server = serve(vec![super::reply(r#""A reply.""#, None)]).await;
    let mut harness = super::output_harness(&server.origin, &json!({
        "root": { "supaModelType": "subModel", "hypaV3": false }, "preset": { "subModel": "ollama-hosted" },
        "character": { "supaMemory": true, "triggerscript": [
            { "comment": "", "type": "start", "conditions": [], "effect": [{ "type": "v2ModifyChat", "indexType": "value", "index": "1", "valueType": "value",
                "value": "Edited before the request.", "indent": 0 }] },
            { "comment": "", "type": "manual", "conditions": [], "effect": [{ "type": "triggerlua", "code": r#"
                listenEdit("editOutput", function(id, text) setChat(id, 2, "Edited by a listener.") return text end)
                function onOutput(id)
                    insertChat(id, 0, "user", "Inserted.")
                    setChatRole(id, 4, "user")
                    setChat(id, 5, "Edited after the reply.")
                end"# }] },
        ] },
        "messages": messages,
    }));
    let ready = harness.ready().await;
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    let stored = harness.messages();
    let texts: Vec<&str> = stored.iter().map(|row| row["data"].as_str().unwrap()).collect();
    assert_eq!(texts, ["Inserted.", "Message 0.", "Edited before the request.", "Edited by a listener.", "Message 3.", "Edited after the reply.",
        "Message 5.", "Message 6.", "Message 7.", "Message 8.", "Message 9.", "Message 10.", "Message 11.", "A reply."]);
    assert_eq!(stored[4]["role"], "user");
    let given = messages.as_array().unwrap();
    for (row, given) in stored[1..13].iter().zip(given) {
        assert!(row["chatId"].as_str().is_some_and(|id| !id.is_empty()));
        // Without the text, which is too long to print.
        let unread = |row: &Value| (row["promptInfo"] == given["promptInfo"], row["imported"].clone(), row.get("responseVariants").cloned());
        assert_eq!(unread(row), unread(given), "{}", row["data"]);
        assert_eq!(row.as_object().unwrap().len(), given.as_object().unwrap().len() + usize::from(given.get("chatId").is_none()));
    }
    let sent: Value = serde_json::from_slice(&server.requests()[0].body).unwrap();
    let sent = sent["messages"].to_string();
    assert!(sent.contains("Message 0.") && sent.contains("Edited before the request.") && !sent.contains("aaaa"));
}

fn chat(count: usize) -> Vec<Value> {
    (0..count).map(|index| json!({ "role": if index % 2 == 0 { "user" } else { "char" }, "data": format!("Row {index}."),
        "chatId": format!("row-{index}") })).collect()
}

fn database(harness: &Harness) -> std::path::PathBuf {
    harness.store.repository_root().join("persistent").join(crate::persistent_store::DATABASE_FILE)
}

/// The conversation without the reply's own ID and times.
fn settled(harness: &Harness, given: usize) -> Value {
    let mut conversation = harness.conversation();
    for row in &mut conversation["message"].as_array_mut().unwrap()[given..] {
        *row = json!({ "role": row["role"], "data": row["data"], "tokens": row["generationInfo"]["inputTokens"], "context": row["generationInfo"]["maxContext"] });
    }
    conversation
}

/// A send that holds only the last message asks and stores what one that holds them all does, and leaves no reader open
/// while the provider answers.
#[tokio::test]
async fn older_messages_read_from_the_store_give_the_same_send() {
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let with = |count: usize, changes: &[(usize, &str)]| {
        let mut rows = chat(count);
        for (index, data) in changes { rows[*index]["data"] = json!(data); }
        rows
    };
    let summaries = json!([{ "text": "First summary.", "chatMemos": (0..12).map(|index| format!("row-{index}")).collect::<Vec<_>>(), "isImportant": false },
        { "text": "Second summary.", "chatMemos": (12..30).map(|index| format!("row-{index}")).collect::<Vec<_>>(), "isImportant": false }]);
    // Messages of an old import. The first summary names the ones without a text, and none names the one without an ID that is text.
    let mut unusual = chat(40);
    for index in [1, 33] { unusual[index].as_object_mut().unwrap().remove("data"); }
    unusual[3]["data"] = json!(7);
    unusual[5]["data"] = json!("Row\u{0}5.");
    unusual[7]["chatId"] = json!(7);
    for index in [9, 35] { unusual[index]["role"] = json!(7); }
    let mut known = summaries.clone();
    known[0]["chatMemos"].as_array_mut().unwrap().remove(7);
    let remembers = |summaries: &Value| json!({
        "root": { "hypaV3": true, "supaModelType": "subModel", "hypaV3Settings": { "summarizationModel": "subModel", "memoryTokensRatio": 0.2,
            "recentMemoryRatio": 1, "similarMemoryRatio": 0, "queryChatCount": 1, "preserveOrphanedMemory": false } },
        "preset": { "subModel": "ollama-hosted" }, "character": { "supaMemory": true },
        "conversation": { "hypaV3Data": { "summaries": summaries } } });
    let script = r#"function onStart(id)
        setChatVar(id, "read", getChatData(id, 0) .. getChatData(id, -1) .. math.floor(getChatLength(id)) .. getFullChat(id)[9].data)
        setChat(id, 2, "Edited by a script.")
    end"#;
    // The messages, the settings, what the request or the stored chat then holds, and the messages that the send never reads.
    let cases = [
        ("script", with(40, &[]), json!({ "character": { "triggerscript": [
            { "comment": "", "type": "start", "conditions": [], "effect": [{ "type": "triggerlua", "code": script }] }] } }),
            &["Row 0.Row 39.40Row 8.", "Edited by a script."][..], 0..0),
        ("old macro", with(40, &[(1, "{{setvar::mood::calm}}Row 1."), (31, "The mood is {{getvar::mood}}.")]),
            json!({ "preset": { "maxContext": 400 } }), &["The mood is calm."], 0..0),
        ("deep lore", with(170, &[(3, "An amber key.")]), json!({ "character": {
            "globalLore": [{ "key": "amber", "secondkey": "", "insertorder": 100, "comment": "amber", "content": "@@scan_depth 169\nAmber lore.",
                "mode": "normal", "alwaysActive": false, "selective": false }],
            "loreSettings": { "tokenBudget": 500, "scanDepth": 2, "recursiveScanning": false } } }), &["Amber lore."], 0..0),
        ("summary", with(40, &[]), remembers(&summaries), &["First summary.", "Second summary.", "Row 30."], 0..30),
        ("unusual messages", unusual, remembers(&known), &["First summary.", "Second summary.", "Row 30."], 10..30),
        ("second request", with(40, &[]), json!({
            "root": { "igpPrompt": "<|im_start|>user\nDescribe.<|im_end|>", "subModel": "ollama-hosted" },
            "character": { "triggerscript": [{ "comment": "", "type": "request", "conditions": [], "effect": [
                { "type": "v2SetRequestState", "index": "0", "indexType": "value", "valueType": "value", "indent": 0,
                    "value": "{{dictelement::{{arrayelement::{{charhistory}}::1}}::data}}" }] }] } }),
            &["Row 3."], 0..0),
    ];
    for (name, messages, case, holds, unread) in cases {
        let (mut sends, mut read) = (Vec::new(), Default::default());
        for paged in [false, true] {
            let release = Arc::new(Notify::new());
            let answer = || super::gated(&release, super::reply(r#""A reply.""#, None));
            let count = if case["root"]["igpPrompt"].is_string() { 2 } else { 1 };
            let server = serve((0..count).map(|_| answer()).collect()).await;
            let mut case = case.clone();
            case["messages"] = json!(messages);
            let mut harness = super::output_harness(&server.origin, &case);
            // A replaced library has no pages of its chats. The first change of a chat makes them.
            harness.commit(WorkingSetCommit { conversations: Some(vec![ConversationMutation::ReplaceRange { character_id: "character".into(),
                conversation_id: "conversation".into(), start: 0, delete_count: 1, messages: vec![messages[0].clone()], conversation: None,
                configured_index: None, patch: None }]), ..Default::default() });
            harness.intent.target.expected_revision = harness.store.revision().unwrap();
            let readers = harness.store.active_revision_readers();
            if paged {
                harness.page_history();
                ROW_READS.lock().unwrap().insert(database(&harness), RowReads::default());
            }
            let ready = harness.ready().await;
            let task = harness.execute(ready);
            for sent in 1..=count {
                while server.requests().len() < sent { server.seen().await; }
                assert_eq!(harness.store.active_revision_readers(), readers, "{name}, paged {paged}, request {sent}");
                release.notify_one();
            }
            let execution = finish(task).await;
            assert_eq!(phase(&execution), Phase::Completed, "{name}, paged {paged}: {execution:?}");
            assert_eq!(server.requests().len(), count, "{name}, paged {paged}");
            let requests: Vec<Value> = server.requests().iter()
                .map(|request| serde_json::from_slice::<Value>(&request.body).unwrap()["messages"].take()).collect();
            sends.push((requests, settled(&harness, messages.len())));
            if paged { read = ROW_READS.lock().unwrap().remove(&database(&harness)).unwrap().read; }
        }
        assert!(!read.is_empty() && read.iter().all(|index| !unread.contains(index)), "{name}: {read:?}");
        assert_eq!(sends[0], sends[1], "{name}");
        for request in &sends[1].0 {
            let seen = format!("{request}{}", sends[1].1["scriptstate"]);
            for text in holds { assert!(seen.contains(text), "{name}: {seen}"); }
        }
    }
}

/// While a start script waits, another writer leaves three of the messages, then adds one and changes the order twice. The
/// script and the request follow, also when the send never held those messages, and later waits open no further readers.
#[tokio::test]
async fn a_waiting_script_follows_a_shorter_and_a_reordered_chat_that_the_send_did_not_hold() {
    use super::plugin_editoutput::{answer, next_call, show_dialog};
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let script = r#"onStart = async(function(id)
        setChat(id, 1, "Script.")
        for _, key in ipairs({"shrunk", "moved", "again"}) do
            alertInput(id, key):await()
            setChatVar(id, key, table.concat({math.floor(getChatLength(id)), getChatData(id, 0), getChatData(id, 1), getChatData(id, -1)}, "|"))
        end
    end)"#;
    let row = |id: &str, data: &str| json!({ "role": "user", "data": data, "chatId": id, "extra": { "id": id } });
    let shrunk = vec![row("row-2", "Their third."), row("row-1", "Their second."), row("row-0", "Their first.")];
    let moved = vec![row("added", "Front."), shrunk[2].clone(), shrunk[0].clone(), shrunk[1].clone()];
    let again = vec![shrunk[0].clone(), moved[0].clone(), shrunk[2].clone(), shrunk[1].clone()];
    let mut sends = Vec::new();
    for paged in [false, true] {
        let server = serve(vec![super::reply(r#""A reply.""#, None)]).await;
        let mut harness = super::output_harness(&server.origin, &json!({ "messages": chat(140), "character": { "triggerscript": [
            { "comment": "", "type": "start", "conditions": [], "effect": [
                { "type": "v2ModifyChat", "index": "0", "indexType": "value", "value": "Held.", "valueType": "value", "indent": 0 },
                { "type": "triggerlua", "code": script, "indent": 0 }] }] } }));
        if paged { harness.page_history(); }
        let ticket = harness.reserve();
        let port = Arc::<crate::native_generation::host_port::HostPort>::default();
        let task = tokio::spawn(service::prepare_ready_ollama_async(ticket, harness.host.clone(), harness.access.clone(), Arc::default(), None,
            Some(port.clone())));
        let (consumer, mut delivered, mut readers) = (uuid::Uuid::new_v4(), None, Vec::new());
        for messages in [shrunk.clone(), moved.clone(), again.clone()] {
            let (id, _) = next_call(&port, consumer, &mut delivered).await;
            show_dialog(&port, consumer, id).await;
            readers.push(harness.store.active_revision_readers());
            let delete_count = harness.messages().len() as i64;
            harness.commit(WorkingSetCommit { conversations: Some(vec![ConversationMutation::ReplaceRange { character_id: "character".into(),
                conversation_id: "conversation".into(), start: 0, delete_count, messages, conversation: None, configured_index: None, patch: None }]),
                ..Default::default() });
            delivered = answer(&port, consumer, id, r#"{"ok":true,"value":"yes"}"#).await;
        }
        assert!(readers[1] == readers[2], "paged {paged}: {readers:?}");
        let ready = match super::prepared(task).await { Ok(ReadyPreparation::Ready(ready)) => ready, prepared => panic!("paged {paged}: {prepared:?}") };
        let execution = finish(harness.execute(ready)).await;
        assert_eq!(phase(&execution), Phase::Completed, "paged {paged}: {execution:?}");
        assert_eq!(server.requests().len(), 1, "paged {paged}");
        let request: Value = serde_json::from_slice(&server.requests()[0].body).unwrap();
        sends.push((request, settled(&harness, 4)));
    }
    assert_eq!(sends[0], sends[1]);
    let stored = &sends[1].1;
    let seen: Vec<_> = ["$shrunk", "$moved", "$again"].iter().map(|name| stored["scriptstate"][name].as_str().unwrap()).collect();
    assert_eq!(seen, ["3|Their third.|Script.|Held.", "4|Front.|Held.|Script.", "4|Their third.|Front.|Script."]);
    assert_eq!(stored["message"].as_array().unwrap()[..4], [row("row-2", "Their third."), row("added", "Front."), row("row-0", "Held."), row("row-1", "Script.")]);
}

/// A message that cannot be read ends a send before its request. An output script that asks for it ends alone, with what it
/// wrote before, and the reply stays.
#[tokio::test]
async fn a_message_that_cannot_be_read_ends_the_send_or_the_script_that_reads_it() {
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let script = r#"function onOutput(id)
        setChatVar(id, "before", "kept")
        pcall(function() getChatData(id, 3) end)
        setChatVar(id, "after", "lost")
    end"#;
    for scripted in [false, true] {
        let mut character = json!({});
        if scripted {
            character["triggerscript"] = json!([{ "comment": "", "type": "manual", "conditions": [], "effect": [{ "type": "triggerlua", "code": script }] }]);
        }
        let release = Arc::new(Notify::new());
        let server = serve(vec![super::gated(&release, super::reply(r#""A reply.""#, None))]).await;
        let mut harness = super::output_harness(&server.origin, &json!({ "character": character, "messages": chat(40) }));
        harness.page_history();
        let database = database(&harness);
        let refuse = || ROW_READS.lock().unwrap().insert(database.clone(), RowReads { refused: Some(3), ..Default::default() });
        let ticket = harness.reserve();
        if !scripted { refuse(); }
        match harness.prepare(&ticket).await {
            Ok(ReadyPreparation::Ready(ready)) if scripted => {
                let task = harness.execute(ready);
                server.seen().await;
                refuse();
                release.notify_one();
                let execution = finish(task).await;
                assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
            }
            Ok(ReadyPreparation::Failed { error: PreparationError::Invalid(name), .. }) if !scripted => assert_eq!(name, "history-gap"),
            prepared => panic!("{prepared:?}"),
        }
        assert_eq!(server.requests().len(), usize::from(scripted));
        let state = harness.store.read_conversation_metadata("character", "conversation", None).unwrap().unwrap().value.conversation["scriptstate"].clone();
        assert_eq!((state["$before"].as_str(), state.get("$after")), (scripted.then_some("kept"), None));
        assert_eq!(harness.messages().len(), 40 + usize::from(scripted));
        ROW_READS.lock().unwrap().remove(&database);
    }
}
