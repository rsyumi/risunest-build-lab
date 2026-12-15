use super::*;
use crate::native_generation::host_port::{HostAnswerPart, HostExchange};
use risunest_sync_wire::stamp::DecimalU64;

fn setup_plugin(streaming: bool, overrides: Value) -> (Harness, Value) {
    let mut data = fixture();
    data["root"]["useStreaming"] = json!(streaming);
    data["root"]["requestRetrys"] = json!(1);
    data["root"]["seperateParametersByModel"] = json!(true);
    let model = "pluginmodel:::fixture";
    data["preset"]["aiModel"] = json!(model);
    data["preset"]["temperature"] = json!(45);
    data["preset"]["currentPluginProvider"] = json!("legacy");
    for (key, value) in overrides.as_object().unwrap() { data["preset"][key] = value.clone(); }
    data["conversation"]["message"] = data["messages"].take();
    data["character"]["chats"] = json!([data["conversation"]]);
    let harness = setup_database(data["root"].take(), data["preset"].take(), data["character"].take());
    let host = json!({"timeZone":{"transitions":[[0, 0]],"end":8_640_000_000_000_000_i64},"regexExcluded":false,
        "plugins":{"settled":true,"editProcess":0,"editOutput":0,"replacerBeforeRequest":0,"replacerAfterRequest":1,
            "chatOutput":0,"bodyIntercepters":0,"provider":{"name":"fixture","registered":true,"tokenizerFunction":false,
                "model":{"id":model,"name":"Fixture","shortName":"Fixture","fullName":"Fixture","internalID":model,
                    "provider":4,"format":12,"flags":[6],"parameters":["temperature"],"tokenizer":0}}}});
    (harness, host)
}

fn answer(id: DecimalU64, index: u64, chunk: bool, value: Value) -> HostAnswerPart {
    let text = json!({"ok":true, "value":value}).to_string();
    serde_json::from_value(json!({"id":id, "index":index, "last":true, "chunk":chunk, "text":text})).unwrap()
}

fn call(exchange: HostExchange, kind: &str) -> (DecimalU64, Value) {
    let HostExchange::Call { id, .. } = exchange else { panic!("expected {kind}, received {exchange:?}"); };
    let value = serde_json::to_value(exchange).unwrap()["call"].take();
    assert_eq!(value["kind"], kind);
    (id, value)
}

async fn reserve(harness: &Harness, host: Value) -> Ticket {
    let reservation = harness.reservation_with_host(host).await;
    let Reservation::Ticket { ticket, .. } = reservation else { panic!("plugin reservation: {reservation:?}"); };
    ticket
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugin_provider_retries_before_request_and_applies_after_request_to_a_buffered_result() {
    let target = "pluginmodel:::answer";
    let (harness, mut host) = setup_plugin(true, json!({"seperateModelsForAxModels":true,"seperateModels":{"model":target}}));
    host["plugins"]["requestProvider"] = json!({"name":"answer","registered":true,"model":{"id":target,"flags":[6]}});
    host["plugins"]["replacerBeforeRequest"] = json!(1);
    let ticket = reserve(&harness, host).await;
    let consumer = uuid::Uuid::new_v4().to_string();
    let exchange = |held, part| commands::host_exchange(harness.handle(), ticket.clone(), consumer.clone(), true, held, part, Some(25_000));
    let execute = spawn_execute(&harness, &ticket);
    let mut next = exchange(None, None).await.unwrap();
    for attempt in 0..2 {
        let (id, before) = call(next, "replacerBeforeRequest");
        if attempt == 1 { assert_eq!(before["messages"][0]["content"], "attempt 0"); }
        let prompt = json!([{"role":"user","content":format!("attempt {attempt}")}]);
        let (id, request) = call(exchange(Some(id), Some(answer(id, 0, false, prompt.clone()))).await.unwrap(), "provider");
        assert_eq!(request["name"], "answer");
        let argument = &request["argument"];
        assert_eq!(argument["prompt_chat"], prompt);
        assert_eq!(argument["mode"], "model");
        assert_eq!(argument["max_tokens"], 64);
        assert_eq!(argument["bias"], json!([]));
        assert_eq!(argument["temperature"], 0.45);
        assert!(!harness.status(&ticket).await.streaming);
        let result = if attempt == 0 { json!({"kind":"fail","value":"try again"}) }
            else { json!({"kind":"success","value":"buffered"}) };
        next = exchange(Some(id), Some(answer(id, 0, false, result))).await.unwrap();
    }
    let (id, after) = call(next, "replacerAfterRequest");
    assert_eq!(after["text"], "buffered");
    assert!(matches!(exchange(Some(id), Some(answer(id, 0, false, json!("edited")))).await.unwrap(), HostExchange::Closed));
    bounded(execute).await.unwrap().unwrap();
    assert_eq!(harness.settled(&ticket).await.phase, Phase::Completed);
    let messages = harness.messages();
    let row = messages.last().unwrap();
    assert_eq!(row["data"], "edited");
    assert_eq!(row["generationInfo"]["model"], target, "buffered plugin response model");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugin_provider_takes_the_stream_path_only_on_reply_and_never_retries_an_open_stream() {
    for outcome in ["empty", "end", "error", "stop", "lost"] {
        let overrides = if outcome == "end" {
            json!({"seperateModelsForAxModels":true,"seperateModels":{"model":"custom"}})
        } else { json!({}) };
        let (harness, mut host) = setup_plugin(false, overrides);
        if outcome == "end" { host["plugins"]["requestProvider"] = json!({"name":"legacy","registered":true}); }
        if matches!(outcome, "empty" | "stop") { host["plugins"]["editOutput"] = json!(1); }
        let ticket = reserve(&harness, host).await;
        let consumer = uuid::Uuid::new_v4().to_string();
        let exchange = |held, part| commands::host_exchange(harness.handle(), ticket.clone(), consumer.clone(), true, held, part, Some(25_000));
        let execute = spawn_execute(&harness, &ticket);
        let (id, _) = call(exchange(None, None).await.unwrap(), "provider");
        let send = |index, chunk, unit| exchange(Some(id), Some(answer(id, index, chunk, unit)));
        assert!(matches!(send(0, true, json!({"kind":"open"})).await.unwrap(), HostExchange::More));
        assert!(!harness.status(&ticket).await.streaming);
        if outcome == "empty" {
            let response = send(1, false, json!({"kind":"end"})).await.unwrap();
            assert!(matches!(response, HostExchange::Closed), "a stream without snapshots ran a script: {response:?}");
        } else if outcome == "lost" {
            let replacement = uuid::Uuid::new_v4().to_string();
            let response = commands::host_exchange(harness.handle(), ticket.clone(), replacement, true, None, None, Some(25_000)).await.unwrap();
            assert!(matches!(response, HostExchange::Closed), "lost provider replayed: {response:?}");
        } else {
            let waiting = commands::observe_status_wait(&ticket);
            let status = tokio::spawn(commands::status(harness.handle(), ticket.clone(), Some(25_000)));
            bounded(waiting.notified()).await;
            assert!(matches!(send(1, true, json!({"kind":"delta","value":"first"})).await.unwrap(), HostExchange::More));
            assert!(tokio::time::timeout(Duration::from_secs(5), status).await.expect("stream registration did not wake status").unwrap().unwrap().streaming);
            let reading = tokio::spawn(commands::stream(harness.handle(), ticket.clone(), Some(0.into()), Some(25_000)));
            if outcome == "stop" {
                let script = commands::host_exchange(harness.handle(), ticket.clone(), consumer.clone(), false, Some(id), None, Some(25_000)).await.unwrap();
                let (nested, edit) = call(script, "script");
                assert_eq!(edit["text"], "first");
                let edited = answer(nested, 0, false, json!("visible"));
                let receipt = commands::host_exchange(harness.handle(), ticket.clone(), consumer.clone(), false, Some(id), Some(edited), None).await.unwrap();
                assert!(matches!(receipt, HostExchange::Idle));
            }
            let update = bounded(reading).await.unwrap().unwrap();
            assert_eq!(serde_json::to_value(update).unwrap()["append"], if outcome == "stop" { "visible" } else { "first" });
            if outcome == "stop" {
                commands::cancel(harness.handle(), ticket.clone(), CancelReason::User).await.unwrap();
            } else {
                let terminal = if outcome == "end" {
                    assert!(matches!(send(2, true, json!({"kind":"delta","value":" second"})).await.unwrap(), HostExchange::More));
                    send(3, false, json!({"kind":"end"})).await.unwrap()
                } else { send(2, false, json!({"kind":"error","value":"stream error"})).await.unwrap() };
                assert!(matches!(terminal, HostExchange::Closed), "{outcome}: unexpected call after stream: {terminal:?}");
            }
        }
        bounded(execute).await.unwrap().unwrap();
        let status = harness.settled(&ticket).await;
        let expected = match outcome { "empty" | "end" => Phase::Completed, "stop" => Phase::Cancelled, _ => Phase::Failed };
        assert_eq!(status.phase, expected, "{outcome}: {:?}", status.failure);
        if outcome != "lost" {
            let stored = match outcome { "empty" => "", "end" => "first second", "stop" => "visible", _ => "first" };
            let messages = harness.messages();
            let row = messages.last().unwrap();
            assert_eq!(row["data"], stored, "{outcome}");
            if outcome == "end" {
                assert_eq!(row["generationInfo"]["model"], "custom", "streamed plugin response model");
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugin_provider_checks_both_modes_and_reports_parameter_failure_without_dispatching_a_callback() {
    let (harness, mut host) = setup_plugin(false, json!({"seperateParametersEnabled":true,"seperateParameters":{}}));
    host["plugins"]["editDisplay"] = json!(1);
    assert_eq!(harness.reservation_with_host(host.clone()).await, Reservation::Unsupported { unsupported:"plugins.editDisplay".into() });
    host["plugins"]["editDisplay"] = json!(0);
    let ticket = reserve(&harness, host).await;
    let execute = spawn_execute(&harness, &ticket);
    let reply = commands::host_exchange(harness.handle(), ticket.clone(), uuid::Uuid::new_v4().to_string(), true, None, None, Some(25_000)).await.unwrap();
    assert!(matches!(reply, HostExchange::Closed), "{reply:?}");
    bounded(execute).await.unwrap().unwrap();
    let status = harness.settled(&ticket).await;
    assert_eq!(status.phase, Phase::Failed);
    assert_eq!(status.failure.unwrap().sdk_message.as_deref(), Some("Plugin Error from legacy: {}"));
}
