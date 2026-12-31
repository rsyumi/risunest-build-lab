use super::*;
use crate::native_generation::host_port::{HostAnswerPart, HostExchange};
use risunest_sync_wire::stamp::DecimalU64;

fn setup_plugin(streaming: bool, overrides: Value) -> (Harness, Value) {
    setup_plugin_card(streaming, overrides, fixture())
}

fn setup_plugin_card(streaming: bool, overrides: Value, mut data: Value) -> (Harness, Value) {
    data["root"]["useStreaming"] = json!(streaming);
    data["root"]["requestRetrys"] = json!(1);
    data["root"]["seperateParametersByModel"] = json!(true);
    let model = "pluginmodel:::fixture";
    data["preset"]["aiModel"] = json!(model);
    data["preset"]["temperature"] = json!(45);
    data["preset"]["currentPluginProvider"] = json!("legacy");
    for (key, value) in overrides.as_object().unwrap() {
        let section = if key == "banCharacterset" { "root" } else { "preset" };
        data[section][key] = value.clone();
    }
    data["conversation"]["message"] = data["messages"].take();
    data["character"]["chats"] = json!([data["conversation"]]);
    let harness = setup_database(data["root"].take(), data["preset"].take(), data["character"].take());
    let host = json!({"timeZone":{"transitions":[[0, 0]],"end":8_640_000_000_000_000_i64},"regexExcluded":false,
        "plugins":{"settled":true,"editProcess":0,"editOutput":0,"replacerBeforeRequest":0,"replacerAfterRequest":1,
            "chatOutput":0,"bodyIntercepters":0,"provider":{"name":"fixture","registered":true,
                "model":{"id":model,"name":"Fixture","shortName":"Fixture","fullName":"Fixture","internalID":model,
                    "provider":4,"format":12,"flags":[6],"parameters":["temperature"],"tokenizer":0}}}});
    (harness, host)
}

fn install_lua(harness: &Harness, code: &str) {
    use crate::persistent_store::{lww, WorkingSetCommit};
    let revision = harness.revision();
    let triggers = start_trigger(json!([{"type":"triggerlua","code":code}]));
    with_store_mut(harness.state(), |store| store.commit(&WorkingSetCommit {
        expected_revision: revision, unit_mutations: Some(vec![lww::UnitMutation::Set {
            key: UnitKey::new(&["character", "character", "triggerscript"]).unwrap(), value: triggers["triggerscript"].clone(),
        }]), ..Default::default()
    })).unwrap();
}

fn answer(id: DecimalU64, index: u64, chunk: bool, value: Value) -> HostAnswerPart {
    let text = json!({"ok":true, "value":value}).to_string();
    serde_json::from_value(json!({"id":id, "index":index, "last":true, "chunk":chunk, "text":text})).unwrap()
}

/// What the page says of the plugin that answers.
fn named(model: Option<&str>) -> Value {
    let mut provider = json!({"name":"fixture","plugin":"Synthetic plugin","reportsRequests":model.is_some()});
    if let Some(model) = model { provider["modelId"] = json!(model); }
    provider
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
async fn start_trigger_llm_plugin_chain_obeys_stop_and_authority_loss() {
    for outcome in ["stop", "authority", "replaced"] {
        let effects = json!([
            {"type":"v2RunLLM","model":"submodel","valueType":"value","value":"First","outputVar":"stream","streaming":false,"indent":0},
            {"type":"runLLM","value":"{{getvar::stream}}","inputVar":"buffered"},
            {"type":"runLLM","value":"{{getvar::buffered}}","inputVar":"legacy"}
        ]);
        let mut data = fixture();
        data["character"].as_object_mut().unwrap().extend(llm_trigger(effects).as_object().unwrap().clone());
        let (harness, mut host) = setup_plugin_card(false, json!({"subModel":"pluginmodel:::child"}), data);
        host["pageCalls"] = json!(true);
        host["plugins"]["replacerBeforeRequest"] = json!(1);
        host["plugins"]["scriptProviders"] = json!([
            {"name":"child","registered":true,"model":{"id":"pluginmodel:::child","flags":[6]}},
            {"name":"fixture","registered":true,"model":{"id":"pluginmodel:::fixture","flags":[6]}}
        ]);
        let messages = harness.messages();
        let ticket = reserve(&harness, host).await;
        let consumer = uuid::Uuid::new_v4().to_string();
        let exchange = |held, part| commands::host_exchange(harness.handle(), ticket.clone(), consumer.clone(), true, held, part, Some(25_000));
        let execution = spawn_execute(&harness, &ticket);
        let mut next = exchange(None, None).await.unwrap();
        assert!(matches!(next, HostExchange::Call { .. }), "start trigger must reach the plugin page: {next:?}");
        for (prompt, mode, name) in [("First", "submodel", "child"), ("One two", "model", "fixture"), ("Edited", "model", "fixture")] {
            let (id, before) = call(next, "replacerBeforeRequest");
            assert_eq!(before["preparing"], true);
            assert_eq!(before["mode"], mode);
            assert_eq!(before["messages"][0]["content"], prompt);
            let edited = json!([{"role":"user","content":format!("Prepared {prompt}")}]);
            let (id, provider) = call(exchange(Some(id), Some(answer(id, 0, false, edited.clone()))).await.unwrap(), "provider");
            assert_eq!(provider["preparing"], true);
            assert_eq!(provider["name"], name);
            assert_eq!(provider["argument"]["mode"], mode);
            assert_eq!(provider["argument"]["prompt_chat"], edited);
            assert_eq!(provider.get("collectStream"), (mode == "submodel").then_some(&Value::Bool(true)));
            let send = |index, chunk, unit| exchange(Some(id), Some(answer(id, index, chunk, unit)));
            if mode == "submodel" {
                assert!(matches!(send(0, true, json!({"kind":"open"})).await.unwrap(), HostExchange::More));
                assert!(matches!(send(1, true, json!({"kind":"delta","value":"One"})).await.unwrap(), HostExchange::More));
                if outcome == "replaced" {
                    let other = uuid::Uuid::new_v4().to_string();
                    next = commands::host_exchange(harness.handle(), ticket.clone(), other, true, None, None, Some(25_000)).await.unwrap();
                    break;
                }
                let reason = if outcome == "stop" { CancelReason::User } else { CancelReason::Authority };
                commands::cancel(harness.handle(), ticket.clone(), reason).await.unwrap();
                if outcome == "authority" {
                    // The parent must interrupt the outstanding read without a final answer from the page.
                    next = exchange(Some(id), None).await.unwrap();
                    if matches!(next, HostExchange::Cancelled { .. }) { next = exchange(None, None).await.unwrap(); }
                    break;
                }
                assert!(matches!(send(2, true, json!({"kind":"delta","value":" two"})).await.unwrap(), HostExchange::More));
                next = send(3, false, json!({"kind":"end"})).await.unwrap();
            } else if prompt == "One two" {
                let (id, after) = call(send(0, false, json!({"kind":"success","value":"Buffered"})).await.unwrap(), "replacerAfterRequest");
                assert_eq!(after["preparing"], true);
                assert_eq!(after["mode"], mode);
                assert_eq!(after["text"], "Buffered");
                next = exchange(Some(id), Some(answer(id, 0, false, json!("Edited")))).await.unwrap();
            } else {
                next = send(0, false, json!({"kind":"open"})).await.unwrap();
            }
        }
        assert!(matches!(next, HostExchange::Closed), "{outcome}: unexpected callback or primary dispatch: {next:?}");
        bounded(execution).await.unwrap().unwrap();
        let status = harness.settled(&ticket).await;
        assert_eq!(status.dispatch, RouteDispatch::None);
        let duplicate = bounded(harness.execute(&ticket)).await;
        assert_eq!((duplicate.ticket, duplicate.phase, duplicate.dispatch), (ticket, status.phase.clone(), RouteDispatch::None));
        assert_eq!(harness.messages(), messages);
        if outcome == "stop" {
            assert_eq!((status.phase, status.cancel_decision), (Phase::Cancelled, Some(CancelReason::User)));
            assert_eq!(harness.conversation()["scriptstate"], json!({"preserve":"value","$stream":"One two",
                "$buffered":"Edited","$legacy":"Error: [object ReadableStream]"}));
        } else {
            if outcome == "authority" {
                assert_eq!((status.phase, status.cancel_decision), (Phase::Cancelled, Some(CancelReason::Authority)));
            } else {
                assert_eq!(status.phase, Phase::Failed);
            }
            assert_eq!(harness.conversation()["scriptstate"], json!({"preserve":"value"}));
        }
    }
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
    let mut reply_id = None;
    let mut original = None;
    for attempt in 0..2 {
        let (id, before) = call(next, "replacerBeforeRequest");
        assert_eq!(&before["messages"], original.get_or_insert(before["messages"].clone()), "every attempt starts from the original prompt");
        let prompt = json!([{"role":"user","content":format!("attempt {attempt}")}]);
        let (id, request) = call(exchange(Some(id), Some(answer(id, 0, false, prompt.clone()))).await.unwrap(), "provider");
        assert_eq!(request["name"], "answer");
        let argument = &request["argument"];
        assert_eq!(argument["prompt_chat"], prompt);
        assert_eq!(argument["mode"], "model");
        assert_eq!(argument["max_tokens"], 64);
        assert_eq!(argument["bias"], json!([]));
        assert_eq!(argument["temperature"], 0.45);
        reply_id = Some(request["generationId"].clone());
        assert!(!harness.status(&ticket).await.streaming);
        let result = if attempt == 0 { json!({"kind":"fail","value":"try again"}) }
            else { json!({"kind":"success","value":"buffered","provider":named(Some("synthetic-model"))}) };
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
    assert_eq!(row["generationInfo"]["pluginProvider"], named(Some("synthetic-model")));
    assert!(row["generationInfo"]["generationId"].is_string());
    assert_eq!(Some(&row["generationInfo"]["generationId"]), reply_id.as_ref());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugin_exhaustion_ends_the_send_before_the_next_target() {
    check_plugin_failures(&[json!({"kind":"fail","value":"try again"}), json!({"kind":"fail","value":"exhausted"})]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_whose_replies_are_banned_ends_the_send_before_the_next_target() {
    let banned = json!({"kind":"success","value":"안녕","provider":named(None)});
    check_plugin_failures(&[banned.clone(), banned]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_failure_that_refuses_a_retry_ends_the_send_at_once() {
    check_plugin_failures(&[json!({"kind":"fail","value":"invalid request","noRetry":true,"provider":named(None)})]).await;
}

async fn check_plugin_failures(answers: &[Value]) {
    let target = "pluginmodel:::answer";
    let (harness, mut host) = setup_plugin(false, json!({"banCharacterset":["Hang"],"fallbackModels":{"model":[target,"pluginmodel:::fixture"]}}));
    host["plugins"]["fallbackProviders"] = json!([{"name":"answer","registered":true,"model":{"id":target,"flags":[6]}}]);
    host["plugins"]["replacerAfterRequest"] = json!(0);
    let before = harness.messages();
    let ticket = reserve(&harness, host).await;
    let consumer = uuid::Uuid::new_v4().to_string();
    let exchange = |held, part| commands::host_exchange(harness.handle(), ticket.clone(), consumer.clone(), true, held, part, Some(25_000));
    let execute = spawn_execute(&harness, &ticket);
    let mut next = exchange(None, None).await.unwrap();
    for result in answers {
        let (id, request) = call(next, "provider");
        assert_eq!(request["name"], "answer");
        next = exchange(Some(id), Some(answer(id, 0, false, result.clone()))).await.unwrap();
    }
    assert!(matches!(next, HostExchange::Closed), "the plugin was dispatched again: {next:?}");
    bounded(execute).await.unwrap().unwrap();
    let status = harness.settled(&ticket).await;
    assert_eq!(status.phase, Phase::Failed);
    let failure = status.failure.unwrap();
    if answers[0]["kind"] == "success" {
        assert_eq!((failure.category.as_str(), failure.field.as_deref(), failure.sdk_message), ("banned", Some("Hang"), None));
    } else { assert_eq!(failure.sdk_message.as_deref(), answers.last().unwrap()["value"].as_str()); }
    let info = status.error_info.unwrap();
    assert!(info.returned_failure);
    assert_eq!(info.model, target);
    assert_eq!(info.plugin_provider.as_ref(), answers.last().unwrap().get("provider"));
    assert_eq!(harness.messages(), before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugin_provider_skips_blocked_fallbacks_for_a_v3_send() {
    let target = "pluginmodel:::answer";
    let registered = json!({"name":"answer","registered":true,"model":{"id":target,"flags":[6]}});
    let ollama = "Ollama Local synthetic-model";
    let legacy = json!({"name":"legacy","registered":true});
    for (models, providers, plugin, expected) in [
        (json!(["",target,"","custom"]), json!([registered,legacy]), Some("Legacy reply."), Some(("custom", "Legacy reply."))),
        (json!(["",target,""]), json!([registered]), None, None),
        (json!(["pluginmodel:::missing","","ollama-hosted"]), json!([{"name":"missing","registered":false}]), None, Some((ollama, "Local reply."))),
        // The plugin that left its reply blank did not give the stored one.
        (json!(["custom","ollama-hosted"]), json!([legacy]), Some(" "), Some((ollama, "Local reply."))),
    ] {
        let content = if models[0] == "" { " " } else { "Local reply." };
        let server = serve("200 OK", &reply(json!(content)), false).await;
        let mut seed = fixture();
        seed["root"]["ollamaURL"] = json!(server.origin);
        let (harness, mut host) = setup_plugin_card(false, json!({
            "aiModel":"ollama-hosted","fallbackModels":{"model":models},"fallbackWhenBlankResponse":true
        }), seed);
        host["blockPlugins"] = json!(true);
        host["plugins"].as_object_mut().unwrap().remove("provider");
        host["plugins"]["fallbackProviders"] = providers;
        host["plugins"]["replacerAfterRequest"] = json!(0);
        let before = harness.messages();
        let ticket = reserve(&harness, host).await;
        let consumer = uuid::Uuid::new_v4().to_string();
        let exchange = |held, part| commands::host_exchange(harness.handle(), ticket.clone(), consumer.clone(), true, held, part, Some(25_000));
        let execute = spawn_execute(&harness, &ticket);
        let mut next = exchange(None, None).await.unwrap();
        if let Some(text) = plugin {
            let (id, request) = call(next, "provider");
            assert_eq!(request["name"], "legacy", "{models}");
            let result = json!({"kind":"success","value":text,"provider":named(None)});
            next = exchange(Some(id), Some(answer(id, 0, false, result))).await.unwrap();
        }
        assert!(matches!(next, HostExchange::Closed), "{models}: unexpected callback {next:?}");
        bounded(execute).await.unwrap().unwrap();
        let status = harness.settled(&ticket).await;
        assert_eq!(server.requests(), 1, "{models}");
        if let Some((model, text)) = expected {
            assert_eq!(status.phase, Phase::Completed, "{models}");
            let messages = harness.messages();
            assert_eq!(messages.len(), before.len() + 1, "{models}");
            let row = messages.last().unwrap();
            assert_eq!(row["data"], text, "{models}");
            assert_eq!(row["generationInfo"]["model"], model, "{models}");
            assert_eq!(row["generationInfo"].get("pluginProvider"), (model == "custom").then_some(&named(None)), "{models}");
        } else {
            assert_eq!(status.phase, Phase::Failed, "{models}");
            assert_eq!(status.failure.unwrap().sdk_message.as_deref(), Some("Plugin calls are blocked by the caller."));
            let info = status.error_info.unwrap();
            assert!(info.returned_failure);
            assert_eq!(info.model, ollama);
            assert_eq!(harness.messages(), before);
        }
    }
}

// Keep Stop and recovery on the same thread without yielding to the owner's normal settlement.
#[tokio::test(flavor = "current_thread")]
async fn plugin_stop_before_the_first_delta_recovers_only_after_open() {
    use crate::native_generation::operation::Owner;
    for (opened, expected) in [(false, Phase::Interrupted), (true, Phase::Cancelled)] {
        let target = "pluginmodel:::answer";
        let (harness, mut host) = setup_plugin(false, json!({
            "fallbackModels":{"model":[target,"pluginmodel:::fixture"]},"fallbackWhenBlankResponse":true
        }));
        host["plugins"]["fallbackProviders"] = json!([{"name":"answer","registered":true,"model":{"id":target,"flags":[6]}}]);
        host["plugins"]["replacerAfterRequest"] = json!(0);
        let before = harness.messages();
        let ticket = reserve(&harness, host).await;
        let consumer = uuid::Uuid::new_v4().to_string();
        let exchange = |held, part| commands::host_exchange(harness.handle(), ticket.clone(), consumer.clone(), true, held, part, Some(25_000));
        let execute = spawn_execute(&harness, &ticket);
        let (id, first) = call(exchange(None, None).await.unwrap(), "provider");
        assert_eq!(first["name"], "answer");
        let blank = answer(id, 0, false, json!({"kind":"success","value":" "}));
        let (id, second) = call(exchange(Some(id), Some(blank)).await.unwrap(), "provider");
        assert_eq!(second["name"], "fixture");
        if opened {
            // More grants the first read. Leave it pending without sending a delta.
            let open = answer(id, 0, true, json!({"kind":"open"}));
            assert!(matches!(exchange(Some(id), Some(open)).await.unwrap(), HostExchange::More));
        }
        assert!(!harness.status(&ticket).await.streaming);
        let recovered = with_store_mut(harness.state(), |store| {
            let record = &generation_journal(store)["journal"]["records"][ticket.sequence.0.to_string()];
            let owner = Owner { ticket: ticket.clone(), session: record["session"].as_str().unwrap().into(),
                token: record["owner"].as_str().unwrap().into() };
            let stopped = service::cancel_generation(store, &ticket)?;
            assert_eq!(stopped.phase, Phase::Running);
            store.generation_settle_lost(&owner)
        }).unwrap();
        assert_eq!(recovered.phase, expected, "opened={opened}");
        bounded(execute).await.unwrap().unwrap();
        assert_eq!(harness.settled(&ticket).await.phase, expected);
        assert_eq!(harness.messages(), before);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugin_provider_takes_the_stream_path_only_on_reply_and_never_retries_an_open_stream() {
    for outcome in ["empty", "end", "error", "stop", "left-stop", "lost", "open-error"] {
        let overrides = match outcome {
            // Only a buffered reply is held against the list.
            "end" => json!({"banCharacterset":["Latin"],"seperateModelsForAxModels":true,"seperateModels":{"model":"custom"}}),
            "open-error" => json!({"fallbackModels":{"model":["","pluginmodel:::fixture"]}}),
            _ => json!({}),
        };
        let mut data = fixture();
        data["character"]["type"] = json!("character");
        data["character"]["emotionImages"] = json!([["Happy","assets/happy.png"]]);
        data["character"]["customscript"] = json!([{"type":"editoutput","in":"^(first|visible)","out":"@@emo Happy"}]);
        let (harness, mut host) = setup_plugin_card(false, overrides, data);
        if outcome == "end" { host["plugins"]["requestProvider"] = json!({"name":"legacy","registered":true}); }
        if matches!(outcome, "empty" | "stop") { host["plugins"]["editOutput"] = json!(1); }
        let ticket = reserve(&harness, host).await;
        let consumer = uuid::Uuid::new_v4().to_string();
        let exchange = |held, part| commands::host_exchange(harness.handle(), ticket.clone(), consumer.clone(), true, held, part, Some(25_000));
        let execute = spawn_execute(&harness, &ticket);
        let (id, _) = call(exchange(None, None).await.unwrap(), "provider");
        let send = |index, chunk, unit| exchange(Some(id), Some(answer(id, index, chunk, unit)));
        assert!(matches!(send(0, true, json!({"kind":"open","provider":named(None)})).await.unwrap(), HostExchange::More));
        assert!(!harness.status(&ticket).await.streaming);
        if outcome == "empty" {
            // An empty stream skips per-frame scripts but still has a final row for the card's output trigger.
            install_lua(&harness, r#"
                listenEdit("editOutput", function(id, text)
                    setChatVar(id, "unexpected", "ran")
                    return text
                end)
                function onOutput(id)
                    local reply = getChatData(id, getChatLength(id) - 1)
                    setChatVar(id, "sawEmpty", "[" .. reply .. "]")
                end
            "#);
            let response = send(1, false, json!({"kind":"end","provider":named(Some("synthetic-model"))})).await.unwrap();
            assert!(matches!(response, HostExchange::Closed), "a stream without snapshots ran an edit hook: {response:?}");
        } else if outcome == "open-error" {
            let response = send(1, false, json!({"kind":"error","value":"disconnect"})).await.unwrap();
            assert!(matches!(response, HostExchange::Closed), "opened stream was replayed: {response:?}");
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
            let reading = tokio::spawn(commands::stream(harness.handle(), ticket.clone(), Some(0.into()), Some(25_000), None));
            if outcome == "stop" {
                let script = commands::host_exchange(harness.handle(), ticket.clone(), consumer.clone(), false, Some(id), None, Some(25_000)).await.unwrap();
                let (nested, edit) = call(script, "script");
                assert_eq!(edit["text"], "first");
                let edited = answer(nested, 0, false, json!("visible"));
                let receipt = commands::host_exchange(harness.handle(), ticket.clone(), consumer.clone(), false, Some(id), Some(edited), None).await.unwrap();
                assert!(matches!(receipt, HostExchange::Idle));
            }
            let update = bounded(reading).await.unwrap().unwrap();
            let update = serde_json::to_value(update).unwrap();
            assert_eq!(update["append"], if outcome == "stop" { "visible" } else { "first" });
            let live = harness.status(&ticket).await;
            assert_eq!(serde_json::to_value(live.stream_emotions).unwrap(), json!({"count":1,"names":["Happy"]}), "{outcome}");
            if outcome == "stop" {
                commands::cancel(harness.handle(), ticket.clone(), CancelReason::User).await.unwrap();
            } else if outcome == "left-stop" {
                assert!(matches!(send(2, true, json!({"kind":"delta","value":" unread"})).await.unwrap(), HostExchange::More));
                let scope = with_store(harness.state(), |store| owner::scope(store)).unwrap();
                owner::stream_output(&scope, &ticket).unwrap().wait_for_unread().await;
                commands::cancel_on_screen(harness.handle(), ticket.clone(), CancelReason::User, Some(false)).await.unwrap();
            } else {
                let terminal = if outcome == "end" {
                    assert!(matches!(send(2, true, json!({"kind":"delta","value":" second"})).await.unwrap(), HostExchange::More));
                    let have = serde_json::from_value(update["sequence"].clone()).unwrap();
                    let second = commands::stream(harness.handle(), ticket.clone(), Some(have), Some(25_000), Some(1)).await.unwrap();
                    assert_eq!(serde_json::to_value(second).unwrap()["append"], " second");
                    send(3, false, json!({"kind":"end","provider":named(Some("synthetic-model"))})).await.unwrap()
                } else { send(2, false, json!({"kind":"error","value":"stream error"})).await.unwrap() };
                assert!(matches!(terminal, HostExchange::Closed), "{outcome}: unexpected call after stream: {terminal:?}");
            }
        }
        bounded(execute).await.unwrap().unwrap();
        let status = harness.settled(&ticket).await;
        let expected = match outcome { "empty" | "end" => Phase::Completed, "stop" | "left-stop" => Phase::Cancelled, _ => Phase::Failed };
        assert_eq!(status.phase, expected, "{outcome}: {:?}", status.failure);
        if matches!(outcome, "end" | "stop" | "error") {
            let names = if outcome == "end" { vec!["Happy", "Happy"] } else { vec!["Happy"] };
            assert_eq!(serde_json::to_value(status.stream_emotions).unwrap(), json!({"count":names.len(),"names":names}), "{outcome}");
            assert!(status.emotions.is_empty());
        }
        if outcome == "open-error" {
            assert!(!status.streaming);
            let info = status.error_info.unwrap();
            assert!(!info.returned_failure);
            assert_eq!(info.plugin_provider, Some(named(None)));
            assert_eq!(status.output, RouteOutput::None);
        } else if outcome != "lost" {
            let stored = match outcome { "empty" => "", "end" => "first second", "stop" => "visible", "left-stop" => "first unread", _ => "first" };
            let messages = harness.messages();
            let row = messages.last().unwrap();
            assert_eq!(row["data"], stored, "{outcome}");
            // The plugin can name its model until its stream ends.
            let model = matches!(outcome, "empty" | "end").then_some("synthetic-model");
            assert_eq!(row["generationInfo"]["pluginProvider"], named(model), "{outcome}");
            if outcome == "empty" {
                let conversation = harness.conversation();
                assert_eq!(conversation["scriptstate"]["$sawEmpty"], "[]");
                assert!(conversation["scriptstate"].get("$unexpected").is_none());
            }
            if outcome == "end" {
                assert_eq!(row["generationInfo"]["model"], "custom", "streamed plugin response model");
            }
        }
    }
}

// The page serves the provider and a handler of its text side by side, so the provider goes on and can end first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_provider_goes_on_while_an_output_handler_works_on_its_text() {
    // A broken unit has the reply give up its provider, which still serves the handler.
    for (outcome, phase, expected) in [("end", Phase::Completed, "first second (edited)"), ("error", Phase::Failed, "first second (edited)"),
        ("broken", Phase::Failed, "first (edited)"), ("stop", Phase::Cancelled, "first second")] {
        let (harness, mut host) = setup_plugin(true, json!({}));
        host["plugins"]["editOutput"] = json!(1);
        let ticket = reserve(&harness, host).await;
        let consumer = uuid::Uuid::new_v4().to_string();
        let exchange = |serve, held, part, wait| commands::host_exchange(harness.handle(), ticket.clone(), consumer.clone(), serve, held, part, wait);
        let wait = Some(25_000);
        let execute = spawn_execute(&harness, &ticket);
        let (id, _) = call(exchange(true, None, None, wait).await.unwrap(), "provider");
        let send = |index, chunk, unit| exchange(true, Some(id), Some(answer(id, index, chunk, unit)), wait);
        assert!(matches!(send(0, true, json!({"kind":"open"})).await.unwrap(), HostExchange::More));
        assert!(matches!(send(1, true, json!({"kind":"delta","value":"first"})).await.unwrap(), HostExchange::More));
        let reading = tokio::spawn(commands::stream(harness.handle(), ticket.clone(), Some(0.into()), wait, None));
        let (script, edit) = call(exchange(false, Some(id), None, wait).await.unwrap(), "script");
        assert_eq!(edit["text"], "first", "{outcome}");
        let edited = async {
            // The provider is at its end before the handler is.
            tokio::time::sleep(Duration::from_millis(200)).await;
            exchange(false, Some(id), Some(answer(script, 0, false, json!("first (edited)"))), None).await.unwrap()
        };
        if outcome == "broken" {
            let (last, receipt) = tokio::join!(send(2, true, json!({"kind":"none"})), edited);
            assert!(matches!(receipt, HostExchange::Idle), "{receipt:?}");
            assert!(matches!(last.unwrap(), HostExchange::Cancelled { .. } | HostExchange::Closed));
        } else {
            let next = send(2, true, json!({"kind":"delta","value":" second"})).await.unwrap();
            assert!(matches!(next, HostExchange::More), "the provider waits for the handler: {next:?}");
            if outcome == "stop" {
                let scope = with_store(harness.state(), |store| owner::scope(store)).unwrap();
                owner::stream_output(&scope, &ticket).unwrap().wait_for_arrival().await;
                commands::cancel_on_screen(harness.handle(), ticket.clone(), CancelReason::User, Some(false)).await.unwrap();
            } else {
                let end = if outcome == "end" { json!({"kind":"end"}) } else { json!({"kind":"error","value":"stream error"}) };
                let (last, receipt) = tokio::join!(send(3, false, end), edited);
                assert!(matches!(receipt, HostExchange::Idle), "{outcome}: {receipt:?}");
                let (script, edit) = call(last.unwrap(), "script");
                assert_eq!(edit["text"], "first second");
                let last = exchange(true, Some(script), Some(answer(script, 0, false, json!("first second (edited)"))), wait).await.unwrap();
                assert!(matches!(last, HostExchange::Closed), "{last:?}");
            }
        }
        bounded(execute).await.unwrap().unwrap();
        bounded(reading).await.unwrap().unwrap();
        let status = harness.settled(&ticket).await;
        assert_eq!(status.phase, phase, "{outcome}: {:?}", status.failure);
        assert_eq!(harness.messages().last().unwrap()["data"], expected, "{outcome}");
    }
}

fn count_patch(harness: &Harness, count: impl Into<Value>) -> Value {
    let mut variables = harness.conversation()["scriptstate"].clone();
    variables["$count"] = count.into();
    json!({"requestId":uuid::Uuid::new_v4().to_string(),"expectedRevision":harness.revision(),
        "characterId":"character","conversationId":"conversation","conversations":[],
        "unitMutations":[{"type":"set","key":r#"["conversation","character","conversation","scriptstate"]"#,"value":variables}]})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugin_provider_stream_variables_feed_each_edit_and_the_output_trigger() {
    for outcome in [Phase::Completed, Phase::Cancelled, Phase::Failed] {
        let mut data = fixture();
        let mut selected = data["messages"][1].clone();
        let carrier = |snapshot: &Value| {
            let mut row = snapshot.clone();
            row["responseVariants"] = json!({"groupId":"message-b","selectedId":"message-b:1","candidates":[
                {"id":"message-b:0","messages":[{"role":"char","chatId":"message-b","data":"Other reply."}]},
                {"id":"message-b:1","messages":[snapshot]}]});
            row
        };
        selected["__draft"] = json!(true);
        data["messages"][1] = carrier(&selected);
        let stale = &mut data["messages"][1]["responseVariants"]["candidates"][1]["messages"][0];
        stale["chatId"] = json!("generated-reply");
        stale["data"] = json!("Before editing.");
        data["character"]["customscript"] = json!([{"type":"editoutput","in":"seed","out":"count={{getvar::count}}"}]);
        let (harness, mut host) = setup_plugin_card(false, json!({}), data);
        install_lua(&harness, r#"
            function onOutput(id)
                setChatVar(id, "count", tostring(tonumber(getChatVar(id, "count")) + 1))
                setChat(id, 0, getChatVar(id, "flag") .. ":" .. getChatVar(id, "old"))
            end
        "#);
        host["plugins"]["replacerAfterRequest"] = json!(0);
        host["plugins"]["editOutput"] = json!(1);
        let mut expected = harness.messages();
        let ticket = reserve(&harness, host).await;
        let consumer = uuid::Uuid::new_v4().to_string();
        let exchange = |held, part| commands::host_exchange(harness.handle(), ticket.clone(), consumer.clone(), true, held, part, Some(25_000));
        let execute = spawn_execute(&harness, &ticket);
        let (provider, _) = call(exchange(None, None).await.unwrap(), "provider");
        let send = |index, chunk, unit| exchange(Some(provider), Some(answer(provider, index, chunk, unit)));
        assert!(matches!(send(0, true, json!({"kind":"open"})).await.unwrap(), HostExchange::More));
        assert!(matches!(send(1, true, json!({"kind":"delta","value":"seed"})).await.unwrap(), HostExchange::More));
        let reading = tokio::spawn(commands::stream(harness.handle(), ticket.clone(), Some(0.into()), Some(25_000), None));
        let nested = |part, wait| commands::host_exchange(harness.handle(), ticket.clone(), consumer.clone(), false, Some(provider), part, wait);
        let (preview, edit) = call(nested(None, Some(25_000)).await.unwrap(), "script");
        assert_eq!(edit["transient"]["data"], "");
        let apply = |holding, request| commands::request_patch(harness.handle(), ticket.clone(), consumer.clone(), holding,
            serde_json::from_value(request).unwrap());
        let revision = harness.revision();
        let patch = |index: usize, row: &Value, count: &str| {
            let mut request = count_patch(&harness, count);
            request["conversations"] = json!([{"type":"replace-range","characterId":"character","conversationId":"conversation",
                "start":index,"deleteCount":1,"messages":[row]}]);
            request
        };
        let mut mixed = expected[0].clone();
        mixed["__translation"] = json!("partial");
        mixed["data"] = json!("wrong scope");
        let mut stale = expected[1].clone();
        stale["__translation"] = json!("missing mirror");
        let mut invalid = count_patch(&harness, "3");
        invalid["unitMutations"][0]["value"]["$count"] = json!({"invalid":true});
        let mut metadata = count_patch(&harness, "3");
        metadata["unitMutations"][0]["key"] = json!(r#"["conversation","character","conversation","note"]"#);
        metadata["unitMutations"][0]["value"] = json!("wrong scope");
        for (id, request, cause) in [(provider, count_patch(&harness, "3"), "request-patch-call"),
            (preview, patch(0, &mixed, "3"), "request-patch"), (preview, patch(1, &stale, "3"), "request-patch"),
            (preview, invalid, "request-patch"), (preview, metadata, "request-patch")] {
            let error = apply(id, request).await.unwrap_err();
            assert_eq!(serde_json::to_value(error).unwrap()["message"], format!("native-generation:{cause}"));
            assert_eq!(harness.revision(), revision);
        }
        expected[0]["__translation"] = json!("preview");
        let mut request = patch(0, &expected[0], "3");
        request["unitMutations"][0]["value"]["$old"] = json!("previous");
        let committed = apply(preview, request.clone()).await.unwrap();
        assert_eq!(apply(preview, request.clone()).await.unwrap(), committed);
        assert_eq!(harness.revision(), committed);
        assert_eq!(harness.conversation()["scriptstate"]["$count"], "3");
        assert_eq!(harness.messages(), expected);
        let edited = answer(preview, 0, false, edit["text"].clone());
        assert!(matches!(nested(Some(edited), None).await.unwrap(), HostExchange::Idle));
        let update = bounded(reading).await.unwrap().unwrap();
        assert_eq!(serde_json::to_value(update).unwrap()["append"], "count=3");

        let (terminal, edit) = call(send(2, false, json!({"kind":"end"})).await.unwrap(), "script");
        assert_eq!(edit["transient"]["data"], "count=3");
        assert!(apply(terminal, request).await.is_err(), "a preview receipt belongs to its own callback");
        selected["__translation"] = json!("final");
        selected.as_object_mut().unwrap().remove("__draft");
        expected[1] = carrier(&selected);
        let first = patch(1, &expected[1], "7");
        let receipt = apply(terminal, first.clone()).await.unwrap();
        let mut second = count_patch(&harness, 8);
        let vars = &mut second["unitMutations"][0]["value"];
        vars["$flag"] = json!(false);
        vars["preserve"] = json!("changed");
        vars.as_object_mut().unwrap().remove("$old");
        let revision = apply(terminal, second).await.unwrap();
        // The message receipt still belongs to the first write. Replaying it cannot restore the old count.
        assert_eq!(apply(terminal, first).await.unwrap(), receipt);
        assert_eq!(harness.revision(), revision);
        assert_eq!(harness.conversation()["scriptstate"]["$count"], 8);
        assert_eq!(harness.messages(), expected);
        if outcome == Phase::Cancelled {
            commands::cancel(harness.handle(), ticket.clone(), CancelReason::User).await.unwrap();
        } else {
            let edited = answer(terminal, 0, false, if outcome == Phase::Failed { json!(false) } else { edit["text"].clone() });
            assert!(matches!(exchange(Some(terminal), Some(edited)).await.unwrap(), HostExchange::Closed));
        }
        bounded(execute).await.unwrap().unwrap();
        let status = harness.settled(&ticket).await;
        assert_eq!(status.phase, outcome, "{status:?}");
        let saved = harness.conversation();
        let completed = outcome == Phase::Completed;
        assert_eq!(saved["message"].as_array().unwrap().len(), expected.len() + 1);
        assert_eq!(saved["message"][expected.len()]["data"], if completed { "count=8" } else { "count=3" });
        if completed { expected[0]["data"] = json!("false:null"); }
        assert_eq!(saved["message"][1]["responseVariants"]["candidates"][1]["messages"][0], selected, "{outcome:?}");
        assert_eq!(&saved["message"].as_array().unwrap()[..expected.len()], expected.as_slice(), "{outcome:?}");
        let count = if completed { json!("9") } else { json!(8) };
        assert_eq!(saved["scriptstate"], json!({"preserve":"changed","$count":count,"$flag":false}), "{outcome:?}");
    }
}

async fn answer_input(harness: &Harness, ticket: &Ticket, consumer: &str, request: HostExchange, message: &str, value: &str, stop: bool,
    seen: Option<&str>) {
    let (id, dialog) = call(request, "dialog");
    assert_eq!(dialog, json!({"kind":"dialog","type":"input","msg":message,"deferred":true}));
    lua_dialog_part(harness, ticket, consumer, id, None).await;
    assert_eq!(harness.conversation()["scriptstate"].get("$seen").and_then(Value::as_str), seen);
    if stop { commands::cancel(harness.handle(), ticket.clone(), CancelReason::User).await.unwrap(); }
    lua_dialog_part(harness, ticket, consumer, id, Some(json!({"ok":true,"value":value}))).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugin_provider_lua_dialogs_publish_only_terminal_edits_before_the_plugin_reads() {
    for outcome in ["repeat", "new-delta", "stop", "buffered"] {
        let (harness, mut host) = setup_plugin(false, json!({}));
        install_lua(&harness, r#"
            listenEdit("editOutput", function(id, text)
                setChatVar(id, "seen", "[" .. text .. "]")
                local prompt = "Name [" .. text .. "]"
                if text == "again" then prompt = prompt .. " " .. tostring(getChatVar(id, "count")) end
                local name = alertInput(id, prompt):await()
                if name == "late" then alertNormal(id, "answered") end
                local count = getTokens(id, name):await()
                if name == "late" then alertNormal(id, tostring(count)) end
                setChatVar(id, "name", name)
                setChatVar(id, "count", name)
                return "Hello " .. name
            end)
        "#);
        host["pageCalls"] = json!(true);
        host["plugins"]["replacerAfterRequest"] = json!(0);
        host["plugins"]["editOutput"] = json!(1);
        let original = harness.messages().len();
        let ticket = reserve(&harness, host).await;
        let consumer = uuid::Uuid::new_v4().to_string();
        let exchange = |held, part| commands::host_exchange(harness.handle(), ticket.clone(), consumer.clone(), true, held, part, Some(25_000));
        let execute = spawn_execute(&harness, &ticket);
        let (id, _) = call(exchange(None, None).await.unwrap(), "provider");
        let send = |index, chunk, unit| exchange(Some(id), Some(answer(id, index, chunk, unit)));
        let mut transient = None;
        let mut next = if outcome == "buffered" {
            send(0, false, json!({"kind":"success","value":"now"})).await.unwrap()
        } else {
            let nested = || commands::host_exchange(harness.handle(), ticket.clone(), consumer.clone(), false, Some(id), None, Some(25_000));
            let read = |have| tokio::spawn(commands::stream(harness.handle(), ticket.clone(), Some(have), Some(25_000), None));
            assert!(matches!(send(0, true, json!({"kind":"open"})).await.unwrap(), HostExchange::More));
            assert!(matches!(send(1, true, json!({"kind":"delta","value":""})).await.unwrap(), HostExchange::More));
            let reading = read(0.into());
            answer_input(&harness, &ticket, &consumer, nested().await.unwrap(), "Name []", "first", false, None).await;
            let (script, edit) = call(nested().await.unwrap(), "script");
            let status = harness.status(&ticket).await;
            let mut row = json!({"index":original,"chatId":status.message_id,"saying":status.character_id,
                "time":status.message_time.unwrap(),"data":""});
            assert_eq!(edit, json!({"kind":"script","mode":"editoutput","text":"Hello first","transient":row}));
            row["data"] = json!("visible");
            transient = Some(row);
            assert!(harness.conversation()["scriptstate"].get("$name").is_none());
            commands::request_patch(harness.handle(), ticket.clone(), consumer.clone(), script,
                serde_json::from_value(count_patch(&harness, "3")).unwrap()).await.unwrap();
            let edited = answer(script, 0, false, json!("visible"));
            let ack = commands::host_exchange(harness.handle(), ticket.clone(), consumer.clone(), false, Some(id), Some(edited), None).await.unwrap();
            assert!(matches!(ack, HostExchange::Idle));
            let update = serde_json::to_value(bounded(reading).await.unwrap().unwrap()).unwrap();
            assert_eq!(update["append"], "visible", "{outcome}");
            if outcome == "repeat" {
                send(2, false, json!({"kind":"end"})).await.unwrap()
            } else {
                // Another empty delta has the same cumulative text but is a new listener input.
                let delta = if outcome == "stop" { "again" } else { "" };
                assert!(matches!(send(2, true, json!({"kind":"delta","value":delta})).await.unwrap(), HostExchange::More));
                if outcome == "stop" {
                    let reading = read(serde_json::from_value(update["sequence"].clone()).unwrap());
                    answer_input(&harness, &ticket, &consumer, nested().await.unwrap(), "Name [again] 3", "late", true, None).await;
                    // Stop keeps the open question answerable, but the listener shows nothing more.
                    let closed = nested().await.unwrap();
                    assert!(matches!(closed, HostExchange::Cancelled { .. } | HostExchange::Closed), "continued after Stop: {closed:?}");
                    bounded(reading).await.unwrap().unwrap();
                    bounded(execute).await.unwrap().unwrap();
                    assert_eq!(harness.settled(&ticket).await.phase, Phase::Cancelled);
                    assert_eq!(harness.messages().last().unwrap()["data"], "visible");
                    assert!(harness.conversation()["scriptstate"].get("$name").is_none());
                    assert_eq!(harness.conversation()["scriptstate"]["$count"], "3");
                    continue;
                }
                send(3, false, json!({"kind":"end"})).await.unwrap()
            }
        };
        let name = if outcome == "repeat" { "first" } else {
            // A reply that is not streamed stores what its listener wrote before the dialog.
            let (message, seen) = if outcome == "buffered" { ("Name [now]", Some("[now]")) } else { ("Name []", None) };
            answer_input(&harness, &ticket, &consumer, next, message, "final", false, seen).await;
            next = exchange(None, None).await.unwrap();
            "final"
        };
        let (id, edit) = call(next, "script");
        let mut expected = json!({"kind":"script","mode":"editoutput","text":format!("Hello {name}"),"listenerCommitted":true});
        if let Some(row) = transient { expected["transient"] = row; }
        assert_eq!(edit, expected, "{outcome}");
        let conversation = harness.conversation();
        let saved = &conversation["scriptstate"];
        assert_eq!(saved["$name"], name, "{outcome}");
        // A repeated Lua pass predates the plugin write. A new delta runs the listener again.
        let count = if outcome == "repeat" { "3" } else { name };
        assert_eq!(saved["$count"], count, "{outcome}");
        assert_eq!(harness.messages().len(), original, "{outcome}");
        let reply = answer(id, 0, false, saved["$name"].clone());
        assert!(matches!(exchange(Some(id), Some(reply)).await.unwrap(), HostExchange::Closed));
        bounded(execute).await.unwrap().unwrap();
        assert_eq!(harness.settled(&ticket).await.phase, Phase::Completed);
        assert_eq!(harness.messages().last().unwrap()["data"], name, "{outcome}");
        assert_eq!(harness.conversation()["scriptstate"]["$count"], count, "{outcome}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugin_provider_continues_the_user_row_without_retrying_an_implicit_stream() {
    for (delta, error) in [(None, false), (None, true), (Some("first"), false), (Some("first"), true), (Some(""), false)] {
        let mut data = fixture();
        data["messages"].as_array_mut().unwrap().last_mut().unwrap()["generationInfo"] = json!({"stageTiming":{"stage1":2,"stage2":3}});
        let (harness, mut host) = setup_plugin_card(false, json!({}), data);
        if delta.is_none() { host["plugins"]["editOutput"] = json!(1); }
        let mut expected = harness.messages();
        let mut request = harness.reserve_request();
        request["host"] = host;
        request["intent"] = json!({"kind":"continue"});
        let reservation = harness.reserve_request_value(request).await.unwrap();
        let Reservation::Ticket { ticket, .. } = reservation else { panic!("plugin Continue: {reservation:?}"); };
        let consumer = uuid::Uuid::new_v4().to_string();
        let exchange = |held, part| commands::host_exchange(harness.handle(), ticket.clone(), consumer.clone(), true, held, part, Some(25_000));
        let execute = spawn_execute(&harness, &ticket);
        let (id, provider) = call(exchange(None, None).await.unwrap(), "provider");
        assert_eq!(provider["name"], "fixture");
        let send = |index, chunk, unit| exchange(Some(id), Some(answer(id, index, chunk, unit)));
        assert!(matches!(send(0, true, json!({"kind":"open","provider":named(None)})).await.unwrap(), HostExchange::More));
        if let Some(text) = delta {
            assert!(matches!(send(1, true, json!({"kind":"delta","value":text})).await.unwrap(), HostExchange::More));
            let live = harness.wait_until(&ticket, |status| status.streaming || status.phase.terminal()).await;
            assert!(live.streaming, "delta={delta:?} error={error}: {:?}", live.failure);
            assert_eq!(live.continued_message_id.as_deref(), Some("message-c"));
            let update = bounded(commands::stream(harness.handle(), ticket.clone(), Some(0.into()), Some(25_000), None)).await.unwrap();
            let data = if text.is_empty() { "Second question." } else { "Second question. first" };
            assert_eq!(serde_json::to_value(update).unwrap()["append"], data);
            expected.last_mut().unwrap()["data"] = json!(data);
        }
        let terminal = if error { json!({"kind":"error","value":"stream error"}) } else { json!({"kind":"end","provider":named(Some("synthetic-model"))}) };
        let response = send(if delta.is_some() { 2 } else { 1 }, false, terminal).await.unwrap();
        assert!(matches!(response, HostExchange::Closed), "delta={delta:?} error={error}: unexpected call {response:?}");
        bounded(execute).await.unwrap().unwrap();
        let status = harness.settled(&ticket).await;
        assert_eq!(status.phase, if error { Phase::Failed } else { Phase::Completed }, "delta={delta:?} error={error}: {:?}", status.failure);
        if error { assert_eq!(status.failure.as_ref().unwrap().field.as_deref(), Some("stream-reply")); }
        assert_eq!(bounded(harness.execute(&ticket)).await.phase, status.phase);
        let messages = harness.messages();
        let (tail, stored) = (expected.last_mut().unwrap(), messages.last().unwrap());
        // A stream without a value adds only its times and its provider to the information of the message.
        if delta.is_none() && !error {
            let info = &mut tail["generationInfo"];
            info["pluginProvider"] = named(Some("synthetic-model"));
            for stage in ["stage3", "stage4"] {
                let time = &stored["generationInfo"]["stageTiming"][stage];
                assert!(time.is_u64(), "{stage}: {stored}");
                info["stageTiming"][stage] = time.clone();
            }
        }
        if delta.is_some() {
            assert!(stored["generationInfo"]["generationId"].is_string(), "delta={delta:?} error={error}");
            tail["generationInfo"] = stored["generationInfo"].clone();
            tail["promptInfo"] = json!({});
        }
        assert_eq!(messages, expected, "delta={delta:?} error={error}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugin_provider_checks_both_modes_and_reports_parameter_failure_without_dispatching_a_callback() {
    let (harness, host) = setup_plugin(false, json!({"seperateParametersEnabled":true,"seperateParameters":{}}));
    let ticket = reserve(&harness, host).await;
    let execute = spawn_execute(&harness, &ticket);
    let reply = commands::host_exchange(harness.handle(), ticket.clone(), uuid::Uuid::new_v4().to_string(), true, None, None, Some(25_000)).await.unwrap();
    assert!(matches!(reply, HostExchange::Closed), "{reply:?}");
    bounded(execute).await.unwrap().unwrap();
    let status = harness.settled(&ticket).await;
    assert_eq!(status.phase, Phase::Failed);
    assert_eq!(status.failure.unwrap().sdk_message.as_deref(), Some("Plugin Error from legacy: {}"));
}
