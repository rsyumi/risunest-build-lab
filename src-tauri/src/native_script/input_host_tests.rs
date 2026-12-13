use super::*;
use serde_json::{json, Value as Json};
use std::future::{ready, Ready};
use std::pin::Pin;
use std::task::{Context, Waker};

const DOCUMENT: &str = "00000000-0000-0000-0000-000000000001";
const RELOAD: &str = "00000000-0000-0000-0000-000000000002";
const SERVE: Option<HostEnd> = None;
const STOP: Option<HostEnd> = Some(HostEnd::Withdraw);
const CLOSE: Option<HostEnd> = Some(HostEnd::Close);

fn admitted(text: &str) -> impl FnOnce() -> Ready<StoreResult<InputReply>> {
    let reply = chained(text);
    move || ready(Ok(reply))
}

fn chained(text: &str) -> InputReply { InputReply::Chained { text: text.into() } }

fn lost() -> InputReply { InputReply::Failed { name: "plugin-lost".into(), message: Some("Plugin sandbox terminated".into()), lua: Default::default() } }

fn started<T>(future: Pin<&mut impl Future<Output = T>>) {
    assert!(future.poll(&mut Context::from_waker(Waker::noop())).is_pending());
}

async fn step(operations: &Mutex<Operations>, id: &str, consumer: &str, serve: bool, holding: Option<u64>, answer: Option<&str>,
    end: Option<HostEnd>) -> Json {
    let answer = answer.map(|text| serde_json::from_value(json!({ "id": holding.unwrap().to_string(), "index": 0, "last": true,
        "text": text })).unwrap());
    let reply = exchange(operations, id, consumer, serve, holding.map(DecimalU64), answer, Some(0), end).await.unwrap();
    serde_json::to_value(reply).unwrap()
}

#[tokio::test]
async fn one_script_call_carries_the_input_and_a_second_run_of_the_operation_is_refused() {
    let operations = Mutex::new(Operations::default());
    let run = handlers(&operations, "submit", admitted("hello"));
    tokio::pin!(run);
    started(run.as_mut());
    assert_eq!(handlers(&operations, "submit", admitted("again")).await.unwrap_err(), error("request-id-integrity"));
    assert_eq!(step(&operations, "submit", DOCUMENT, true, None, None, SERVE).await,
        json!({ "state": "call", "id": "1", "call": { "kind": "script", "mode": "editinput", "text": "hello" } }));
    step(&operations, "submit", DOCUMENT, true, Some(1), Some(r#"{"ok":true,"value":"hello [plugin]"}"#), SERVE).await;
    assert_eq!(run.await.unwrap(), chained("hello [plugin]"));
    // The ended call's port stays closed to its document.
    assert_eq!(step(&operations, "submit", DOCUMENT, true, None, None, SERVE).await, json!({ "state": "closed" }));

    // A stale target runs no handler.
    let stale = || ready(Ok(InputReply::Stale { reason: "revision".into(), lua: Default::default() }));
    assert_eq!(handlers(&operations, "stale", stale).await.unwrap(), InputReply::Stale { reason: "revision".into(), lua: Default::default() });
    assert_eq!(step(&operations, "stale", DOCUMENT, true, None, None, SERVE).await, json!({ "state": "closed" }));
}

#[tokio::test]
async fn the_handlers_answer_gives_the_text_or_ends_the_submit() {
    let failed = |name: &str, message: Option<&str>| InputReply::Failed { name: name.into(), message: message.map(Into::into), lua: Default::default() };
    let cases = [
        (r#"{"ok":true}"#, chained("hello")),
        (r#"{"ok":true,"value":null}"#, chained("hello")),
        (r#"{"ok":true,"value":"hello!"}"#, chained("hello!")),
        (r#"{"ok":true,"value":""}"#, chained("")),
        (r#"{"ok":true,"value":false}"#, failed("invalid.plugin-hook-result", None)),
        (r#"{"ok":false,"message":"handler failed"}"#, failed("plugin", Some("handler failed"))),
        (r#"{"ok":false,"fallbackText":"hello"}"#, failed("plugin-result", None)),
    ];
    let operations = Mutex::new(Operations::default());
    for (index, (answer, expected)) in cases.into_iter().enumerate() {
        let id = format!("answer-{index}");
        let run = handlers(&operations, &id, admitted("hello"));
        tokio::pin!(run);
        started(run.as_mut());
        assert_eq!(step(&operations, &id, DOCUMENT, true, None, None, SERVE).await["state"], "call");
        step(&operations, &id, DOCUMENT, true, Some(1), Some(answer), SERVE).await;
        assert_eq!(run.await.unwrap(), expected, "{answer}");
    }
}

#[tokio::test]
async fn a_new_document_loses_the_call_of_the_document_that_started_the_submit() {
    for received in [false, true] {
        let operations = Mutex::new(Operations::default());
        let run = handlers(&operations, "submit", admitted("hello"));
        tokio::pin!(run);
        started(run.as_mut());
        let first = step(&operations, "submit", DOCUMENT, received, None, None, SERVE).await;
        assert_eq!(first["state"], if received { "call" } else { "idle" });
        assert_eq!(step(&operations, "submit", RELOAD, true, None, None, SERVE).await, json!({ "state": "closed" }), "{received}");
        assert_eq!(run.await.unwrap(), lost(), "{received}");
    }
}

#[tokio::test]
async fn a_document_start_loses_every_call_including_one_still_admitting() {
    let operations = Mutex::new(Operations::default());
    let run = handlers(&operations, "running", admitted("hello"));
    tokio::pin!(run);
    started(run.as_mut());
    assert_eq!(step(&operations, "running", DOCUMENT, true, None, None, SERVE).await["state"], "call");
    lock(&operations).reset();
    assert_eq!(run.await.unwrap(), lost());

    let admitting = handlers(&operations, "admitting", || async {
        lock(&operations).reset();
        Ok(chained("hello"))
    });
    assert_eq!(admitting.await.unwrap(), lost());
}

#[tokio::test]
async fn stop_withdraws_a_call_no_handler_received_and_a_failed_pump_closes_any() {
    let operations = Mutex::new(Operations::default());
    // Before the command offers the call.
    assert_eq!(step(&operations, "early", DOCUMENT, false, None, None, STOP).await, json!({ "state": "idle" }));
    assert_eq!(handlers(&operations, "early", admitted("hello")).await.unwrap(), InputReply::Cancelled { emotions: Vec::new() });

    let run = handlers(&operations, "offered", admitted("hello"));
    tokio::pin!(run);
    started(run.as_mut());
    assert_eq!(step(&operations, "offered", DOCUMENT, false, None, None, STOP).await, json!({ "state": "cancelled", "id": "1" }));
    assert_eq!(run.await.unwrap(), InputReply::Cancelled { emotions: Vec::new() });

    let run = handlers(&operations, "received", admitted("hello"));
    tokio::pin!(run);
    started(run.as_mut());
    assert_eq!(step(&operations, "received", DOCUMENT, true, None, None, SERVE).await["state"], "call");
    assert_eq!(step(&operations, "received", DOCUMENT, false, Some(1), None, STOP).await, json!({ "state": "idle" }));
    step(&operations, "received", DOCUMENT, true, Some(1), Some(r#"{"ok":true,"value":"hello!"}"#), SERVE).await;
    assert_eq!(run.await.unwrap(), chained("hello!"));

    let run = handlers(&operations, "pump-failed", admitted("hello"));
    tokio::pin!(run);
    started(run.as_mut());
    assert_eq!(step(&operations, "pump-failed", DOCUMENT, true, None, None, SERVE).await["state"], "call");
    assert_eq!(step(&operations, "pump-failed", DOCUMENT, false, Some(1), None, CLOSE).await, json!({ "state": "closed" }));
    assert_eq!(run.await.unwrap(), lost());
}
