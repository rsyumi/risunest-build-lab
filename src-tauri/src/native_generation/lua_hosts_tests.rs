//! Host functions of Lua scripts during a send.
use super::loopback::{serve, Reply, Server};
use super::{finish, gated, output_harness, phase, reply, stream_line, Harness, USER_AGENT};
use super::plugin_editoutput::{self, next_call};
use crate::native_generation::{aux_request::tests::plugin_capture, cbs::PluginCapture, commands::{self, Reservation},
    host_port::{HostAnswerPart, HostExchange, HostPort}, operation::{Phase, Ticket}, redraw::Redraws};
use crate::persistent_store::commands::PersistentStoreState;
use serde_json::{json, Value};
use std::{sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex}, time::Duration};
use tauri::Manager;
use tokio::sync::Notify;

type Asked = Arc<Mutex<Vec<Option<Value>>>>;

fn observe_redraws(harness: &mut Harness) -> Asked {
    let asked = Asked::default();
    let sink = asked.clone();
    harness.host = harness.host.clone().with_redraw(Arc::new(move |row| sink.lock().unwrap().push(row)));
    asked
}

#[tokio::test]
async fn the_scripts_of_a_send_ask_for_the_redraws_typescript_makes() {
    let cases: Value = serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/lua/redraws.cases.json")).unwrap();
    let oracle: Value = serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/lua/redraws.expected.json")).unwrap();
    let rows = json!([{"role":"user","data":"First question.","chatId":"message-a"}, {"role":"char","data":"First answer.","chatId":"message-b"},
        {"role":"user","data":"Second question.","chatId":"message-c"}]);
    for (case, record) in cases["cases"].as_array().unwrap().iter().zip(oracle["cases"].as_array().unwrap()) {
        let (id, expected) = (&case["id"], &record["result"]);
        assert_eq!(id, &record["id"]);
        let server = serve(vec![reply(r#""Reply.""#, None)]).await;
        let mut harness = output_harness(&server.origin, &json!({"messages":rows,"conversation":{"scriptstate":{}},
            "character":{"triggerscript":case["triggers"]}}));
        let asked = observe_redraws(&mut harness);
        let ready = harness.ready().await;
        let execution = finish(harness.execute(ready)).await;
        assert_eq!(phase(&execution), Phase::Completed, "{id}: {:?}", execution.diagnostic);
        assert_eq!(json!(*asked.lock().unwrap()), expected["redraws"], "{id}");
        let stored = harness.conversation();
        assert_eq!(stored["scriptstate"], expected["scriptstate"], "{id}");
        let texts: Vec<&Value> = stored["message"].as_array().unwrap().iter().map(|row| &row["data"]).collect();
        let expected = expected["messages"].as_array().unwrap();
        assert_eq!(texts[..expected.len()], expected.iter().collect::<Vec<_>>(), "{id}");
    }
}

/// Answers of the synthetic Ollama and OpenAI-compatible servers, as the recorded reply makes TypeScript see them.
fn model_reply(answer: &Value, chat: bool) -> Reply {
    if let Some(error) = answer["throw"].as_str() {
        return Reply::Respond { status: "500 Internal Server Error", body: json!({"error":error}).to_string().into_bytes() };
    }
    if let Some(texts) = answer["stream"].as_array() {
        let mut sent = 0;
        return Reply::Stream(texts.iter().enumerate().map(|(index, text)| {
            let text = text.as_str().unwrap();
            let part = &text[std::mem::replace(&mut sent, text.len())..];
            (stream_line(&json!({"message":{"content":part},"done":index + 1 == texts.len()})), None)
        }).collect());
    }
    if let Some(error) = answer["fail"].as_str() {
        let message = error.strip_prefix("Error: error in request:").unwrap();
        return Reply::Respond { status: "400 Bad Request", body: json!({"error":{"message":message}}).to_string().into_bytes() };
    }
    if chat { return reply(&answer["text"].to_string(), None); }
    Reply::Respond { status: "200 OK", body: json!({"choices":[{"message":{"role":"assistant","content":answer["text"]}}]}).to_string().into_bytes() }
}

fn sent(server: &Server) -> Vec<Value> {
    server.requests().iter().map(|request| serde_json::from_slice(&request.body).unwrap()).collect()
}

/// `LLM` and `simpleLLM` ask the main model, a synthetic Ollama. `axLLM` asks the auxiliary one, a compatible server.
#[tokio::test]
async fn the_scripts_of_a_send_ask_models_and_read_the_replies_as_typescript_does() {
    use crate::native_media::SendMedia;
    use base64::{engine::general_purpose::STANDARD, Engine};

    commands::host_init(USER_AGENT).unwrap();
    let cases: Value = serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/lua/models.cases.json")).unwrap();
    let oracle: Value = serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/lua/models.expected.json")).unwrap();
    let mut different = Vec::new();
    for (case, record) in cases["cases"].as_array().unwrap().iter().zip(oracle["cases"].as_array().unwrap()) {
        let (id, expected) = (&case["id"], &record["result"]);
        assert_eq!(id, &record["id"]);
        let (mut chat, mut auxiliary) = (Vec::new(), Vec::new());
        for (answer, request) in case["replies"].as_array().unwrap().iter().zip(expected["requests"].as_array().unwrap()) {
            let main = request["mode"] == "model";
            if main { &mut chat } else { &mut auxiliary }.push(model_reply(answer, main));
        }
        let first = if case["mode"] == "start" { chat.len() } else { 0 };
        chat.insert(first, reply(r#""Reply.""#, None));
        let (chat, auxiliary) = (serve(chat).await, serve(auxiliary).await);
        let mut harness = output_harness(&chat.origin, &json!({"messages":[{"role":"user","data":"First question.","chatId":"message-a"}],
            "conversation":{"scriptstate":{}}, "root":{"autofillRequestUrl":false},
            "preset":{"subModel":"reverse_proxy","customAPIFormat":0,"customProxyRequestModel":"synthetic-proxy",
                "forceReplaceUrl":format!("{}/fixture/custom", auxiliary.origin)},
            "character":{"triggerscript":case["triggers"],"lowLevelAccess":case.get("lowLevelAccess").unwrap_or(&json!(true))}}));
        let (inlays, attached) = (case["inlays"].clone(), Arc::new(Mutex::new(Vec::new())));
        let attach = attached.clone();
        harness.host.inlays = Some(Arc::new(move |key, _, settings, _, _| {
            assert!(settings.original, "a script sends the image as it is stored");
            let Some(inlay) = inlays.get(key) else { return Ok(SendMedia::Missing); };
            let data = inlay["data"].as_str().unwrap();
            attach.lock().unwrap().push(data.to_owned());
            let bytes = STANDARD.decode(data.rsplit(',').next().unwrap()).unwrap();
            Ok(SendMedia::Stored { kind: "image".into(), mime: "image/png".into(), bytes, width: inlay["width"].as_i64(), height: inlay["height"].as_i64() })
        }));
        let ready = harness.ready().await;
        let execution = finish(harness.execute(ready)).await;
        assert_eq!(phase(&execution), Phase::Completed, "{id}: {:?}", execution.diagnostic);
        let (mut chat, mut auxiliary) = (sent(&chat), sent(&auxiliary));
        chat.remove(first);
        let requests: Vec<Value> = expected["requests"].as_array().unwrap().iter().map(|request| {
            let from = if request["mode"] == "model" { &mut chat } else { &mut auxiliary };
            let body = if from.is_empty() { Value::Null } else { from.remove(0) };
            let messages: Vec<Value> = body["messages"].as_array().into_iter().flatten()
                .map(|message| json!({"role":message["role"], "content":message["content"]})).collect();
            json!({"streaming":body["stream"], "messages":messages})
        }).collect();
        assert!(chat.is_empty() && auxiliary.is_empty(), "{id} sent more requests: {chat:?} {auxiliary:?}");
        let recorded: Vec<Value> = expected["requests"].as_array().unwrap().iter().map(|request| {
            let messages: Vec<Value> = request["messages"].as_array().unwrap().iter()
                .map(|message| json!({"role":message["role"], "content":message["content"]})).collect();
            json!({"streaming":request["streaming"][0], "messages":messages})
        }).collect();
        // Neither format of these cases sends an image, so the reads stand for the attachments.
        let images: Vec<&str> = expected["requests"].as_array().unwrap().iter().flat_map(|request| request["messages"].as_array().unwrap())
            .flat_map(|message| message["multimodals"].as_array().into_iter().flatten()).map(|image| image["base64"].as_str().unwrap()).collect();
        assert_eq!(*attached.lock().unwrap(), images, "{id}");
        let stored = harness.conversation();
        let texts: Vec<&Value> = stored["message"].as_array().unwrap().iter().map(|row| &row["data"]).collect();
        let kept = expected["messages"].as_array().unwrap();
        let actual = json!({"requests":requests,"scriptstate":stored["scriptstate"],"messages":texts[..kept.len()]});
        let expected = json!({"requests":recorded,"scriptstate":expected["scriptstate"],"messages":kept});
        if actual != expected { different.push(format!("{id}\n  actual   {actual}\n  expected {expected}")); }
    }
    assert!(different.is_empty(), "{} differences\n{}", different.len(), different.join("\n"));
}

#[tokio::test]
async fn a_script_attaches_the_inlays_of_its_messages_for_a_model_that_takes_images() {
    use crate::native_media::SendMedia;

    commands::host_init(USER_AGENT).unwrap();
    let auxiliary = serve(vec![model_reply(&json!({"text":"A cat."}), false)]).await;
    let server = serve(vec![reply(r#""Reply.""#, None)]).await;
    let mut harness = output_harness(&server.origin, &json!({"root":{"autofillRequestUrl":false},
        "preset":{"subModel":"reverse_proxy","customAPIFormat":0,"customProxyRequestModel":"synthetic-proxy",
            "forceReplaceUrl":format!("{}/fixture/custom", auxiliary.origin)},
        "character":{"lowLevelAccess":true,"triggerscript":[{"comment":"","type":"start","conditions":[],"effect":[{"type":"triggerlua","code":
            "onStart = async(function(id) setChatVar(id, 'seen', axLLM(id, {{ role = 'user', content = 'See {{inlay::first}}.' }}, true).result) end)"}]}]}}));
    harness.host.inlays = Some(Arc::new(|_, _, _, _, _| Ok(SendMedia::Stored { kind: "image".into(), mime: "image/png".into(),
        bytes: vec![0, 1, 2], width: Some(2), height: Some(1) })));
    let ready = harness.ready().await;
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
    let content = &sent(&auxiliary)[0]["messages"][0]["content"];
    assert_eq!((&content[0]["image_url"]["url"], &content[1]["text"]), (&json!("data:image/png;base64,AAEC"), &json!("See .")));
    assert_eq!(harness.conversation()["scriptstate"]["$seen"], "A cat.");
}

/// The first text a stream shows. Its listeners run for a page that waits for the text.
async fn first_text(harness: &Harness, ticket: &Ticket) -> String {
    let live = super::owner::stream_output(&super::owner::scope(&harness.store).unwrap(), ticket).unwrap();
    live.read(Some(0), Duration::from_secs(20), None).await;
    super::live_text(&live).await.to_string()
}

// The previews of a stream store nothing, so only the pass that stores the reply asks.
#[tokio::test]
async fn a_streamed_listener_asks_for_a_redraw_once_with_its_writes() {
    let gate = Arc::new(Notify::new());
    let server = serve(vec![Reply::Stream(vec![
        (stream_line(&json!({"message":{"content":"First"},"done":false})), None),
        (stream_line(&json!({"message":{"content":" reply."},"done":true})), Some(gate.clone())),
    ])]).await;
    let mut harness = output_harness(&server.origin, &json!({"root":{"useStreaming":true},"character":{"triggerscript":[
        {"comment":"","type":"manual","conditions":[],"effect":[{"type":"triggerlua","code":
            "listenEdit('editOutput', function(id, value) setChatVar(id, 'seen', value) reloadChat(id, 3) return value .. ' Edited.' end)"}]}]}}));
    let asked = observe_redraws(&mut harness);
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let task = harness.execute(ready);
    server.seen().await;
    assert_eq!(first_text(&harness, &ticket).await, "First Edited.");
    assert_eq!(*asked.lock().unwrap(), []);
    gate.notify_one();
    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
    assert_eq!(*asked.lock().unwrap(), [Some(json!(3))]);
    assert_eq!(harness.conversation()["scriptstate"]["$seen"], "First reply.");
}

// The previews read what their own pass wrote. The store gets the writes of the pass over the final text, once.
#[tokio::test]
async fn a_streamed_listener_stores_its_record_writes_with_the_final_text() {
    let gate = Arc::new(Notify::new());
    let server = serve(vec![Reply::Stream(vec![
        (stream_line(&json!({"message":{"content":"First"},"done":false})), None),
        (stream_line(&json!({"message":{"content":" reply."},"done":true})), Some(gate.clone())),
    ])]).await;
    let mut harness = output_harness(&server.origin, &json!({"root":{"useStreaming":true},"character":{"triggerscript":[
        {"comment":"","type":"manual","conditions":[],"effect":[{"type":"triggerlua","code":
            "listenEdit('editOutput', function(id, value) local before = getDescription(id) setDescription(id, before .. '|' .. value) \
                setName(id, 'Renamed') upsertLocalLoreBook(id, 'note', value, {}) setBackgroundEmbedding(id, value) \
                return value .. ' ' .. getName(id) end)"}]}]}}));
    let before = harness.store.read_character("character", None).unwrap().unwrap().value;
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let task = harness.execute(ready);
    server.seen().await;
    assert_eq!(first_text(&harness, &ticket).await, "First Renamed");
    assert_eq!(harness.store.read_character("character", None).unwrap().unwrap().value["desc"], before["desc"]);
    gate.notify_one();
    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
    let after = harness.store.read_character("character", None).unwrap().unwrap().value;
    assert_eq!(after["desc"], format!("{}|First reply.", before["desc"].as_str().unwrap()));
    assert_eq!((&after["name"], &after["backgroundHTML"]), (&json!("Renamed"), &json!("First reply.")));
    let stored = harness.conversation();
    assert_eq!(stored["message"].as_array().unwrap().last().unwrap()["data"], "First reply. Renamed");
    let lore = stored["localLore"].as_array().unwrap();
    assert_eq!(lore.iter().filter(|entry| entry["comment"] == "note").map(|entry| &entry["content"]).collect::<Vec<_>>(), ["First reply."]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_status_of_a_send_names_the_redraws_its_page_has_not_seen() {
    let release = Arc::new(Notify::new());
    let server = serve(vec![gated(&release, reply(r#""Reply.""#, None))]).await;
    let harness = output_harness(&server.origin, &json!({"character":{"triggerscript":[{"comment":"","type":"start","conditions":[],"effect":[
        {"type":"triggerlua","code":"function onStart(id) reloadDisplay(id) reloadChat(id, 0) end"}]},
        {"comment":"","type":"output","conditions":[],"effect":[{"type":"v2UpdateChatAt","index":"3","indent":0},{"type":"v2UpdateGUI","indent":0}]}]}}));
    let app = crate::test_app::mock_app();
    app.manage(PersistentStoreState::with_test_store(harness.store.open_native_job_store().unwrap()));
    commands::host_init(USER_AGENT).unwrap();
    let handle = || app.handle().clone();
    let target = &harness.intent.target;
    let request = serde_json::from_value(json!({"characterId":"character","conversationId":"conversation","effectivePresetId":"preset-a",
        "expectedRevision":target.expected_revision,"libraryIdentity":target.library_identity,"bindingAuthority":target.binding_authority,
        "intent":{"kind":"ordinary"},"host":{"timeZone":{"transitions":[[0,0]],"end":8_640_000_000_000_000_i64},"regexExcluded":false}})).unwrap();
    let reservation = commands::reserve(handle(), request).await.unwrap();
    let Reservation::Ticket { ticket, .. } = reservation else { panic!("{reservation:?}") };
    let sending = tokio::spawn(commands::execute(handle(), ticket.clone()));
    server.seen().await;
    let issued = commands::status(handle(), ticket.clone(), None).await.unwrap();
    assert_eq!(serde_json::to_value(&issued).unwrap()["redraw"], json!({"count":2,"rows":[null,0]}));

    // A page that read the status before the redraws does not wait for another change.
    let mut earlier = issued.clone();
    earlier.redraw = Redraws::default();
    let waiting = commands::observe_status_wait(&ticket);
    tokio::select! {
        biased;
        _ = waiting.notified() => panic!("missed the redraws and entered the long poll"),
        status = commands::status_after(handle(), ticket.clone(), Some(commands::MAX_STATUS_WAIT_MS), Some((&earlier).into())) => assert_eq!(status.unwrap().redraw, issued.redraw),
    }
    release.notify_one();
    let settled = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let status = commands::status(handle(), ticket.clone(), Some(1_000)).await.unwrap();
            if status.phase.terminal() { break status; }
        }
    }).await.expect("the send did not settle");
    sending.await.unwrap().unwrap();
    assert_eq!(settled.phase, Phase::Completed, "{:?}", settled.failure);
    assert_eq!(serde_json::to_value(&settled).unwrap()["redraw"], json!({"count":4,"rows":[0,"3",null]}));
}

#[tokio::test]
async fn scripts_that_build_names_edit_the_reply_and_move_messages_and_a_module_writes_a_record() {
    let server = serve(vec![reply(r#""Reply.""#, None)]).await;
    let lua = |code: &str| json!({"comment":"","type":"manual","conditions":[],"effect":[{"type":"triggerlua","code":code}]});
    let mut harness = output_harness(&server.origin, &json!({
        "root":{"enabledModules":["writer"],"modules":[{"id":"writer","name":"Writer","trigger":[
            lua("_G['on' .. 'Output'] = function(id) removeChat(id, 0) setDescription(id, 'after ' .. getChat(id, -1).data) end")]}]},
        "character":{"triggerscript":[
            lua("listenEdit('edit' .. 'Output', function(id, value) return value end) \
                editOutputFuncs[#editOutputFuncs + 1] = function(id, value) return value .. ' Put.' end"),
            lua("for _, mode in ipairs({ 'Request', 'Output' }) do listenEdit('edit' .. mode, function(id, value) \
                if type(value) == 'table' then value[#value].content = value[#value].content .. ' Asked.' return value end \
                return value .. ' Built.' end) end")]}}));
    let before = harness.messages();
    let ready = harness.ready().await;
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
    let request: Value = serde_json::from_slice(&server.requests()[0].body).unwrap();
    assert!(request["messages"].as_array().unwrap().last().unwrap()["content"].as_str().unwrap().ends_with(" Asked."), "{request}");
    let (reply, rest) = harness.messages().split_last().map(|(reply, rest)| (reply.clone(), rest.to_vec())).unwrap();
    assert_eq!((&reply["data"], rest), (&json!("Reply. Put. Built."), before[1..].to_vec()));
    assert_eq!(harness.store.read_character("character", None).unwrap().unwrap().value["desc"], "after Reply. Put. Built.");
}

// A page that goes before the call or during it ends the script there, with the reply stored.
#[tokio::test]
async fn an_output_handler_asks_a_plugin_model_of_the_page() {
    plugin_model_after_the_reply(json!([{"type":"triggerlua","code":
        "onOutput = async(function(id) local ok, answer = pcall(axLLM, id, {{ role = 'user', content = getChatData(id, -1) }}, true) \
            setChat(id, -1, ok and answer.success and answer.result or 'Caught.') end)"}])).await;
}

#[tokio::test]
async fn an_output_trigger_asks_a_plugin_model_of_the_page() {
    plugin_model_after_the_reply(json!([
        {"type":"v2RunLLM","model":"submodel","value":"Rewrite {{lastmessage}}","valueType":"value","outputVar":"answer","indent":0},
        {"type":"v2ModifyChat","index":"{{lastmessageid}}","indexType":"value","value":"answer","valueType":"var","indent":0}])).await;
}

#[tokio::test]
async fn a_script_gives_the_default_of_a_dialog_and_the_options_of_an_image() {
    let cases: Value = serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/lua/host-options.cases.json")).unwrap();
    let oracle: Value = serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/lua/host-options.expected.json")).unwrap();
    commands::host_init(USER_AGENT).unwrap();
    for (case, record) in cases["cases"].as_array().unwrap().iter().zip(oracle["cases"].as_array().unwrap()) {
        let (id, expected) = (&case["id"], &record["result"]);
        assert_eq!(id, &record["id"]);
        let server = serve(vec![reply(r#""Reply.""#, None)]).await;
        let mut harness = output_harness(&server.origin, &json!({"conversation":{"scriptstate":{}}, "character":{"lowLevelAccess":case["lowLevelAccess"],
            "triggerscript":[{"comment":"","type":"output","conditions":[],"effect":[{"type":"triggerlua","code":case["code"]}]}]}}));
        harness.intent.host.as_mut().unwrap().page_calls = true;
        let mut ready = harness.ready().await;
        let port = Arc::new(HostPort::for_page(Arc::default()));
        ready.attach_host_port(|| Some(port.clone()));
        let task = harness.execute(ready);
        let (page, mut delivered, mut calls) = (uuid::Uuid::new_v4(), None, Vec::new());
        for answer in case["answers"].as_array().unwrap() {
            let (call_id, call) = next_call(&port, page, &mut delivered).await;
            let option = |name: &str| call["options"].get(name).cloned().unwrap_or_default();
            let (shown, answer) = if call["kind"] == "image" {
                let answer = match answer {
                    Value::String(key) => json!({"ok":true,"value":format!("{{{{inlay::{key}}}}}")}),
                    Value::Bool(_) => json!({"ok":true,"value":"Error: Image generation failed"}),
                    thrown => json!({"ok":false,"message":thrown["throw"]}),
                };
                // The page writes an inlay only for a generated image.
                let name = if answer["value"].as_str().is_some_and(|value| value.starts_with("{{")) { option("name") } else { Value::Null };
                (json!({"kind":"image","prompt":call["prompt"],"negative":call["negative"],"orientation":call["orientation"],
                    "characters":option("characters"),"use_coords":option("use_coords"),"name":name}), answer)
            } else {
                assert_eq!(call["kind"], "dialog", "{id}");
                (json!({"kind":call["type"],"msg":call["msg"],"default":call["default"].as_str().unwrap_or_default()}), json!({"ok":true,"value":answer}))
            };
            assert_ne!(call.get("options"), Some(&json!({})), "{id}");
            calls.push(shown);
            if call["deferred"] == true {
                let opened = serde_json::from_value(json!({"id":call_id,"index":0,"last":true,"opened":true,"text":""})).unwrap();
                port.exchange(page, true, Some(call_id), Some(opened), Duration::ZERO).await.unwrap();
            }
            delivered = plugin_editoutput::answer(&port, page, call_id, &answer.to_string()).await;
        }
        let execution = finish(task).await;
        assert_eq!(phase(&execution), Phase::Completed, "{id}: {:?}", execution.diagnostic);
        assert_eq!(json!({"calls":calls,"result":harness.conversation()["scriptstate"]["$result"]}), *expected, "{id}");
    }
}

async fn plugin_model_after_the_reply(effects: Value) {
    commands::host_init(USER_AGENT).unwrap();
    for (case, units) in [
        ("text", vec![json!({"kind":"success","value":"From a plugin."})]),
        ("stream", vec![json!({"kind":"open"}), json!({"kind":"delta","value":"From "}), json!({"kind":"delta","value":"a plugin."}), json!({"kind":"end"})]),
        ("lost", Vec::new()), ("lost during", vec![json!({"kind":"open"}), json!({"kind":"delta","value":"From "})]),
    ] {
        let release = Arc::new(Notify::new());
        let server = serve(vec![gated(&release, reply(r#""Reply.""#, None))]).await;
        let mut harness = output_harness(&server.origin, &json!({"preset":{"subModel":"pluginmodel:::synthetic"},
            "character":{"lowLevelAccess":true,"triggerscript":[{"comment":"","type":"output","conditions":[],"effect":effects}]}}));
        let host = harness.intent.host.as_mut().unwrap();
        host.page_calls = true;
        let providers = plugin_capture("provider").aux_providers;
        host.plugins = Some(PluginCapture { settled: true, script_providers: providers.clone(), aux_providers: providers, ..Default::default() });
        let mut ready = harness.ready().await;
        let reset = Arc::new(AtomicBool::new(false));
        let port = Arc::new(HostPort::for_page(reset.clone()));
        ready.attach_host_port(|| Some(port.clone()));
        let task = harness.execute(ready);
        server.seen().await;
        reset.store(case == "lost", Ordering::Release);
        release.notify_one();
        let page = uuid::Uuid::new_v4();
        if !units.is_empty() {
            let (id, call) = next_call(&port, page, &mut None).await;
            assert_eq!((&call["kind"], &call["name"], &call["followUp"], &call["collectStream"], call.get("preparing")),
                (&json!("provider"), &json!("synthetic"), &json!(true), &json!(true), None), "{case}");
            assert!(call["argument"]["prompt_chat"].to_string().contains("Reply."), "{case}: {call}");
            assert_eq!(harness.conversation()["message"].as_array().unwrap().last().unwrap()["data"], "Reply.", "{case}");
            for (index, unit) in units.iter().enumerate() {
                let chunk = matches!(unit["kind"].as_str(), Some("open" | "delta"));
                let part: HostAnswerPart = serde_json::from_value(json!({"id":id,"index":index,"last":true,"chunk":chunk,
                    "text":json!({"ok":true,"value":unit}).to_string()})).unwrap();
                let wait = if chunk { Duration::from_secs(20) } else { Duration::ZERO };
                let next = port.exchange(page, true, Some(id), Some(part), wait).await.unwrap();
                assert!(!chunk || matches!(next, HostExchange::More), "{case} {index}: {next:?}");
            }
        }
        if case == "lost during" { port.close(); }
        let execution = finish(task).await;
        let stored = harness.conversation()["message"].as_array().unwrap().last().unwrap()["data"].clone();
        if case.starts_with("lost") {
            assert_eq!((phase(&execution), stored), (Phase::Failed, json!("Reply.")), "{case}: {:?}", execution.diagnostic);
            let diagnostic = execution.diagnostic.unwrap();
            assert_eq!((diagnostic.failure.category.as_str(), diagnostic.failure.detail.as_deref(), diagnostic.failure.stage.as_deref()),
                ("plugin", Some("lost"), Some("output")));
            assert_eq!(diagnostic.message.as_deref().map(String::from_utf16_lossy).as_deref(), Some("Plugin sandbox terminated"));
        } else {
            assert_eq!((phase(&execution), stored), (Phase::Completed, json!("From a plugin.")), "{case}: {:?}", execution.diagnostic);
        }
        assert_eq!(server.requests().len(), 1, "{case}");
    }
}
