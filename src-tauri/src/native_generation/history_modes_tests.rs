//! Long histories, request budgets and send modes.
use super::{
    buffered_oracle, buffered_oracle_database, finish, journal, phase, serve, service, setup_database, Harness, PersistentStore, Phase,
    ReadyPreparation, RegistryLimits, Reply, Ticket,
};
use crate::{
    native_generation::{inputs::{HistoryWindowRequest, PreparationError, SendMode}, operation::FollowUp, service::GenerationError},
    persistent_store::{generation::test_rows::{add_unread, read_bytes}, StoreError},
};
use serde_json::{json, Value};
use std::process::Command;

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

#[tokio::test]
async fn sends_over_an_unfinished_reroll_match_the_typescript_oracle() {
    let (definitions, oracle) = reroll_records();
    let first = &oracle["cases"][0]["result"];
    // Continue replaces the output that anchors the original here. TypeScript loses the original of the malformed record
    // and moves the anchor of the edited partial. Native refuses both before it sends anything.
    let refused = ["continue-no-response-count", "continue-edited-partial"];
    // TypeScript records these replies in a record it cannot settle, so a later recovery drops the paid reply.
    let kept = ["send-no-response-count", "send-no-response-count-auto", "send-long-attempt", "continue-no-output"];
    let mut seen = Vec::new();
    for (definition, record) in definitions["cases"].as_array().unwrap().iter().zip(oracle["cases"].as_array().unwrap()) {
        let id = record["id"].as_str().unwrap();
        assert_eq!(definition["id"], id);
        seen.push(id);
        let result = &record["result"];
        let requests = result["requests"].as_array().unwrap();
        let rounds = result["rounds"].as_array().unwrap();
        assert_eq!(requests.len(), rounds.len(), "{id}");
        let server = serve(requests.iter().map(|request| Reply::Respond {
            status: "200 OK", body: serde_json::to_vec(&request["reply"]).unwrap(),
        }).collect()).await;
        let mut harness = oracle_harness(&server.origin, first, result, &definition["mode"]);
        let before = harness.conversation();
        assert_eq!(before["rerollRecovery"], definition["record"], "{id}");
        if refused.contains(&id) {
            let revision = harness.store.revision().unwrap();
            assert!(matches!(service::reserve_ollama(&mut harness.store, &harness.intent),
                Err(GenerationError::Preparation(PreparationError::Invalid(ref field))) if field == "continue-reroll"), "{id}");
            assert!(server.requests().is_empty(), "{id}");
            assert_eq!((harness.conversation(), harness.store.revision().unwrap()), (before, revision), "{id}");
            if id == "continue-edited-partial" {
                assert_eq!((&result["returned"], &rounds[0]["rows"][1]["data"], &rounds[0]["recovered"][1]["id"]),
                    (&json!(true), &json!("Edited partial More."), &json!("original")), "{id}");
            } else {
                assert!(!rounds[0]["recoveredUntracked"].as_array().unwrap().iter().any(|row| row["id"] == "original"), "{id}");
            }
            continue;
        }

        let mut known: Vec<String> = before["message"].as_array().unwrap().iter()
            .chain(definition["record"]["original"].as_array().unwrap())
            .chain(definition["record"]["outputs"].as_object().unwrap().values())
            .map(|row| row["chatId"].as_str().unwrap().to_owned()).collect();
        let given = known.len();
        let mut parent: Option<Ticket> = None;
        for (index, (round, request)) in rounds.iter().zip(requests).enumerate() {
            harness.intent.target.expected_revision = harness.store.revision().unwrap();
            let reserved = service::reserve_ollama_with_route(&mut harness.store, &harness.intent, parent.as_ref());
            if id == "send-start-past-the-end-owned-auto" && index == 1 {
                // The page ends the automatic rounds on this refusal and keeps the first reply.
                assert!(matches!(reserved, Err(GenerationError::Store(StoreError::Validation { ref message }))
                    if message == "native-generation:auto-continue-parent"), "{id}");
                assert_eq!(harness.messages().last().unwrap()["data"], rounds[0]["rows"][1]["data"], "{id}");
                break;
            }
            let (ticket, ..) = reserved.unwrap_or_else(|error| panic!("{id} round {index}: admission failed: {error:?}"));
            let ready = harness.ready_for(&ticket, RegistryLimits::PRODUCTION).await;
            let execution = finish(harness.execute(ready)).await;
            assert_eq!(phase(&execution), Phase::Completed, "{id} round {index}: {execution:?}");
            let sent = server.requests();
            assert_eq!(sent.len(), index + 1, "{id}");
            assert_eq!(std::str::from_utf8(&sent[index].body).unwrap(), request["body"].as_str().unwrap(), "{id} round {index}");

            let mut reopened = harness.store.open_native_job_store().unwrap();
            let stored = reopened.read_conversation("character", "conversation", None).unwrap().unwrap().value;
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
                    for row in [&json!("original"), &named.last().unwrap()["id"]] {
                        assert!(recovered.iter().any(|value| &value["id"] == row), "{id} round {index}: recovery loses {row}");
                    }
                }
            } else {
                assert_eq!(recovery["startIndex"], round["startIndex"], "{id} round {index}");
                let first = &recovery["firstOutput"];
                assert_eq!(json!({ "id": name(&mut known, given, first["id"].as_str().unwrap()), "offset": first["offset"] }),
                    round["firstOutput"], "{id} round {index}");
                // Recovery reads only the outputs that are still rows. TypeScript also keeps the IDs that Continue replaced.
                let outputs: Vec<Value> = rows.iter().zip(&named).filter(|(row, _)| recovery["outputs"].get(row["chatId"].as_str().unwrap())
                    .is_some_and(|output| output == *row)).map(|(_, row)| json!({ "id": row["id"], "data": row["data"] })).collect();
                let expected: Vec<Value> = round["outputs"].as_array().unwrap().iter().filter(|output| named.iter()
                    .any(|row| row["id"] == output["id"] && row["data"] == output["data"])).cloned().collect();
                assert_eq!(outputs, expected, "{id} round {index}");
                assert!(!outputs.is_empty(), "{id} round {index}");
            }
            let status = service::resolve_owner(&mut reopened, &ticket).unwrap();
            assert_eq!(status.follow_up.is_some(), index + 1 < rounds.len(), "{id} round {index}");
            if let Some(FollowUp::Continue { used_continue_tokens, .. }) = status.follow_up {
                harness.intent.mode = SendMode::Continue { used_continue_tokens };
                parent = Some(ticket);
            }
        }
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

/// The whole conversation, the window the device setting asks for, and what a send reads of a conversation it cannot hold.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Read { Complete, Window, PastTheLimit }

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
        for read in [Read::Complete, Read::Window, Read::PastTheLimit] {
            let window = read != Read::Complete;
            let server = serve(requests.iter().map(|request| Reply::Respond {
                status: "200 OK", body: serde_json::to_vec(&request["reply"]).unwrap(),
            }).collect()).await;
            let mut harness = oracle_harness(&server.origin, first, result, &definition["mode"]);
            harness.intent.host = Some(super::output_host(false));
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
                let start = &journal["journal"]["records"][ticket.sequence.0.to_string()]["preparation"]["window"]["start"];
                assert_eq!(start.as_u64().is_some_and(|start| start > 0), window, "{id} round {index}: {start}");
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

/// The other candidates of the last message are larger than what a reply can use, and stay stored.
#[tokio::test]
async fn a_reply_after_a_message_with_heavy_candidates_is_processed_and_keeps_them() {
    let mut limits = super::OwnerLimits::production();
    limits.response.max_owned_bytes = 16 * 1024 * 1024;
    let candidate = |id: &str| json!({ "id": id, "messages": [{ "role": "char", "data": "a".repeat(limits.response.max_owned_bytes / 2), "chatId": id }] });
    let mut messages = json!([{ "role": "user", "data": "A question.", "chatId": "question" }, { "role": "char", "data": "A first", "chatId": "last" }]);
    add_unread(&mut messages);
    messages[1]["responseVariants"] = json!({ "groupId": "last", "selectedId": "first", "candidates": [candidate("first"), candidate("second")] });
    let listener = json!([{ "comment": "", "type": "manual", "conditions": [], "effect": [{ "type": "triggerlua", "code": r#"
        listenEdit("editOutput", function(id, text) return text .. " Edited by a listener." end)
        function onOutput(id) setChat(id, 0, "Edited after the reply.") end"# }] }]);
    for (continued, scripts) in [(true, json!([])), (true, listener.clone()), (false, listener)] {
        let server = serve(vec![super::reply(r#"" reply.""#, None)]).await;
        let mut harness = super::output_harness(&server.origin, &json!({ "character": { "triggerscript": scripts }, "messages": messages }));
        if continued { harness.intent.mode = SendMode::Continue { used_continue_tokens: 0 }; }
        let ready = harness.ready().await;
        let execution = finish(harness.execute_with(ready, limits)).await;
        assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
        let stored = harness.messages();
        let texts: Vec<&str> = stored.iter().map(|row| row["data"].as_str().unwrap()).collect();
        let edited = scripts != json!([]);
        let (first, end) = if edited { ("Edited after the reply.", " Edited by a listener.") } else { ("A question.", "") };
        let expected = if continued { vec![first.into(), format!("A first reply.{end}")] } else { vec![first.into(), "A first".into(), format!("reply.{end}")] };
        assert_eq!(texts, expected);
        // Without the candidates, which are too long to print.
        assert!(stored[1]["responseVariants"] == messages[1]["responseVariants"], "{continued} {edited}");
        assert_eq!(stored[1]["imported"], messages[1]["imported"]);
    }
}
