use super::{buffered_oracle, buffered_oracle_database, finish, phase, serve, setup_database, Phase, Reply};
use crate::native_generation::tool_entries::{Entry, Internal, Kind, ToolSelection};
use crate::native_mcp::McpOwner;
use risunest_ir::rng::Tape;
use serde_json::{json, Value};

fn chat_reply(message: Value) -> Reply {
    Reply::Respond { status: "200 OK", body: serde_json::to_vec(&json!({ "choices": [{ "message": message }] })).unwrap() }
}

const ROLLED: &str = "Rolled 2d6: 5 (Details: 2d6: [4, 1] = 5)";

// A buffered Chat Completions send offers the listed dice tool, runs the call the reply asks for with the send's
// `Math.random`, sends the follow-up with the tool message, and stores the call in the chat's `toolCalls`.
#[tokio::test]
async fn a_buffered_chat_send_runs_a_dice_call_and_its_follow_up_and_keeps_the_record() {
    let (_, oracle) = buffered_oracle(
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/openai-compatible/send.cases.json"),
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/openai-compatible/send.expected.json"),
    );
    let record = &oracle["cases"][0]["result"];
    let call = json!({ "id": "call_1", "type": "function", "function": { "name": "rollDice", "arguments": "{\"notation\":\"2d6\"}" } });
    let server = serve(vec![
        chat_reply(json!({ "role": "assistant", "content": "Let me roll.", "tool_calls": [call] })),
        chat_reply(json!({ "role": "assistant", "content": "You rolled 5." })),
    ]).await;
    let mut database = buffered_oracle_database(record, record, &server.origin);
    database["aiModel"] = json!("reverse_proxy");
    database["openAIKey"] = json!("synthetic-tool-send-chat-key");
    database["useStreaming"] = json!(false);
    database["genTime"] = json!(1);
    database["rememberToolUsage"] = json!(true);
    database["reverseProxyOobaMode"] = json!(true);
    database["botPresets"][0]["aiModel"] = json!("gpt41-mini");
    database["botPresets"][0]["forceReplaceUrl"] = json!("https://synthetic-proxy.invalid/unused");
    database["botPresets"][0]["customProxyRequestModel"] = json!("synthetic-proxy-unused");
    database["botPresets"][0]["proxyKey"] = json!("synthetic-unused-proxy-key");
    let mut harness = setup_database(database);
    let mut ready = harness.ready().await;
    ready.set_openai_direct_test_url(format!("{}/v1/chat/completions", server.origin));
    ready.set_tool_selection(ToolSelection { selected: vec!["internal:dice".into(), "internal:risuai".into()],
        call_only: vec!["internal:risuai".into()], entries: vec![Entry { key: "internal:dice".into(), kind: Kind::Internal(Internal::Dice) }] });
    ready.attach_tools_with(McpOwner::default(), Box::new(Tape::new(vec![0.5, 0.0])));
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let first: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(first["tools"].as_array().map(Vec::len), Some(1));
    assert_eq!(first["tools"][0]["type"], "function");
    assert_eq!(first["tools"][0]["function"]["name"], "rollDice");
    let follow_up: Value = serde_json::from_slice(&requests[1].body).unwrap();
    let sent = first["messages"].as_array().unwrap();
    let messages = follow_up["messages"].as_array().unwrap();
    assert_eq!(&messages[..sent.len()], sent.as_slice());
    assert_eq!(&messages[sent.len()..], &[
        json!({ "role": "assistant", "content": "Let me roll.", "tool_calls": [call] }),
        json!({ "role": "tool", "content": ROLLED, "tool_call_id": "call_1" }),
    ]);
    assert_eq!(follow_up["tools"], first["tools"]);

    let row = harness.messages().last().unwrap().clone();
    let data = row["data"].as_str().unwrap();
    assert!(data.starts_with("Let me roll.\n\n<tool_call>call_1\u{f100}rollDice</tool_call>\n\n"), "{data:?}");
    assert!(data.ends_with("You rolled 5."), "{data:?}");
    assert_eq!(harness.conversation()["toolCalls"], json!({ "call_1": {
        "call": { "id": "call_1", "name": "rollDice", "arg": "{\"notation\":\"2d6\"}" },
        "response": [{ "type": "text", "text": ROLLED }],
    } }));
}
