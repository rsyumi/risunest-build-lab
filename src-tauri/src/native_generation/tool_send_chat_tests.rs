use super::{
    buffered_oracle, buffered_oracle_database, finish, loopback::Server, owner, phase, serve, service, setup_database, CancelReason, Command,
    DispatchState, Harness, Phase, PersistentStore, ReadyOllama, Reply, Ticket, RESTART_ROOT, RESTART_TEST, RESTART_TICKET,
};
use crate::native_generation::tool_entries::{Entry, Internal, Kind, ToolSelection};
use crate::native_mcp::McpOwner;
use risunest_ir::rng::Tape;
use serde_json::{json, Value};

fn chat_reply(message: Value) -> Reply {
    Reply::Respond { status: "200 OK", body: serde_json::to_vec(&json!({ "choices": [{ "message": message }] })).unwrap() }
}

const ROLLED: &str = "Rolled 2d6: 5 (Details: 2d6: [4, 1] = 5)";

fn dice_call() -> Value {
    json!({ "id": "call_1", "type": "function", "function": { "name": "rollDice", "arguments": "{\"notation\":\"2d6\"}" } })
}

fn dice_call_reply() -> Reply { chat_reply(json!({ "role": "assistant", "content": "Let me roll.", "tool_calls": [dice_call()] })) }

// A buffered reverse proxy Chat Completions send with `internal:dice` selected, `rememberToolUsage` on and the rolls
// of `Math.random` fixed.
async fn dice_send(origin: &str) -> (Harness, ReadyOllama) {
    let (_, oracle) = buffered_oracle(
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/openai-compatible/send.cases.json"),
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/openai-compatible/send.expected.json"),
    );
    let record = &oracle["cases"][0]["result"];
    let mut database = buffered_oracle_database(record, record, origin);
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
    ready.set_openai_direct_test_url(format!("{origin}/v1/chat/completions"));
    ready.set_tool_selection(ToolSelection { selected: vec!["internal:dice".into(), "internal:risuai".into()],
        call_only: vec!["internal:risuai".into()], entries: vec![Entry { key: "internal:dice".into(), kind: Kind::Internal(Internal::Dice) }] });
    ready.attach_tools_with(McpOwner::default(), Box::new(Tape::new(vec![0.5, 0.0])));
    (harness, ready)
}

// Waits until the follow-up request of the first round reached the server.
async fn follow_up_sent(server: &Server) {
    while server.requests().len() < 2 { server.seen().await; }
}

// A buffered Chat Completions send offers the listed dice tool, runs the call the reply asks for with the send's
// `Math.random`, sends the follow-up with the tool message, and stores the call in the chat's `toolCalls`.
#[tokio::test]
async fn a_buffered_chat_send_runs_a_dice_call_and_its_follow_up_and_keeps_the_record() {
    let call = dice_call();
    let server = serve(vec![dice_call_reply(), chat_reply(json!({ "role": "assistant", "content": "You rolled 5." }))]).await;
    let (harness, ready) = dice_send(&server.origin).await;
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

// A Stop while the follow-up is in flight drops it: the send ends Cancelled with no row, and the follow-up was a claim
// inside the first attempt, not a retry.
#[tokio::test]
async fn a_stop_during_the_follow_up_drops_it_and_ends_the_send_cancelled() {
    let server = serve(vec![dice_call_reply(), Reply::HoldHeaders]).await;
    let (harness, ready) = dice_send(&server.origin).await;
    let ticket = ready.ticket().clone();
    let original = harness.messages();
    let task = harness.execute(ready);
    follow_up_sent(&server).await;
    assert!(matches!(owner::signal(&owner::scope(&harness.store).unwrap(), &ticket, CancelReason::User), owner::Presence::Live));
    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Cancelled, "{execution:?}");
    assert_eq!(harness.messages(), original);
    assert_eq!(server.requests().len(), 2);
    let stored = harness.store.generation_execution(&ticket).unwrap().unwrap();
    assert_eq!(stored.dispatch_attempts, 1);
    assert_eq!(stored.dispatch_id, execution.dispatch_id);
}

// D7: a send whose process dies after its tool ran, while the follow-up is in flight, recovers Interrupted as other
// owned sends do; nothing runs the tool or sends again.
#[tokio::test]
async fn a_send_killed_between_a_call_and_its_follow_up_recovers_interrupted_without_running_again() {
    let test = "a_send_killed_between_a_call_and_its_follow_up_recovers_interrupted_without_running_again";
    if std::env::var(RESTART_TEST).ok().as_deref() == Some(test) {
        let root = std::path::PathBuf::from(std::env::var_os(RESTART_ROOT).expect("child store path"));
        let ticket: Ticket = serde_json::from_str(&std::env::var(RESTART_TICKET).unwrap()).unwrap();
        let mut store = PersistentStore::open(&root).unwrap();
        assert_eq!(service::resolve_owner(&mut store, &ticket).unwrap().phase, Phase::Interrupted);
        return;
    }
    let server = serve(vec![dice_call_reply(), Reply::HoldHeaders]).await;
    let (harness, ready) = dice_send(&server.origin).await;
    let ticket = ready.ticket().clone();
    let original = harness.messages();
    let task = harness.execute(ready);
    follow_up_sent(&server).await;
    // The process loses its owner after the follow-up left; dropping it performs no store work.
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    let module = module_path!().split_once("::").unwrap().1;
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &format!("{module}::{test}"), "--nocapture"])
        .env(RESTART_TEST, test).env(RESTART_ROOT, harness.directory.path()).env(RESTART_TICKET, serde_json::to_string(&ticket).unwrap())
        .status().expect("start isolated Rust test process");
    assert!(status.success(), "restarted process failed: {status}");
    let evidence = harness.evidence(&ticket);
    assert_eq!((evidence.status.phase.clone(), evidence.dispatch), (Phase::Interrupted, DispatchState::Uncertain));
    assert_eq!((server.requests().len(), harness.messages()), (2, original));
}
