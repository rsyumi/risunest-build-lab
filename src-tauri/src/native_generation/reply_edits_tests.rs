//! Edits of stored messages that a reply commits.

use super::*;

fn recorded(id: &str) -> (Value, Value) {
    let read = |text: &str| {
        let file: Value = serde_json::from_str(text).unwrap();
        file["cases"].as_array().unwrap().iter().find(|case| case["id"] == id).unwrap_or_else(|| panic!("no case {id}")).clone()
    };
    (read(include_str!("../../../tests/fixtures/rust-core/reply-edits/send.cases.json")),
        read(include_str!("../../../tests/fixtures/rust-core/reply-edits/send.expected.json"))["result"].clone())
}

// The replies of a case as the provider sends them.
fn tape(case: &Value) -> Vec<Reply> {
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

fn case_harness(origin: &str, case: &Value) -> Harness {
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
    if case["effects"].is_array() {
        triggers.push(json!({"comment":"","type":"output","conditions":[],"effect":case["effects"]}));
    }
    if !triggers.is_empty() { character["triggerscript"] = json!(triggers); }
    for (target, field) in [(&mut root, "root"), (&mut preset, "preset"), (&mut character, "character")] {
        if let Some(patch) = case[field].as_object() { target.as_object_mut().unwrap().extend(patch.clone()); }
    }
    let mut harness = output_harness(origin, &json!({"root":root,"preset":preset,"character":character,
        "conversation":case["conversation"],"messages":case["messages"]}));
    if case["continue"] == true { harness.intent.mode = super::inputs::SendMode::Continue { used_continue_tokens: 0 }; }
    harness
}

async fn ready(harness: &mut Harness, server: &loopback::Server) -> ReadyOllama {
    let mut ready = harness.ready().await;
    if harness.store.read_root(None).unwrap().value["genTime"] == 2 {
        ready.set_openai_direct_test_url(format!("{}/v1/chat/completions", server.origin));
    }
    ready
}

// The stored conversation after a restart, in the form the TypeScript recording keeps.
fn stored(harness: &Harness, case: &Value) -> Value {
    let reopened = PersistentStore::open(harness.directory.path()).unwrap();
    let chat = reopened.read_conversation("character", "conversation", None).unwrap().unwrap().value;
    let known: Vec<_> = case["messages"].as_array().unwrap().iter().map(|row| row["chatId"].clone()).collect();
    let messages: Vec<_> = chat["message"].as_array().unwrap().iter().map(|row| {
        if row.get("generationInfo").is_some() {
            let mut seen = json!({"reply":true,"role":row["role"],"data":row["data"]});
            if let Some(candidates) = row["responseVariants"]["candidates"].as_array() {
                seen["variants"] = candidates.iter().map(|candidate| candidate["messages"].as_array().unwrap().iter()
                    .map(|row| json!({"role":row["role"],"data":row["data"]})).collect::<Vec<_>>()).collect();
            }
            return seen;
        }
        let mut row = row.clone();
        if !known.contains(&row["chatId"]) {
            assert!(row["chatId"].as_str().is_some_and(|id| !id.is_empty()), "{row}");
            row["chatId"] = json!("new");
        }
        row
    }).collect();
    json!({"messages":messages,"note":chat.get("note"),"scriptstate":chat.get("scriptstate").cloned().unwrap_or(json!({}))})
}

fn recorded_state(expected: &Value) -> Value {
    json!({"messages":expected["messages"],"note":expected["note"],"scriptstate":expected["scriptstate"]})
}

async fn replay(id: &str) -> (Harness, OwnerExecution, Vec<Value>) {
    super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let (case, expected) = recorded(id);
    let server = serve(tape(&case)).await;
    let mut harness = case_harness(&server.origin, &case);
    let ready = ready(&mut harness, &server).await;
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(stored(&harness, &case), recorded_state(&expected), "{id}: {:?}", execution.diagnostic);
    let requests = server.requests().iter().map(|request| serde_json::from_slice(&request.body).unwrap()).collect();
    (harness, execution, requests)
}

#[tokio::test]
async fn an_output_trigger_stores_its_note_with_the_reply() {
    for id in ["note", "note-twice", "note-then-error"] {
        let (_, execution, _) = replay(id).await;
        let failed = recorded(id).1["returned"].is_object();
        assert_eq!(phase(&execution), if failed { Phase::Failed } else { Phase::Completed }, "{id}: {:?}", execution.diagnostic);
    }
}

#[tokio::test]
async fn a_note_after_a_reply_detaches_the_chat_from_its_note_preset() {
    let (mut case, _) = recorded("note");
    case["root"] = json!({"authorNotePresets":[{"id":"preset-note","name":"Synthetic","text":"Preset note."}]});
    // The link matches the empty stored note, so the chat reads the preset until the trigger writes its own.
    case["conversation"] = json!({"note":"","authorNotePreset":{"id":"preset-note","fingerprint":"0:811c9dc5"}});
    let server = serve(tape(&case)).await;
    let mut harness = case_harness(&server.origin, &case);
    let ready = ready(&mut harness, &server).await;
    let ticket = ready.ticket().clone();
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
    let chat = harness.conversation();
    assert_eq!((&chat["note"], chat.get("authorNotePreset")), (&json!("A note from the reply."), None));
    assert_eq!(chat["scriptstate"]["$read"], "A note from the reply.");
    assert_output_row(&harness, &ticket, &execution, "Synthetic reply.");
}
