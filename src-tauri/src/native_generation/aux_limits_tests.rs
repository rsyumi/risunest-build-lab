//! The limits of a request beside the main one: work counts for one step of it, and a size is named to the page.
use super::{output_harness, output_host, view_hooks::bounded, USER_AGENT};
use crate::native_generation::{aux_request, ollama_decode::Cancellation, ollama_transport_tests::generation::loopback::{self, respond, serve, End}};
use risunest_ir::Limits;
use serde_json::{json, Value};

const PROMPT: usize = 100_000;

/// One request of the page with a long prompt under the limits that `limit` sets. Returns the response and how often a model was asked.
async fn ask(replies: Vec<loopback::Reply>, settings: Value, options: Value, limit: impl FnOnce(&mut Limits)) -> (Value, usize) {
    let server = serve(move |_, _| replies).await;
    let model = |name: &str| json!({"id":format!("xcustom:::{name}"),"internalId":name,"format":0,"url":format!("{}/{name}", server.origin),
        "key":"synthetic-key","flags":[8]});
    let mut root = json!({"customModels":[model("first"), model("second")],"aiModel":"xcustom:::first","subModel":"xcustom:::first"});
    root.as_object_mut().unwrap().extend(settings.as_object().unwrap().clone());
    let mut harness = output_harness(&server.origin, &json!({"root":root,"preset":root}));
    let request: aux_request::Request = serde_json::from_value(json!({"requestId":"limits","mode":"model","options":options,
        "expectedRevision":harness.store.revision().unwrap(),"messages":[{"role":"user","content":"a".repeat(PROMPT)}],
        "characterId":"character","conversationId":"conversation","host":output_host(false)})).unwrap();
    let mut prepared = request.capture(&mut harness.store, USER_AGENT).unwrap()
        .unwrap_or_else(|refusal| panic!("{}", serde_json::to_value(refusal).unwrap()));
    prepared.limit(limit);
    let response = serde_json::to_value(bounded(prepared.execute(&Cancellation::new(), None)).await).unwrap();
    (response, server.requests().len())
}

fn whole(status: &str, body: Value) -> loopback::Reply {
    respond(status, &[("Content-Type", "application/json")], vec![body.to_string().into_bytes()], End::Finish)
}
fn says(text: &str) -> loopback::Reply { whole("200 OK", json!({"choices":[{"message":{"role":"assistant","content":text}}]})) }
fn answer() -> loopback::Reply { says("Answered.") }
fn refused() -> loopback::Reply { whole("400 Bad Request", json!({"error":{"message":"Refused."}})) }

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_attempt_and_fallback_model_has_the_work_of_the_first() {
    let models = json!({"requestRetrys":2,"fallbackModels":{"model":["","xcustom:::second"]}});
    // The least that one attempt needs, within a factor of two.
    let mut work = PROMPT;
    while ask(vec![answer()], models.clone(), json!({}), |limits| limits.max_work = work).await.0["result"] != "Answered." { work *= 2; }
    assert!(work > PROMPT && work < 1 << 26, "{work}");
    let (response, requests) = ask(vec![refused(), refused(), refused(), answer()], models, json!({}), |limits| limits.max_work = work).await;
    assert_eq!((&response["result"], requests), (&json!("Answered."), 4), "{response}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_size_that_a_running_request_or_its_reply_exceeds_reaches_the_page_by_name() {
    let settings = json!({"requestRetrys":0});
    let request = |options| ask(vec![answer()], settings.clone(), options, |limits| limits.max_text_units = PROMPT);
    for options in [json!({}), json!({"useStreaming":true}), json!({"direct":true,"staticModel":"xcustom:::first"})] {
        assert_eq!(request(options.clone()).await, (json!({"unsupported":"limit:text-units"}), 0), "{options}");
    }
    let long = says(&"a".repeat(3 * PROMPT));
    let reply = ask(vec![long], settings.clone(), json!({}), |limits| limits.max_text_units = 2 * PROMPT).await;
    assert_eq!(reply, (json!({"unsupported":"limit:buffered-body-bytes"}), 1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_long_streamed_reply_reaches_the_page_whole() {
    let mut parts = (0..8_000).map(|_| format!("data: {}\n\n", json!({"choices":[{"index":0,"delta":{"content":"가나"}}]})).into_bytes()).collect::<Vec<_>>();
    parts.push(b"data: [DONE]\n\n".to_vec());
    let reply = respond("200 OK", &[("Content-Type", "text/event-stream")], parts, End::Finish);
    let (response, _) = ask(vec![reply], json!({"requestRetrys":0,"useStreaming":true}), json!({"useStreaming":true}), |limits| limits.max_work = 1 << 22).await;
    let result = response["result"].as_str().unwrap();
    assert_eq!((&response["type"], result.len()), (&json!("streaming"), "가나".len() * 8_000), "{:?}", result.chars().take(200).collect::<String>());
    assert!(result == "가나".repeat(8_000));
}
