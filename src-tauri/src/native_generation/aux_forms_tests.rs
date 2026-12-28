//! Requests beside the main one whose settings or replies take a rarer form: images, several choices, batches and
//! schemas that name the conversation.
use super::{finish, output_harness, output_host, phase, reply, view_hooks::{self, bounded, part, Page}, USER_AGENT};
use super::loopback::{serve, Reply, Server};
use crate::native_generation::{aux_request, host_port::{HostExchange, HostPort}, ollama_decode::Cancellation, operation::Phase};
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};

const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";

fn answer(body: Value) -> Reply { Reply::Respond { status: "200 OK", body: body.to_string().into_bytes() } }

fn drawn() -> Reply {
    answer(json!({"candidates":[{"content":{"role":"model","parts":[{"text":"Low tide."},{"inlineData":{"mimeType":"image/png","data":PNG}}]}}]}))
}

/// A custom model on the owned server.
fn model(server: &Server, name: &str, format: u8, flags: &[u8]) -> Value {
    json!({"id":format!("xcustom:::{name}"),"internalId":name,"format":format,"url":format!("{}/{name}", server.origin),
        "key":format!("synthetic-{name}"),"flags":flags})
}

fn body(server: &Server, index: usize) -> Value { serde_json::from_slice(&server.requests()[index].body).unwrap() }

/// One request of the page over its stored settings.
async fn page_request(server: &Server, settings: Value, options: Value, port: Option<Arc<HostPort>>) -> Value {
    let mut harness = output_harness(&server.origin, &json!({"root":settings,"preset":settings}));
    let request: aux_request::Request = serde_json::from_value(json!({"requestId":"form","mode":"submodel","options":options,
        "expectedRevision":harness.store.revision().unwrap(),"messages":[{"role":"user","content":"Walk in."}],
        "characterId":"character","conversationId":"conversation","host":output_host(false)})).unwrap();
    let prepared = request.capture(&mut harness.store, USER_AGENT).unwrap()
        .unwrap_or_else(|refusal| panic!("{}", serde_json::to_value(refusal).unwrap()));
    serde_json::to_value(bounded(prepared.execute(&Cancellation::new(), port)).await).unwrap()
}

#[tokio::test]
async fn a_request_whose_reply_could_not_be_read_is_not_sent() {
    for (label, batching, params, result) in [
        ("batch without a reader", true, "", json!({"type":"streaming","result":""})),
        ("contradicted stream", false, "stream=json::true", json!({"type":"fail",
            "result":"The additional parameter \"stream\" contradicts the streaming setting of this request.","thrown":true})),
    ] {
        let server = serve(vec![answer(json!({"type":"message","content":[{"type":"text","text":"Unread."}]}))]).await;
        let mut claude = model(&server, "claude", 2, &[]);
        claude["params"] = json!(params);
        let settings = json!({"customModels":[claude],"subModel":"xcustom:::claude","claudeBatching":batching,"requestRetrys":1});
        assert_eq!(page_request(&server, settings, json!({}), None).await, result, "{label}");
        assert!(server.requests().is_empty(), "{label}");
    }
}

#[tokio::test]
async fn a_direct_request_asks_for_the_choices_the_page_holds() {
    for (label, page, sent) in [("changed", json!(["3"]), json!(3)), ("removed", json!([]), Value::Null), ("added", json!(["2", "4"]), json!(4))] {
        let server = serve(vec![answer(json!({"choices":[{"message":{"role":"assistant","content":"Hi."}}]}))]).await;
        let mut stored = model(&server, "chat", 0, &[]);
        stored["params"] = json!("n=5\ntop_k=2");
        let options = json!({"direct":true,"staticModel":"xcustom:::chat","genTime":1,"nOverrides":page});
        let response = page_request(&server, json!({"customModels":[stored]}), options, None).await;
        assert_eq!(response["result"], "Hi.", "{label}");
        let body = body(&server, 0);
        assert_eq!((&body["n"], &body["top_k"]), (&sent, &json!(2)), "{label}");
    }
}

#[tokio::test]
async fn a_paid_image_that_cannot_be_stored_ends_the_request_without_another() {
    for flags in [&[1][..], &[]] {
        let server = serve(vec![drawn(), drawn(), drawn()]).await;
        let settings = json!({"customModels":[model(&server, "drawing", 5, flags)],"subModel":"xcustom:::drawing","requestRetrys":2,
            "fallbackModels":{"submodel":["xcustom:::drawing"]}});
        let port = Arc::<HostPort>::default();
        let page = async {
            let consumer = uuid::Uuid::new_v4();
            let HostExchange::Call { id, .. } = port.exchange(consumer, true, None, None, Duration::from_secs(20)).await.unwrap()
                else { panic!("{flags:?}: the image was not offered") };
            port.exchange(consumer, true, Some(id), part(id, json!({"ok":false,"message":"The storage is full."})), Duration::ZERO).await.unwrap();
        };
        let (response, ()) = tokio::join!(page_request(&server, settings, json!({}), Some(port.clone())), page);
        assert_eq!(response, json!({"type":"fail","result":"The storage is full.","thrown":true}), "{flags:?}");
        assert_eq!(server.requests().len(), 1, "{flags:?}");
    }
}

/// A trigger and an image view get an image, whether the settings call the model an image model or not. The page stores each image before anything uses the text that names it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_page_stores_the_images_that_a_send_gets_from_its_other_requests() {
    let (_, expected) = view_hooks::oracle();
    let records = expected["cases"].as_array().unwrap();
    for (id, flags) in [("continue-hooks", &[1][..]), ("continue-hooks", &[]), ("image-hooks", &[1]), ("image-hooks", &[])] {
        let result = &records.iter().find(|record| record["id"] == id).unwrap()["result"];
        let main = || answer(json!({"choices":[{"message":{"role":"assistant","content":"Calm."}}]}));
        let continuing = id == "continue-hooks";
        let server = serve(if continuing { vec![drawn(), main()] } else { vec![main(), drawn()] }).await;
        let mut database = view_hooks::database(records, result, &server);
        database["customModels"] = json!([model(&server, "drawing", 5, flags)]);
        database["botPresets"][0]["subModel"] = json!("xcustom:::drawing");
        let plugins = json!({"settled":true,"editProcess":0,"editOutput":0,"replacerBeforeRequest":0,"replacerAfterRequest":0,"chatOutput":0,"bodyIntercepters":0});
        let page = Page::reserve(id, database, &server, json!({"kind":if continuing { "continue" } else { "ordinary" }}), plugins).await;
        let sending = tokio::spawn(crate::native_generation::commands::execute(page.handle(), page.ticket.clone()));
        let view = if continuing { None } else {
            assert!(page.plugin_call(false).await.is_none());
            assert!(page.settled().await.image_view);
            Some(page.view())
        };
        let shown = |image: &Value| {
            assert_eq!(image["data"], PNG, "{id}");
            format!("Low tide.\n\n{{{{inlayeddata::{}}}}}", image["key"].as_str().unwrap())
        };
        let mut stored = None;
        if continuing {
            let (call_id, call) = page.plugin_call(false).await.expect("an image to store");
            assert_eq!(call["kind"], "storeInlay", "{id}");
            stored = Some(shown(&call));
            page.answer(false, call_id, json!({"ok":true})).await;
            assert!(page.plugin_call(false).await.is_none(), "{id}");
        }
        bounded(sending).await.unwrap().unwrap();
        let status = page.settled().await;
        assert_eq!(status.phase, Phase::Completed, "{id}: {:?}", status.failure);
        match view {
            // A view asks the page for nothing. Its result carries the image.
            Some(view) => {
                let outcome = bounded(view).await.unwrap();
                assert_eq!(outcome["image"]["prompt"], format!("draw {}", shown(&outcome["images"][0])));
            }
            None => assert_eq!(page.records.conversation()["scriptstate"]["$tide"], stored.unwrap()),
        }
        assert_eq!(server.requests().len(), 2, "{id}");
    }
}

/// The values are those of the same script in `aux-request.oracle.test.ts`.
#[tokio::test]
async fn a_script_gets_every_line_of_a_reply_and_its_schema_names_what_it_has_written() {
    crate::native_generation::commands::host_init(USER_AGENT).unwrap();
    let other = serve(vec![answer(json!({"choices":[{"message":{"role":"assistant","content":r#"{"tea":"Green."}"#}}]})),
        answer(json!({"data":["Welcome.」Synthetic user 「Thanks.」"]}))]).await;
    let main = serve(vec![reply(r#""Reply.""#, None)]).await;
    let code = "onStart = async(function(id)
  setChatVar(id, 'topic', 'tea')
  setChatVar(id, 'answer', axLLM(id, { { role = 'user', content = 'Hi.' } }).result)
  local r = axLLM(id, { { role = 'user', content = 'Hi.' } }, false, { mode = 'submodel' })
  setChatVar(id, 'success', tostring(r.success))
  setChatVar(id, 'lines', r.result[1][1] .. ': ' .. r.result[1][2] .. ', ' .. r.result[2][1] .. ': ' .. r.result[2][2])
end)";
    let models = json!([model(&other, "chat", 0, &[]), model(&other, "lines", 7, &[])]);
    let mut harness = output_harness(&main.origin, &json!({"messages":[{"role":"user","data":"First question.","chatId":"message-a"}],
        "conversation":{"scriptstate":{}}, "root":{"customModels":models},
        "preset":{"subModel":"xcustom:::lines","seperateModelsForAxModels":true,
            "seperateModels":{"memory":"","emotion":"","translate":"","otherAx":"xcustom:::chat"},"jsonSchemaEnabled":true,
            "jsonSchema":"interface Reply {\n    {{getvar::topic}}: string;\n}","extractJson":"{{getvar::topic}}"},
        "character":{"lowLevelAccess":true,"triggerscript":[{"type":"start","comment":"","conditions":[],"effect":[{"type":"triggerlua","code":code}]}]}}));
    let ready = harness.ready().await;
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
    assert_eq!(other.requests().len(), 2);
    assert_eq!(body(&other, 0)["response_format"]["json_schema"]["schema"]["required"], json!(["tea"]));
    assert_eq!(harness.conversation()["scriptstate"],
        json!({"$topic":"tea","$answer":"Green.","$success":"false","$lines":"char: 「Welcome.」, user: 「Thanks.」"}));
}
