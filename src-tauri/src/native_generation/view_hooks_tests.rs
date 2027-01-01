//! Emotion and image views with a plugin present.
//! A plugin also takes part in the IGP request and in a start trigger's model call of Continue, and a request trigger in
//! all of them and in the model calls of triggers and Lua scripts.
use super::{buffered_oracle, buffered_oracle_database, setup_database, Harness as Records};
use super::loopback::{serve, Reply, Server};
use crate::native_generation::{
    aux_request::tests::{body_intercepter, numbers_as_f64},
    commands::{self, OpenAiTestUrl, Reservation, RouteOutput, RouteStatus},
    host_port::{HostAnswerPart, HostExchange},
    operation::{Phase, Ticket},
};
use crate::persistent_store::{generation::CancelReason, PersistentStoreState};
use risunest_sync_wire::stamp::DecimalU64;
use serde_json::{json, Value};
use std::{future::Future, slice::Iter, time::Duration};
use tauri::{test::MockRuntime, AppHandle, Manager};

const REPLY: &str = "The tide is low.";

pub(super) fn oracle() -> (Value, Value) {
    buffered_oracle(
        include_bytes!("../../../tests/fixtures/rust-core/emotion/plugins.cases.json"),
        include_bytes!("../../../tests/fixtures/rust-core/emotion/plugins.expected.json"),
    )
}

// The recorded database with the custom model of the nested request on the owned server.
pub(super) fn database(records: &[Value], result: &Value, server: &Server) -> Value {
    let mut database = buffered_oracle_database(&records[0]["result"], result, &server.origin);
    database["customModels"][0]["url"] = json!(format!("{}/v1/chat/completions", server.origin));
    database
}

fn choices(content: &Value) -> Reply {
    let body = json!({"choices":[{"index":0,"message":{"role":"assistant","content":content},"finish_reason":"stop"}]});
    Reply::Respond { status: "200 OK", body: body.to_string().into_bytes() }
}

// What the page reports of the recorded plugin. It names the plugin models a trigger, a view and IGP can select.
fn plugins(case: &Value) -> Value {
    let loaded = u32::from(case["plugin"].is_string());
    let mut plugins = json!({"settled":true,"editProcess":0,"editOutput":0,"replacerBeforeRequest":loaded,"replacerAfterRequest":loaded,
        "chatOutput":0,"bodyIntercepters":u32::from(case["plugin"] == "hooks")});
    let provider = match case["plugin"].as_str().unwrap_or_default() {
        "provider" | "stream" => json!({"name":"synthetic","registered":true,"model":{"id":"pluginmodel:::synthetic","flags":[6]}}),
        _ if case["preset"]["currentPluginProvider"] == "missing" => json!({"name":"missing","registered":false}),
        _ => return plugins,
    };
    plugins[if case["view"] == "continue" { "scriptProviders" } else { "viewProviders" }] = json!([provider]);
    plugins
}

pub(super) async fn bounded<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(60), future).await.expect("the send did not progress")
}

pub(super) fn part(id: DecimalU64, value: Value) -> Option<HostAnswerPart> {
    Some(serde_json::from_value(json!({"id":id,"index":0,"last":true,"text":value.to_string()})).unwrap())
}

// A send driven through the commands of the page.
pub(super) struct Page { app: crate::test_app::MockApp, pub(super) records: Records, pub(super) ticket: Ticket, consumer: String }

impl Page {
    pub(super) async fn reserve(id: &str, database: Value, server: &Server, intent: Value, plugins: Value) -> Self {
        let records = setup_database(database);
        let app = crate::test_app::mock_app();
        app.manage(PersistentStoreState::with_test_store(records.store.open_native_job_store().unwrap()));
        app.manage(OpenAiTestUrl(format!("{}/v1/chat/completions", server.origin)));
        commands::host_init(super::USER_AGENT).unwrap();
        let target = &records.intent.target;
        let request = serde_json::from_value(json!({
            "characterId":"character","conversationId":"conversation","effectivePresetId":"preset-a",
            "expectedRevision":target.expected_revision,"libraryIdentity":target.library_identity,"bindingAuthority":target.binding_authority,
            "intent":intent, "host":{"timeZone":{"transitions":[[0,0]],"end":8_640_000_000_000_000_i64},"regexExcluded":false,
                "pageCalls":true,"imageView":true,"plugins":plugins}
        })).unwrap();
        let reservation = commands::reserve(app.handle().clone(), request).await.unwrap();
        let Reservation::Ticket { ticket, .. } = reservation else { panic!("{id}: {reservation:?}") };
        Self { app, records, ticket, consumer: uuid::Uuid::new_v4().to_string() }
    }

    pub(super) fn handle(&self) -> AppHandle<MockRuntime> { self.app.handle().clone() }

    async fn exchange(&self, view: bool, holding: Option<DecimalU64>, answer: Option<HostAnswerPart>) -> HostExchange {
        let (handle, ticket, consumer) = (self.handle(), self.ticket.clone(), self.consumer.clone());
        bounded(async {
            if view { commands::emotion_host_exchange(handle, ticket, consumer, true, holding, answer, Some(25_000)).await }
            else { commands::host_exchange(handle, ticket, consumer, true, holding, answer, Some(25_000)).await }
        }).await.unwrap()
    }

    // The next call of a plugin, past the checkpoint at which the page shows the stored reply.
    pub(super) async fn plugin_call(&self, view: bool) -> Option<(DecimalU64, Value)> {
        let mut next = self.exchange(view, None, None).await;
        loop {
            match next {
                HostExchange::Idle => next = self.exchange(view, None, None).await,
                HostExchange::Closed => return None,
                HostExchange::Call { id, .. } => {
                    let call = serde_json::to_value(&next).unwrap()["call"].take();
                    if call["kind"] != "igpPrimary" { return Some((id, call)); }
                    self.answer(view, id, json!({"ok":true})).await;
                    next = HostExchange::Idle;
                }
                other => panic!("unexpected exchange {other:?}"),
            }
        }
    }

    pub(super) async fn answer(&self, view: bool, id: DecimalU64, value: Value) {
        let (handle, ticket, consumer) = (self.handle(), self.ticket.clone(), self.consumer.clone());
        let ack = if view { commands::emotion_host_exchange(handle, ticket, consumer, true, Some(id), part(id, value), None).await }
            else { commands::host_exchange(handle, ticket, consumer, true, Some(id), part(id, value), None).await }.unwrap();
        assert!(matches!(ack, HostExchange::Idle | HostExchange::Closed), "{ack:?}");
    }

    pub(super) async fn settled(&self) -> RouteStatus {
        bounded(async {
            loop {
                let status = commands::status(self.handle(), self.ticket.clone(), Some(1_000)).await.unwrap();
                if status.phase.terminal() { break status; }
            }
        }).await
    }

    pub(super) fn view(&self) -> tokio::task::JoinHandle<Value> {
        let (handle, ticket) = (self.handle(), self.ticket.clone());
        tokio::spawn(async move { json!(commands::emotion(handle, ticket, Some(Vec::new())).await.unwrap()) })
    }
}

// Checks one call against the recorded hook input and returns the recorded answer. The API v3 wrapper substitutes the
// provider's mode, and the page wraps its result.
fn recorded(event: &Value, call: &Value, mode: &str, nested: &str) -> Value {
    let main = mode == "model";
    let mut output = event["output"].clone();
    let mut expected = match event["kind"].as_str().unwrap() {
        "before" => json!({"kind":"replacerBeforeRequest","mode":event["mode"],"messages":event["input"]}),
        "after" => json!({"kind":"replacerAfterRequest","mode":event["mode"],"text":event["input"]}),
        // The send itself selects no tools here.
        "body" if main => json!({"kind":"bodyIntercepter","label":event["mode"],"body":event["input"]}),
        "body" => {
            let (call, answer) = body_intercepter(event);
            output = answer;
            call
        }
        "provider" => {
            let mut argument = event["input"].clone();
            argument["mode"] = json!(mode);
            output = if output["chunks"].is_array() { json!({"kind":"open"}) } else { json!({"kind":"success","value":output["content"]}) };
            let mut call = json!({"kind":"provider","name":"synthetic","argument":argument});
            // The trigger effect collects a stream, which the requests after a reply refuse.
            if nested == "preparing" { call["collectStream"] = json!(true); }
            call
        }
        kind => panic!("unexpected event {kind}"),
    };
    if !main { expected[nested] = json!(true); }
    else if event["kind"] != "body" { expected["mainRequest"] = json!(true); }
    assert_eq!(numbers_as_f64(call), numbers_as_f64(&expected), "{event}");
    match event.get("error") {
        Some(error) => json!({"ok":false,"message":error}),
        None => json!({"ok":true,"value":output}),
    }
}

// Answers every call of one exchange lane from the recorded tape until the lane closes.
async fn replay(page: &Page, view: bool, tape: &mut Iter<'_, Value>, nested: &str, unknown: &Value) {
    let mut mode = String::from("model");
    while let Some((id, call)) = page.plugin_call(view).await {
        if call["name"] == "missing" {
            assert_eq!(call, json!({"kind":"provider","name":"missing","argument":null,"followUp":true}));
            page.answer(view, id, json!({"ok":true,"value":{"kind":"fail","value":unknown}})).await;
            continue;
        }
        let event = tape.next().unwrap_or_else(|| panic!("unrecorded call {call}"));
        if event["kind"] == "before" { mode = event["mode"].as_str().unwrap().into(); }
        page.answer(view, id, recorded(event, &call, &mode, nested)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugins_and_request_triggers_take_part_in_nested_requests_like_the_typescript_send() {
    let (source, expected) = oracle();
    let records = expected["cases"].as_array().unwrap();
    let main = json!(REPLY);
    for (case, record) in source["cases"].as_array().unwrap().iter().zip(records) {
        let id = case["id"].as_str().unwrap();
        assert_eq!(record["id"], id);
        let result = &record["result"];
        // The image provider is not part of this command.
        let path = |request: &&Value| url::Url::parse(request["url"].as_str().unwrap()).unwrap().path().to_owned();
        let (sent, images): (Vec<_>, Vec<_>) = result["requests"].as_array().unwrap().iter().partition(|request| path(request) != "/sdapi/v1/txt2img");
        let server = serve(sent.iter().map(|request| choices(if request["body"]["model"] == "gpt-4o" { &main } else { &case["answer"] }))
            .collect()).await;
        let continuing = case["view"] == "continue";
        let intent = json!({"kind":if continuing { "continue" } else { "ordinary" }});
        let page = Page::reserve(id, database(records, result, &server), &server, intent, plugins(case)).await;
        let mut before = page.records.messages();
        if continuing { before.pop(); }
        let nested = if continuing { "preparing" } else { "followUp" };
        let mut tape = result["pluginTape"].as_array().map(Vec::as_slice).unwrap_or_default().iter();
        let unknown = result["alerts"].get(0).cloned().unwrap_or(json!("Unknown plugin"));
        let sending = tokio::spawn(commands::execute(page.handle(), page.ticket.clone()));
        replay(&page, false, &mut tape, nested, &unknown).await;
        bounded(sending).await.unwrap().unwrap();
        let status = page.settled().await;
        // A failure of IGP keeps the stored reply and completes, where the TypeScript send throws after storing it.
        assert_eq!((&status.phase, status.output), (&Phase::Completed, RouteOutput::Committed), "{id}: {:?}", status.failure);
        let rows = page.records.messages();
        match result["messages"].as_array() {
            Some(expected) => {
                assert_eq!(rows.iter().map(|row| &row["data"]).collect::<Vec<_>>(), expected.iter().collect::<Vec<_>>(), "{id}");
                let character = page.records.store.read_character("character", None).unwrap().unwrap().value;
                assert_eq!(character["desc"], result["description"], "{id}");
            }
            None => assert_eq!(&rows[..before.len()], before, "{id}"),
        }
        assert_eq!((rows.len(), &rows.last().unwrap()["data"]), (before.len() + 1, &result["stored"]), "{id}");
        if let Some(variables) = result.get("variables") { assert_eq!(&page.records.conversation()["scriptstate"], variables, "{id}"); }

        if matches!(case["view"].as_str().unwrap(), "continue" | "igp" | "trigger") {
            assert!(!status.emotion_pending, "{id}");
        } else {
            assert!(status.emotion_pending && !status.emotion_local_embedding, "{id}: missing view");
            assert_eq!(status.image_view, case["view"] == "image", "{id}");
            assert_eq!(status.emotion_page_calls, case["plugin"].is_string(), "{id}: whether the page serves the view");
            let view = page.view();
            replay(&page, true, &mut tape, nested, &unknown).await;
            let shown = match (images.first(), result.get("thrown"), result["alerts"].get(0)) {
                (_, Some(thrown), _) => json!({"error":thrown,"thrown":true}),
                (_, _, Some(alert)) => json!({"error":alert}),
                (Some(image), ..) => json!({"image":{"prompt":image["body"]["prompt"],"negative":image["body"]["negative_prompt"]}}),
                _ => json!({"name":result["shown"][0]}),
            };
            assert_eq!(bounded(view).await.unwrap(), shown, "{id}");
            assert_eq!(page.records.messages(), rows, "{id}");
        }
        assert_eq!(tape.len(), 0, "{id}: hooks that did not run");
        let received = server.requests();
        assert_eq!(received.len(), sent.len(), "{id}");
        for (request, expected) in received.iter().zip(sent) {
            assert_eq!(numbers_as_f64(&serde_json::from_slice(&request.body).unwrap()), numbers_as_f64(&expected["body"]), "{id}");
        }
    }
}

// The recorded send up to the first plugin step of the request after its stored reply.
async fn at_nested_step(id: &str) -> (Page, Server, DecimalU64, Option<tokio::task::JoinHandle<Value>>) {
    let (source, expected) = oracle();
    let index = source["cases"].as_array().unwrap().iter().position(|case| case["id"] == id).unwrap();
    let (case, records) = (&source["cases"][index], expected["cases"].as_array().unwrap());
    let server = serve(vec![choices(&json!(REPLY)), choices(&json!("Unexpected."))]).await;
    let database = database(records, &records[index]["result"], &server);
    let page = Page::reserve(id, database, &server, json!({"kind":"ordinary"}), plugins(case)).await;
    tokio::spawn(commands::execute(page.handle(), page.ticket.clone()));
    let view = case["view"] != "igp";
    let mut pending = None;
    loop {
        let on_view = pending.is_some();
        match page.plugin_call(on_view).await {
            Some((call_id, call)) if call["followUp"] == true => {
                assert_eq!(call["kind"], "replacerBeforeRequest");
                return (page, server, call_id, pending);
            }
            Some((call_id, _)) => page.answer(on_view, call_id, json!({"ok":true})).await,
            None => {
                assert!(view && !on_view, "{id}: no plugin step");
                assert!(page.settled().await.emotion_pending, "{id}");
                pending = Some(page.view());
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_or_a_lost_page_during_a_plugin_step_keeps_the_stored_reply() {
    for id in ["emotion-hooks", "image-provider", "igp-hooks", "igp-provider"] {
        for lost in [false, true] {
            let (page, server, held, view) = at_nested_step(id).await;
            let on_view = view.is_some();
            let stored = page.records.messages();
            assert_eq!(stored.last().unwrap()["data"], REPLY, "{id}");
            if lost {
                if on_view { page.app.state::<PersistentStoreState>().reset_renderer_session().unwrap(); }
                else {
                    // Another document takes over the send. It gets neither the hook of the first nor a later one.
                    let other = uuid::Uuid::new_v4().to_string();
                    loop {
                        match bounded(commands::host_exchange(page.handle(), page.ticket.clone(), other.clone(), true, None, None, Some(25_000)))
                            .await.unwrap() {
                            HostExchange::Closed => break,
                            call @ HostExchange::Call { .. } => panic!("{id}: another document took {call:?}"),
                            _ => {}
                        }
                    }
                }
            } else {
                bounded(commands::cancel(page.handle(), page.ticket.clone(), CancelReason::User)).await.unwrap();
            }
            if let Some(view) = view { assert_eq!(bounded(view).await.unwrap(), json!({"cancelled":true}), "{id}: lost={lost}"); }
            let status = page.settled().await;
            assert_eq!((&status.phase, status.output), (&Phase::Completed, RouteOutput::Committed), "{id}: lost={lost} {:?}", status.failure);
            let late = page.exchange(on_view, Some(held), part(held, json!({"ok":true}))).await;
            assert!(matches!(late, HostExchange::Closed | HostExchange::Cancelled { .. }), "{id}: lost={lost} {late:?}");
            assert_eq!(page.records.messages(), stored, "{id}: lost={lost}");
            assert_eq!(server.requests().len(), 1, "{id}: lost={lost}: request after the end");
        }
    }
}
