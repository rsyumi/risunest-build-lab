//! The TypeScript Send capture supplies the stored records, request bodies and displayed history.
//! Both providers and remote embeddings are served by owned loopback listeners.
use super::*;
use crate::native_generation::{
    emotion_logic, inputs::effective_settings, ollama_transport_tests::generation::loopback as wire,
    owner::CompatibleProvider, owner_tests::{buffered_oracle, buffered_oracle_database}, preparation_owner,
};
use crate::persistent_store::generation::preparation_tests::stored;
use risunest_ir::{rng::Tape, Text};
use std::sync::Arc;

// Only the post-output classifier needs MiniLM. There is no local preparation exchange.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn emotion_only_minilm_uses_the_page_after_commit() {
    use crate::native_generation::host_port::HostExchange;

    for (model, reject) in [("MiniLM", false), ("MiniLM", true), ("MiniLMGPU", false)] {
        let server = serve("200 OK", &reply(json!("I smile.")), false).await;
        let harness = setup_character(&server.origin, json!({"emotionProcesser":"embedding","hypaModel":model}), None,
            json!({"viewScreen":"emotion","emotionImages":[["happy","assets/happy.png"],["sad","assets/sad.png"]]}));
        let reservation = harness.reservation_with_host(json!({
            "timeZone":{"transitions":[[0,0]],"end":8_640_000_000_000_000_i64},"regexExcluded":false,
            "localMiniLM":model == "MiniLM","emotionMiniLM":true
        })).await;
        let Reservation::Ticket { ticket, local_embedding: false, .. } = reservation
            else { panic!("emotion-only MiniLM reservation: {reservation:?}") };
        harness.execute(&ticket).await;
        let status = harness.settled(&ticket).await;
        assert_eq!((status.phase, status.output), (Phase::Completed, RouteOutput::Committed));
        assert!(status.emotion_pending && status.emotion_local_embedding && status.emotion_page_calls, "missing post-output MiniLM exchange");
        let committed = harness.messages();
        assert_eq!(committed.last().unwrap()["data"], "I smile.");
        let consumer = uuid::Uuid::new_v4().to_string();
        let exchange = |holding, answer, wait| commands::emotion_host_exchange(harness.handle(), ticket.clone(),
            consumer.clone(), true, holding, answer, wait);
        let task = tokio::spawn(commands::emotion(harness.handle(), ticket.clone(), Some(Vec::new())));
        for (texts, vectors) in [
            (json!(["emotion:happy","emotion:sad"]), vec![vec![1.0], vec![0.0]]),
            (json!(["I smile."]), vec![vec![1.0]]),
        ] {
            let offered = exchange(None, None, Some(25_000)).await.unwrap();
            let HostExchange::Call { id, .. } = offered else { panic!("expected MiniLM: {offered:?}") };
            assert_eq!(json!(offered)["call"], json!({"kind":"embed","model":model,"texts":texts,"finishOnStop":true}));
            let response = if reject { json!({"ok":false,"message":"Synthetic MiniLM failure."}) }
                else { trigger_similarity::answer(&vectors) };
            let answer = serde_json::from_value(json!({"id":id,"index":0,"last":true,"text":response.to_string()})).unwrap();
            exchange(Some(id), Some(answer), None).await.unwrap();
            if reject { break; }
        }
        let outcome = bounded(task).await.unwrap().unwrap();
        if reject {
            assert!(outcome.thrown, "embedding failure must propagate");
            assert_eq!(outcome.error.as_deref(), Some("Synthetic MiniLM failure."));
        } else {
            assert_eq!(json!(outcome), json!({"name":"happy"}));
        }
        assert!(matches!(exchange(None, None, None).await.unwrap(), HostExchange::Closed));
        assert_eq!(harness.messages(), committed);
        assert_eq!(server.requests(), 1);
    }
}

fn choices(content: &Value) -> Value {
    json!({"choices":[{"index":0,"message":{"role":"assistant","content":content},"finish_reason":"stop"}]})
}

fn ok(body: Value) -> wire::Reply {
    wire::respond("200 OK", &[("Content-Type","application/json")], vec![serde_json::to_vec(&body).unwrap()], wire::End::Finish)
}

// Use the same classifier as the command with a pinned shuffle and the provider pointed at loopback.
async fn classify(database: &Value, case: &Value, recent: &[String], server: &wire::Server) -> (Option<String>, usize) {
    let (_directory, mut store, intent) = stored(database);
    let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
    let mut plan = emotion_logic::screen(&snapshot, &effective_settings(&snapshot).unwrap(), USER_AGENT).unwrap();
    let CompatibleProvider::OpenAiCompatible(config) = plan.aux_mut().provider_mut().unwrap() else { panic!("expected GPT") };
    config.set_direct_test_url(format!("{}/v1/chat/completions", server.origin));
    let operation = preparation_owner::admit(Arc::new(())).unwrap();
    let text = Text::from_str(case["reply"].as_str().unwrap(), operation.budget()).unwrap();
    let names: Vec<String> = serde_json::from_value(case["names"].clone()).unwrap();
    let mut tape = Tape::new(serde_json::from_value(case["tape"].clone()).unwrap());
    let name = bounded(plan.run(&text, &names, recent, &mut tape, &operation, None)).await.unwrap();
    (name, tape.consumed())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn emotion_view_replays_the_typescript_send() {
    let (source, expected) = buffered_oracle(
        include_bytes!("../../../tests/fixtures/rust-core/emotion/send.cases.json"),
        include_bytes!("../../../tests/fixtures/rust-core/emotion/send.expected.json"),
    );
    let cases = source["cases"].as_array().unwrap();
    assert!(!cases.is_empty());
    for (case, record) in cases.iter().zip(expected["cases"].as_array().unwrap()) {
        let id = case["id"].as_str().unwrap();
        assert_eq!(record["id"], id);
        let result = &record["result"];
        let server = wire::serve(|_, _| {
            let mut replies = vec![ok(choices(&case["reply"]))];
            if let Some(answer) = case.get("answer") { replies.push(ok(choices(answer))); }
            for batch in case["vectors"].as_array().into_iter().flatten() {
                let data = batch.as_array().unwrap().iter().enumerate().map(|(index, vector)|
                    json!({"index":index,"embedding":vector})).collect::<Vec<_>>();
                replies.push(ok(json!({"data":data})));
            }
            replies
        }).await;
        let mut database = buffered_oracle_database(&expected["cases"][0]["result"], result, &server.origin);
        if case.get("vectors").is_some() {
            assert_eq!(database["hypaModel"], "custom");
            database["hypaCustomSettings"]["url"] = json!(format!("{}/v1/embeddings", server.origin));
        }
        let mut root = database.clone();
        let character = root.as_object_mut().unwrap().remove("characters").unwrap()[0].take();
        let preset = root.as_object_mut().unwrap().remove("botPresets").unwrap()[0].take();
        let harness = setup_database(root, preset, character);
        harness.app.manage(commands::OpenAiTestUrl(format!("{}/v1/chat/completions", server.origin)));
        let before = harness.messages();
        let ticket = harness.reserve().await;
        harness.execute(&ticket).await;
        let status = harness.settled(&ticket).await;
        assert_eq!((status.phase, status.output), (Phase::Completed, RouteOutput::Committed), "{id}: {:?}", status.failure);
        let rows = harness.messages();
        assert_eq!(rows.len(), before.len() + 1, "{id}");
        assert_eq!(&rows[..before.len()], before, "{id}");
        assert_eq!(rows.last().unwrap()["data"], result["stored"], "{id}");
        assert_eq!(server.requests().len(), 1, "{id}: early classification");
        let mut history: Vec<String> = serde_json::from_value(case["recentEmotions"].clone()).unwrap();
        let recent = history.clone();
        if history.len() > 4 { history.remove(0); }
        let (name, draws) = if case.get("answer").is_some() {
            assert!(status.emotion_pending, "{id}: missing classifier");
            commands::emotion(harness.handle(), ticket.clone(), None).await.unwrap();
            classify(&database, case, &history, &server).await
        } else if case.get("vectors").is_some() {
            assert!(status.emotion_pending, "{id}: missing embedding");
            let outcome = bounded(commands::emotion(harness.handle(), ticket.clone(), Some(recent))).await.unwrap();
            assert!(!outcome.cancelled && outcome.error.is_none(), "{id}: {outcome:?}");
            (outcome.name, 0)
        } else {
            assert!(!status.emotion_pending, "{id}: inlay already processed");
            (None, 0)
        };
        assert_eq!(result["draws"], draws, "{id}");
        history.extend(name);
        assert_eq!(json!(history), result["emotions"], "{id}: displayed history");
        let requests = server.requests();
        let sent = result["requests"].as_array().unwrap();
        assert_eq!(requests.len(), sent.len(), "{id}");
        for (index, (actual, expected)) in requests.iter().zip(sent).enumerate() {
            let url = reqwest::Url::parse(expected["url"].as_str().unwrap()).unwrap();
            assert_eq!((actual.method.as_str(), actual.path.as_str()), ("POST", url.path()), "{id}: request {index}");
            let body: Value = serde_json::from_slice(&actual.body).unwrap();
            assert_eq!(body, expected["body"], "{id}: request {index} body");
        }
    }
}

fn rename_scripts(code: &str) -> Value {
    json!([{"type":"manual","comment":"","conditions":[],"effect":[{"type":"triggerlua","code":code}]}])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn emotion_ticket_consumes_the_reply_once_even_after_stop_or_failure() {
    for outcome in ["success", "deferred", "busy", "empty", "failure", "stop", "listener-name", "trigger-name"] {
        let rename = match outcome {
            "listener-name" => Some(("listenEdit('editOutput', function(id, value) setName(id, 'Listener name') return value end)", "Listener name")),
            "trigger-name" => Some(("function onOutput(id) setName(id, 'Trigger name') end", "Trigger name")),
            _ => None,
        };
        let empty = outcome == "empty";
        let response = if empty { ROWLESS_REPLY.to_owned() } else { choices(&json!("I feel great.")).to_string() };
        let primary = serve("200 OK", &response, false).await;
        let classifier = if outcome == "failure" { serve("503 Unavailable", r#"{"error":"classification unavailable"}"#, false).await }
            else if rename.is_some() { serve("200 OK", r#"{"choices":[{"text":"happy"}]}"#, false).await }
            else { serve("200 OK", &reply(json!("happy")), outcome == "stop").await };
        let mut card = fixture();
        card["root"]["openAIKey"] = json!("synthetic-emotion");
        card["root"]["ollamaURL"] = json!(classifier.origin);
        card["preset"]["aiModel"] = json!("gpt4o");
        card["preset"]["subModel"] = json!("ollama-hosted");
        if empty { rowless(&mut card); }
        if outcome == "stop" {
            card["character"]["triggerscript"] = json!([{"type":"request","comment":"","conditions":[],"effect":[
                {"type":"v2SetRequestState","index":"0","indexType":"value","value":"{{dictelement::{{arrayelement::{{userhistory}}::0}}::data}}",
                    "valueType":"value","indent":0}]}]);
        }
        if let Some((code, _)) = rename {
            card["character"]["triggerscript"] = rename_scripts(code);
            card["preset"]["subModel"] = json!("ooba");
            card["preset"]["textgenWebUIBlockingURL"] = json!(format!("{}/api", classifier.origin));
            card["preset"]["instructChatTemplate"] = json!("jinja");
            card["preset"]["JinjaTemplate"] = json!("Character: {{ risu_char }}");
        }
        card["conversation"]["message"] = card["messages"].clone();
        card["character"]["chats"] = json!([card["conversation"]]);
        card["character"]["viewScreen"] = json!("emotion");
        card["character"]["emotionImages"] = json!([["happy","assets/happy.png"]]);
        let harness = setup_database(card["root"].take(), card["preset"].take(), card["character"].take());
        if empty { harness.app.manage(commands::NovelListTestOrigin(primary.origin.clone())); }
        else { harness.app.manage(commands::OpenAiTestUrl(format!("{}/v1/chat/completions", primary.origin))); }
        let readers = || with_store(harness.state(), |store| Ok(store.active_revision_readers())).unwrap();
        let idle = readers();
        if outcome == "stop" {
            let paging = crate::persistent_store::generation::HistoryPaging { complete: 0, tail: 1 };
            with_store_mut(harness.state(), |store| { store.history_paging = paging; Ok(()) }).unwrap();
        }
        let before = harness.messages();
        let ticket = harness.reserve().await;
        if outcome == "deferred" {
            // The output committed, but its acknowledgement was lost.
            commands::wrap_segment(&ticket, 7, Box::new(|store, work| {
                work(store);
                Err(crate::persistent_store::StoreError::CommitBusy)
            }));
        }
        if matches!(outcome, "deferred" | "busy") {
            // Defer either the first resolution of that output or the ordinary settlement.
            commands::wrap_segment(&ticket, 8, Box::new(|_, _| Err(crate::persistent_store::StoreError::CommitBusy)));
        }
        harness.execute(&ticket).await;
        let status = harness.settled(&ticket).await;
        assert_eq!(status.phase, Phase::Completed, "{outcome}: {:?}", status.failure);
        assert_eq!(status.output, if empty { RouteOutput::EmptyChoices } else { RouteOutput::Committed });
        assert!(status.emotion_pending && !status.emotion_page_calls, "{outcome}: classifier should be pending");
        assert_eq!(classifier.requests(), 0, "{outcome}");
        let committed = harness.messages();
        if empty { assert_eq!(committed, before); } else {
            assert_eq!(committed.len(), before.len() + 1);
            assert_eq!(committed.last().unwrap()["data"], "I feel great.");
        }
        let classify = || commands::emotion(harness.handle(), ticket.clone(), Some(vec!["happy".to_owned()]));
        let task = tokio::spawn(classify());
        if outcome == "stop" {
            classifier.requested(1).await;
            assert_eq!(readers(), idle, "the classifier must not pin the database");
            bounded(commands::cancel(harness.handle(), ticket.clone(), CancelReason::User)).await.unwrap();
        }
        let result = bounded(task).await.unwrap().unwrap();
        match outcome {
            "failure" => assert!(result.thrown && result.error.as_ref().is_some_and(|message| !message.is_empty()) &&
                !result.cancelled && result.name.is_none(), "{result:?}"),
            "stop" => assert_eq!(json!(result), json!({"cancelled":true})),
            _ => assert_eq!(json!(result), json!({"name":"happy"})),
        }
        // A lost command result must not let either provider or the output commit run again.
        assert_eq!(harness.execute(&ticket).await.phase, Phase::Completed);
        assert!(!harness.status(&ticket).await.emotion_pending);
        assert!(bounded(classify()).await.unwrap().cancelled, "{outcome}: duplicate classifier accepted");
        assert_eq!(harness.messages(), committed, "{outcome}");
        assert_eq!((primary.requests(), classifier.requests()), (1, 1), "{outcome}");
        let body: Value = serde_json::from_slice(&classifier.bodies()[0]).unwrap();
        if let Some((_, name)) = rename {
            assert_eq!(body["prompt"], format!("Character: {name}"), "{outcome}: classifier input");
        } else {
            if outcome == "stop" { assert_eq!(body["messages"][0]["content"], before[0]["data"], "the request trigger read no old message"); }
            let last = body["messages"].as_array().unwrap().last().unwrap();
            assert_eq!(last["content"], if empty { "" } else { "I feel great." }, "{outcome}: classifier input");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn image_view_uses_the_committed_window_once_and_discards_stale_work() {
    use crate::persistent_store::{ConversationMutation, RootMutation, WorkingSetCommit};

    for case in ["full", "window", "stream-continue", "start-name", "output-name", "external-name",
        "empty", "absent", "edit", "change-provider", "reload",
        "edit-during", "assets-during", "stop", "retry", "stale-retry", "enable-during-send", "ui-during", "credential-retry", "credential-during-send"] {
        let continuing = case == "stream-continue";
        let late = case == "enable-during-send";
        let hold_primary = late || case == "credential-during-send";
        let held = matches!(case, "edit-during" | "assets-during" | "stop" | "stale-retry" | "ui-during" | "credential-retry");
        let retry = matches!(case, "retry" | "stale-retry" | "credential-retry");
        let primary = serve("200 OK", &(reply(json!("I smile at dawn.")) + "\n"), hold_primary).await;
        let answer = choices(&json!("  <Thoughts>first\n<Thoughts>nested</Thoughts>line</Thoughts>  blue<Thoughts>second</Thoughts> sky  "));
        let auxiliary = if retry { serve("503 Unavailable", r#"{"error":{"message":"Scene unavailable."}}"#, held).await }
            else { serve("200 OK", &answer.to_string(), held).await };
        // The custom chat model accepts a system message (HasFullSystemPrompt).
        let id = "xcustom:::image";
        let mut root = json!({
            "subModel":id, "requestRetrys":usize::from(retry),
            "customModels":[{"id":id,"internalId":"scene","format":0,"flags":[6],"params":"",
                "url":format!("{}/v1/chat/completions", auxiliary.origin)}]
        });
        let mut updated_models = root["customModels"].clone();
        updated_models[0]["key"] = json!("synthetic-replacement");
        if case != "absent" { root["sdProvider"] = json!(if case == "empty" || late { "" } else { "webui" }); }
        if matches!(case, "empty" | "absent") { root["subModel"] = json!("unsupported"); }
        let mut messages = json!([
            {"role":"user","data":"Older turn.","chatId":"older"},
            {"role":"user","data":"  Where\r\nnow? ","chatId":"question"},
            {"role":"char","data":" At the\nriver. ","chatId":"start"},
            {"role":"char","data":"Quietly.","chatId":"next"}
        ]);
        // With the boundary on a character row, the visible suffix contains no user row.
        if case == "window" { messages[2]["disabled"] = json!("allBefore"); }
        if continuing {
            root["useStreaming"] = json!(true);
            messages[3]["data"] = json!("Quietly. ");
        }
        let scripts = match case {
            "start-name" => rename_scripts("function onStart(id) setName(id, 'Start name') end"),
            "output-name" | "external-name" => rename_scripts("function onOutput(id) setName(id, 'Output name') end"),
            _ => json!([]),
        };
        let assets: Vec<_> = if matches!(case, "full" | "assets-during") {
            (0..512).map(|i| json!([format!("sky{i}"),"assets/mountain.png","png"])).collect()
        } else { Vec::new() };
        let harness = setup_character(&primary.origin, root, Some(messages), json!({
            "viewScreen":"imggen","inlayViewScreen":false,"triggerscript":scripts,"additionalAssets":assets,
            "newGenData":{"instructions":"Describe this scene.","prompt":"draw {{slot}} ({{slot}})","negative":"avoid {{slot}}"},
            "emotionImages":[["Happy","assets/happy.png"]],
            "customscript":[{"type":"editoutput","in":"smile","out":"@@emo Happy"},{"type":"editoutput","in":"dawn","out":"noon"}]
        }));
        let mut request = harness.reserve_request();
        request["host"] = page_host(false);
        request["host"]["imageView"] = json!(true);
        if continuing { request["intent"] = json!({"kind":"continue"}); }
        if case == "window" { request["historyWindow"] = json!({"multiplier":1.0}); }
        let reservation = harness.reserve_request_value(request).await.unwrap();
        let Reservation::Ticket { ticket, .. } = reservation else { panic!("{case}: {reservation:?}") };
        let set_root = |key: &str, value: Value| {
            with_store_mut(harness.state(), |store| store.commit(&WorkingSetCommit {
                expected_revision: store.revision()?, root_mutations: Some(vec![RootMutation::Set {
                    key: key.into(), value,
                }]), ..Default::default()
            })).unwrap();
        };
        harness.execute(&ticket).await;
        if hold_primary {
            primary.requested(1).await;
            if late { set_root("sdProvider", json!("webui")); }
            else { set_root("customModels", updated_models.clone()); }
            primary.release();
        }
        let status = harness.settled(&ticket).await;
        assert_eq!((&status.phase, status.output), (&Phase::Completed, RouteOutput::Committed), "{case}: {:?}", status.failure);
        if continuing {
            assert_eq!(status.stream_emotions.as_ref().unwrap().names, ["Happy"], "{case}");
        } else {
            assert_eq!(status.emotions, ["Happy"], "{case}");
        }
        assert!(status.emotion_pending && status.image_view, "{case}: missing image claim");
        assert_eq!(auxiliary.requests(), 0, "{case}: request before claim");
        let mut rows = harness.messages();
        if continuing {
            assert_eq!(serde_json::from_slice::<Value>(&primary.bodies()[0]).unwrap()["stream"], true);
            assert_eq!(rows.len(), 4);
            assert_eq!(rows[3]["chatId"], "next");
            assert_eq!(rows[3]["data"], "Quietly. I smile at noon.");
        } else {
            assert_eq!(rows.last().unwrap()["data"], "I smile at noon.", "{case}");
        }
        let edit = |rows: &mut [Value]| {
            let start = (rows.len() - 1) as i64;
            let row = rows.last_mut().unwrap();
            row["data"] = json!("Edited reply.");
            with_store_mut(harness.state(), |store| store.commit(&WorkingSetCommit {
                expected_revision: store.revision()?, conversations: Some(vec![ConversationMutation::ReplaceRange {
                    character_id: "character".into(), conversation_id: "conversation".into(), start, delete_count: 1,
                    messages: vec![row.clone()], conversation: None, configured_index: None, patch: None,
                }]), ..Default::default()
            })).unwrap();
        };
        match case {
            "edit" => edit(&mut rows),
            "change-provider" => set_root("sdProvider", json!("comfyui")),
            "external-name" => {
                with_store_mut(harness.state(), |store| {
                    let mut character = store.read_character("character", None)?.unwrap().value;
                    assert_eq!(character["name"], "Output name");
                    character["name"] = json!("Edited after output");
                    store.commit(&WorkingSetCommit {
                        expected_revision: store.revision()?, character: Some(character), ..Default::default()
                    })
                }).unwrap();
            }
            "reload" => harness.state().reset_renderer_session().unwrap(),
            _ => {}
        }
        let claim = || commands::emotion(harness.handle(), ticket.clone(), Some(Vec::new()));
        let mut task = tokio::spawn(claim());
        if held {
            tokio::select! {
                _ = auxiliary.requested(1) => {},
                result = &mut task => panic!("{case}: ended before the auxiliary request: {result:?}"),
            }
            match case {
                "stop" => { bounded(commands::cancel(harness.handle(), ticket.clone(), CancelReason::User)).await.unwrap(); }
                "ui-during" => set_root("useAutoSuggestions", json!(true)),
                "credential-retry" => set_root("customModels", updated_models),
                "assets-during" => {
                    with_store_mut(harness.state(), |store| {
                        let mut character = store.read_character("character", None)?.unwrap().value;
                        character["additionalAssets"][511][0] = json!("sea511");
                        store.commit(&WorkingSetCommit {
                            expected_revision: store.revision()?, character: Some(character), ..Default::default()
                        })
                    }).unwrap();
                }
                _ => edit(&mut rows),
            }
            auxiliary.release();
        }
        let outcome = bounded(task).await.unwrap().unwrap();
        match case {
            "full" | "window" | "stream-continue" | "ui-during" | "start-name" | "output-name" => {
                assert_eq!(json!(outcome), json!({"image":{"prompt":"draw blue sky (blue sky)","negative":"avoid {{slot}}"}}), "{case}");
                let body: Value = serde_json::from_slice(&auxiliary.bodies()[0]).unwrap();
                let user = if case == "window" { "" } else { "user:   Where\r now?  \n" };
                let boundary = if continuing { "" } else { "\ncharacter: " };
                assert_eq!(body["messages"], json!([
                    {"role":"system","content":"Describe this scene."},
                    {"role":"user","content":format!("Chat:\n{user}character:  At the river.  \ncharacter: Quietly. {boundary}I smile at noon. \n")}
                ]), "{case}: prompt");
                assert_eq!(body["model"], "scene", "{case}");
                assert_eq!(body["max_tokens"], 300, "{case}");
                assert_eq!(body["stream"], false, "{case}");
                assert!(body.get("n").is_none() && body.get("logit_bias").is_none(), "{case}");
            }
            "empty" | "absent" => assert_eq!(json!(outcome), json!({"error":"Stable diffusion is not set in settings."}), "{case}"),
            "retry" => assert!(outcome.error.as_ref().is_some_and(|message| message.contains("Scene unavailable."))
                && !outcome.thrown && !outcome.cancelled && outcome.image.is_none(), "{case}: {outcome:?}"),
            _ => assert_eq!(json!(outcome), json!({"cancelled":true}), "{case}"),
        }
        assert!(!harness.execute(&ticket).await.emotion_pending, "{case}: claim restored");
        assert!(bounded(claim()).await.unwrap().cancelled, "{case}: duplicate claim");
        assert_eq!(harness.messages(), rows, "{case}");
        let sent = match case { "retry" => 2, "full" | "window" | "stream-continue" | "start-name" | "output-name" => 1, _ => usize::from(held) };
        assert_eq!((primary.requests(), auxiliary.requests()), (1, sent), "{case}");
    }
}
