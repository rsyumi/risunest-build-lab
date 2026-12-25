use super::{assert_labeled_output_row, finish, journal, loopback, owner, page_host, phase, service, setup_database, text_fixture, wait_for_live_text,
    Harness, Phase, PreparationError, ReadyPreparation, Reply};
use crate::native_generation::memory_http::OPENAI_MEMORY_LOOPBACK;
use crate::native_generation::operation::FollowUp;
use serde_json::{json, Value};
use std::{collections::BTreeSet, sync::Arc};
use tokio::sync::Notify;

pub(super) fn replay_reply(reply: &Value) -> Reply {
    let body = reply["body"].as_str().unwrap().as_bytes();
    if let Some(offsets) = reply["utf8ChunkEndOffsets"].as_array() {
        assert_eq!(reply["status"], 200);
        assert_eq!(reply["contentType"], "text/event-stream");
        let mut steps = Vec::new();
        let mut start = 0;
        for end in offsets.iter().map(|value| value.as_u64().unwrap() as usize).chain([body.len()]) {
            if end > start { steps.push((body[start..end].to_vec(), None)); }
            start = end;
        }
        if reply["held"] == true { steps.push((Vec::new(), Some(Arc::new(Notify::new())))); }
        Reply::EventStream { content_type: Some("text/event-stream"), steps, interrupted: false }
    } else {
        assert_eq!(reply["contentType"], "application/json");
        let status = match reply["status"].as_u64().unwrap() {
            200 => "200 OK",
            403 => "403 Forbidden",
            429 => "429 Too Many Requests",
            other => panic!("unexpected Gemini oracle reply status {other}"),
        };
        Reply::Respond { status, body: body.to_vec() }
    }
}

#[tokio::test]
#[ignore = "requires the fresh stock Gemini TypeScript Send capture"]
async fn live_gemini_send_matches_fresh_typescript_oracle() {
    let path = std::env::var_os("RISUNEST_STOCK_GEMINI_SEND_ORACLE").expect("fresh Gemini Send capture");
    let oracle: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(oracle["schema"], 1);
    let cases = oracle["cases"].as_array().unwrap();
    assert_eq!(cases.iter().map(|case| case["id"].as_str().unwrap()).collect::<Vec<_>>(), [
        "flash-latest-buffered", "flash-lite-latest-stream", "flash-latest-stop", "flash-lite-2.5-buffered",
        "flash-2.5-overload-stream", "flash-lite-latest-error", "flash-latest-count-api", "flash-lite-latest-count-api-stream", "flash-latest-image-preset",
    ]);
    // Each count request against the one TS made in the same place.
    let same_counts = |id: &str, asked: &[loopback::Request], counts: &[Value]| {
        for (request, count) in asked.iter().zip(counts) {
            let path = count["url"].as_str().unwrap().strip_prefix("https://generativelanguage.googleapis.com").unwrap();
            assert_eq!(request.path, path, "{id}");
            assert_eq!(Some(request.method.as_str()), count["method"].as_str(), "{id}");
            assert_eq!(request.header("content-type"), Some("application/json"), "{id}");
            assert_eq!(request.header("authorization"), None, "{id}");
            assert_eq!(std::str::from_utf8(&request.body).unwrap(), count["body"].as_str().unwrap(), "{id}");
        }
    };
    use tauri::Manager;
    let app = crate::test_app::mock_app();
    app.manage(crate::native_media::ipc::NativeMediaIpcState::default());
    for case in cases {
        let id = case["id"].as_str().unwrap();
        let result = &case["result"];
        let db = &result["database"];
        let key = db["root"]["google"]["accessToken"].as_str().unwrap();
        assert!(key.starts_with("synthetic-"), "only synthetic credentials may be replayed");
        let mut database = db["root"].clone();
        database["botPresets"] = json!([db["preset"]]);
        database["characters"] = json!([db["character"]]);
        let mut harness = setup_database(database);
        harness.host = harness.host.clone().with_inlay_writer(app.handle().clone());
        harness.intent.host = Some(page_host());
        let before = harness.messages();
        assert_eq!(json!(before), db["character"]["chats"][0]["message"], "{id}");
        let expected_requests = result["requests"].as_array().unwrap();
        assert_eq!(result["tokenizer"]["kind"], if id.contains("count-api") { "google-count-api" } else { "gemma" }, "{id}");
        // The count API answers each request with the total TS received for it, in the order TS asked.
        let counts = result["tokenizer"]["counts"].as_array().unwrap();
        let count_server = loopback::serve(counts.iter().map(|count| Reply::Respond { status: "200 OK",
            body: json!({"totalTokens": count["totalTokens"]}).to_string().into_bytes() }).collect()).await;
        let server = loopback::serve(expected_requests.iter().map(|request| replay_reply(&request["reply"])).collect()).await;
        let ticket = service::reserve_ollama(&mut harness.store, &harness.intent)
            .unwrap_or_else(|error| panic!("{id}: admission failed: {error:?}"));
        let origin = url::Url::parse(&count_server.origin).unwrap();
        let mut ready = match OPENAI_MEMORY_LOOPBACK.scope(origin, harness.prepare(&ticket)).await {
            Ok(ReadyPreparation::Ready(ready)) => ready,
            other => panic!("{id}: preparation did not become ready: {other:?}"),
        };
        assert!(server.requests().is_empty(), "{id}: send dispatched before the owner accepted it");
        // The prompt's counts come first; TS counts the reply after it applies it.
        let asked = count_server.requests();
        same_counts(id, &asked, counts);
        assert!(asked.len() <= counts.len(), "{id}: count requests");
        ready.set_gemini_test_origin(&server.origin);
        ready.set_google_count_test_origin(&count_server.origin);
        let running = harness.execute(ready);
        let stopped = result["stopped"] == true;
        let expected_output = &result["output"];
        if stopped {
            server.seen().await;
            let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket)
                .unwrap_or_else(|| panic!("{id}: owner did not publish a live stream after dispatch"));
            let expected_text = expected_output["text"].as_str().unwrap();
            wait_for_live_text(&live, |text| text == expected_text).await;
            service::cancel_generation(&mut harness.store, &ticket).unwrap();
            server.stream_closed().await;
        }
        let execution = finish(running).await;
        let asked = count_server.requests();
        same_counts(id, &asked, counts);
        assert_eq!(asked.len(), counts.len(), "{id}: count requests");
        let requests = server.requests();
        assert_eq!(requests.len(), expected_requests.len(), "{id}: {execution:?}");
        for (request, expected) in requests.iter().zip(expected_requests) {
            let url = expected["url"].as_str().unwrap();
            let path = url.strip_prefix("https://generativelanguage.googleapis.com").unwrap();
            assert_eq!(request.path, path, "{id}");
            assert_eq!(Some(request.method.as_str()), expected["method"].as_str(), "{id}");
            assert_eq!(request.header("content-type"), expected["contentType"].as_str(), "{id}");
            assert_eq!(expected["authorization"], "", "{id}");
            assert_eq!(request.header("authorization"), None, "{id}");
            let actual_body: Value = serde_json::from_slice(&request.body).unwrap();
            let expected_body: Value = serde_json::from_str(expected["body"].as_str().unwrap()).unwrap();
            assert_eq!(actual_body, expected_body, "{id}");
        }
        let mut reopened = harness.store.open_native_job_store().unwrap();
        let status = service::resolve_owner(&mut reopened, &ticket).unwrap();
        assert_eq!(status.phase, phase(&execution), "{id}");
        let stored = reopened.read_conversation("character", "conversation", None).unwrap().unwrap().value;
        let rows = stored["message"].as_array().unwrap();
        assert_eq!(&rows[..before.len()], before.as_slice(), "{id}");
        if expected_output.is_null() {
            assert_eq!(phase(&execution), Phase::Failed, "{id}");
            assert!(execution.output.is_none(), "{id}");
            assert_eq!(rows.len(), before.len(), "{id}");
            let diagnostic = execution.diagnostic.as_ref().unwrap();
            let alerts = result["alerts"].as_array().unwrap();
            assert_eq!(alerts.len(), 1, "{id}");
            assert_eq!(alerts[0]["type"], "error", "{id}");
            let alert = alerts[0]["msg"].as_str().unwrap();
            let response_status = expected_requests.last().unwrap()["reply"]["status"].as_u64().unwrap() as u16;
            assert_eq!(diagnostic.failure.category, "http", "{id}");
            assert_eq!(diagnostic.failure.http_status, Some(response_status), "{id}");
            assert_eq!(diagnostic.prefix, None, "{id}");
            let safe_message = String::from_utf16_lossy(diagnostic.message.as_ref().unwrap());
            assert_eq!(safe_message, alert, "{id}");
        } else {
            assert_eq!(phase(&execution), if stopped { Phase::Cancelled } else { Phase::Completed }, "{id}");
            assert_eq!(rows.len(), before.len() + 1, "{id}");
            let row = rows.last().unwrap();
            assert_eq!(row["data"], expected_output["text"], "{id}");
            for field in ["role", "saying", "promptInfo"] {
                assert_eq!(row[field], expected_output[field], "{id}: {field}");
            }
            for field in ["model", "inputTokens", "outputTokens", "maxContext", "stopReason", "truncated", "tokenBreakdown"] {
                assert_eq!(row["generationInfo"][field], expected_output["generationInfo"][field], "{id}: {field}");
            }
            assert_eq!(row["chatId"], status.message_id, "{id}");
            assert_eq!(row["generationInfo"]["generationId"], row["chatId"], "{id}");
            assert!(row["time"].is_u64(), "{id}");
            let receipt = execution.output.as_ref().expect("persisted response receipt");
            assert_eq!(receipt.output_hash, risunest_sync_wire::hash(row["data"].as_str().unwrap().as_bytes()), "{id}");
        }
        assert!(!journal(&reopened).contains(key), "{id}");
        assert!(!stored.to_string().contains(key), "{id}");
        assert!(!format!("{execution:?}").contains(key), "{id}");
    }
}

const KEY: &str = "synthetic-gemini-widen-key";
const PROXY_KEY: &str = "synthetic-gemini-widen-proxy-key";

// The synthetic text conversation, sent with the bound preset's and the root's fields replaced.
pub(super) fn widened_harness(preset: Value, root: Value) -> Harness {
    let fixture = text_fixture();
    let mut database = fixture["root"].clone();
    database["google"] = json!({"accessToken": KEY});
    database["useStreaming"] = json!(false);
    database["requestRetrys"] = json!(0);
    for (key, value) in root.as_object().unwrap() { database[key] = value.clone(); }
    let mut conversation = fixture["conversation"].clone();
    conversation["message"] = fixture["messages"].clone();
    let mut character = fixture["character"].clone();
    character["chats"] = json!([conversation]);
    database["characters"] = json!([character]);
    let mut stored = fixture["preset"].clone();
    for (key, value) in preset.as_object().unwrap() { stored[key] = value.clone(); }
    database["botPresets"] = json!([stored]);
    setup_database(database)
}

#[tokio::test]
async fn widened_gemini_routes_send_through_the_owner_with_their_url_key_and_label() {
    let text = "Synthetic widened reply.";
    for (id, custom, successful) in [("pro", false, true), ("custom-format", true, true), ("custom-format-rejected", true, false)] {
        let reply = if successful {
            Reply::Respond { status: "200 OK", body: json!({"candidates":[{"content":{"parts":[{"text":text}]}}]}).to_string().into_bytes() }
        } else { Reply::Respond { status: "403 Forbidden", body: format!("Rejected {PROXY_KEY}").into_bytes() } };
        let server = loopback::serve(vec![reply]).await;
        let preset = if custom {
            json!({"aiModel":"reverse_proxy", "customAPIFormat":5, "customProxyRequestModel":"gemini-synthetic-proxy",
                "forceReplaceUrl":format!("{}/gemini", server.origin), "proxyKey":PROXY_KEY})
        } else { json!({"aiModel":"gemini-2.5-pro"}) };
        let mut harness = widened_harness(preset, json!({}));
        let original = harness.messages();
        let mut ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        if !custom { ready.set_gemini_test_origin(&server.origin); }
        let execution = finish(harness.execute(ready)).await;
        let requests = server.requests();
        assert_eq!(requests.len(), 1, "{id}: {execution:?}");
        let path = if custom { format!("/gemini/models/gemini-synthetic-proxy:generateContent?key={PROXY_KEY}") }
            else { format!("/v1beta/models/gemini-2.5-pro:generateContent?key={KEY}") };
        assert_eq!(requests[0].path, path, "{id}");
        let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(body["generation_config"]["maxOutputTokens"], 64, "{id}");
        if successful {
            assert_eq!(phase(&execution), Phase::Completed, "{id}: {execution:?}");
            let label = if custom { "custom-gemini-synthetic-proxy" } else { "gemini-2.5-pro" };
            assert_labeled_output_row(&harness, &ticket, &execution, text, label);
        } else {
            assert_eq!(phase(&execution), Phase::Failed, "{id}");
            assert_eq!(harness.messages(), original, "{id}");
            let message = execution.diagnostic.as_ref().unwrap().message.as_ref().unwrap();
            assert_eq!(String::from_utf16_lossy(message), "\"Rejected [redacted]\" (status: 403)", "{id}");
        }
        let journal = journal(&harness.store);
        assert!(!journal.contains(KEY) && !journal.contains(PROXY_KEY), "{id}");
    }
}

#[tokio::test]
async fn direct_gemini_global_parameters_reach_the_owner() {
    let header = "synthetic-gemini-extra-key";
    let server = loopback::serve(vec![
        Reply::Respond { status: "429 Too Many Requests", body: b"RESOURCE_EXHAUSTED".to_vec() },
        Reply::Respond { status: "200 OK", body: json!({"candidates":[{"content":{"parts":[
            {"text":format!("Synthetic Gemini reply {header}")}
        ]}}]}).to_string().into_bytes() },
    ]).await;
    let mut harness = widened_harness(json!({"aiModel":"gemini-2.5-flash"}), json!({
        "applyAdditionalParamsToAll":true, "antiServerOverloads":true,
        "additionalParams":[["temperature","1"],["model","body-model"],
            ["safetySettings.2.threshold","BLOCK_ONLY_HIGH"],["header::X-Goog-Api-Key",header]]
    }));
    let mut ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    ready.set_gemini_test_origin(&server.origin);
    let execution = finish(harness.execute(ready)).await;
    let requests = server.requests();
    assert_eq!(requests.len(), 2, "{execution:?}");
    assert_eq!(requests[0].body, requests[1].body);
    let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(body["temperature"], 1, "Gemini owner parameter");
    assert_eq!(body["model"], "body-model");
    assert_eq!(body["safetySettings"][2]["category"], "HARM_CATEGORY_HARASSMENT");
    assert_eq!(body["safetySettings"][2]["threshold"], "BLOCK_ONLY_HIGH", "Gemini owner array threshold");
    for request in requests {
        assert_eq!(request.header("x-goog-api-key"), Some(header));
        assert_eq!(request.path, format!("/v1beta/models/gemini-2.5-flash:generateContent?key={KEY}"));
    }
    assert_eq!(phase(&execution), Phase::Completed);
    assert_labeled_output_row(&harness, &ticket, &execution, "Synthetic Gemini reply [redacted]", "gemini-2.5-flash");
    let journal = journal(&harness.store);
    assert!(!journal.contains(KEY) && !journal.contains(header));
}

const COUNTED_REPLY: &str = "Synthetic counted reply.";

// Enough count replies for every text one Send counts.
fn count_replies(reply: impl Fn() -> Reply) -> Vec<Reply> { (0..64).map(|_| reply()).collect() }

// Where a counted Send stopped: in preparation, or after its reply was stored.
#[derive(Debug, PartialEq)]
enum Ended { Preparation(PreparationError), AfterReply(Option<String>) }

// One Send of the stock `model` from a fresh conversation, its count requests answered in turn by `counts`: the stored
// reply's input tokens and follow-up or where the Send failed, and the count requests, each checked against the TS request.
async fn counted_send(model: &str, count_api: bool, minimum: u32, counts: Vec<Reply>)
    -> (Result<(Value, Option<FollowUp>), Ended>, Vec<loopback::Request>) {
    let count_server = loopback::serve(counts).await;
    let server = loopback::serve(vec![Reply::Respond { status: "200 OK",
        body: json!({"candidates":[{"content":{"parts":[{"text":COUNTED_REPLY}]}}]}).to_string().into_bytes() }]).await;
    let mut harness = widened_harness(json!({"aiModel": model}),
        json!({"googleClaudeTokenizing": count_api, "autoContinueChat": false, "autoContinueMinTokens": minimum}));
    let ticket = harness.reserve();
    let origin = url::Url::parse(&count_server.origin).unwrap();
    let outcome = match OPENAI_MEMORY_LOOPBACK.scope(origin, harness.prepare(&ticket)).await.unwrap() {
        ReadyPreparation::Ready(mut ready) => {
            ready.set_gemini_test_origin(&server.origin);
            ready.set_google_count_test_origin(&count_server.origin);
            let execution = finish(harness.execute(ready)).await;
            // TS stores the reply before it counts it.
            let row = harness.messages().pop().unwrap();
            assert_eq!(row["data"], COUNTED_REPLY, "{model}");
            match phase(&execution) {
                Phase::Completed => Ok((row["generationInfo"]["inputTokens"].clone(), execution.result.unwrap().follow_up)),
                Phase::Failed => {
                    assert!(execution.result.unwrap().follow_up.is_none(), "{model}");
                    let failure = &execution.diagnostic.as_ref().unwrap().failure;
                    assert_eq!((failure.category.as_str(), failure.stage.as_deref()), ("tokenizer", Some("output")), "{model}");
                    Err(Ended::AfterReply(failure.detail.clone()))
                }
                other => panic!("{model}: {other:?} {execution:?}"),
            }
        }
        ReadyPreparation::Failed { error, .. } => {
            assert!(server.requests().is_empty(), "{model}");
            assert!(!format!("{error:?}").contains(KEY), "{model}");
            Err(Ended::Preparation(error))
        }
        other => panic!("{model}: {other:?}"),
    };
    assert!(!journal(&harness.store).contains(KEY), "{model}");
    let requests = count_server.requests();
    for request in &requests {
        assert_eq!(request.method, "POST", "{model}");
        assert_eq!(request.path, format!("/v1beta/models/{model}:countTokens?key={KEY}"), "{model}");
        assert_eq!(request.header("content-type"), Some("application/json"), "{model}");
        assert_eq!(request.header("authorization"), None, "{model}");
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        let text = body["contents"][0]["parts"][0]["text"].as_str().unwrap();
        assert_eq!(body, json!({"contents":[{"parts":[{"text":text}]}]}), "{model}");
    }
    (outcome, requests)
}

#[tokio::test]
async fn gemini_counts_fall_back_to_gemma_or_fail_as_typescript_does() {
    // No reply here is a 200, so no answer of this model is kept for the session.
    let model = "gemini-2.5-flash-lite";
    let (gemma, asked) = counted_send(model, false, 2, Vec::new()).await;
    assert!(matches!(&gemma, Ok((tokens, None)) if tokens.is_u64()) && asked.is_empty(), "{gemma:?}");
    // A count request that fails throws before the Send.
    let (failed, asked) = counted_send(model, true, 2, Vec::new()).await;
    assert_eq!(failed, Err(Ended::Preparation(PreparationError::Tokenizer("google_count_failed".into()))));
    assert_eq!(asked.len(), 1);
    // Any other status counts that text with Gemma and is asked again next time.
    let unavailable = || Reply::Respond { status: "500 Internal Server Error", body: br#"{"error":"Synthetic unavailable."}"#.to_vec() };
    let (fallback, asked) = counted_send(model, true, 2, count_replies(unavailable)).await;
    assert!(!asked.is_empty());
    assert_eq!(fallback, gemma);
    let (again, asked_again) = counted_send(model, true, 2, count_replies(unavailable)).await;
    assert_eq!((again, asked_again.len()), (gemma, asked.len()));
    // TS also counts the reply once it is stored, so a request that fails there ends the Send after the row.
    let reply_body = &asked.last().unwrap().body;
    let reply: Value = serde_json::from_slice(reply_body).unwrap();
    assert_eq!(reply["contents"][0]["parts"][0]["text"], COUNTED_REPLY);
    assert_eq!(asked.iter().filter(|request| &request.body == reply_body).count(), 1);
    let (after, asked_after) = counted_send(model, true, 2, (1..asked.len()).map(|_| unavailable()).collect()).await;
    assert_eq!((after, asked_after.len()), (Err(Ended::AfterReply(Some("google_count_failed".into()))), asked.len()));
    let (ordinary, requests) = counted_send(model, true, 0, count_replies(unavailable)).await;
    assert_eq!(ordinary.unwrap().1, None);
    assert_eq!(requests.last().map(|request| &request.body), Some(reply_body), "ordinary Send counts the stored reply");
    assert_eq!(requests.len(), asked.len());
}

#[tokio::test]
async fn gemini_stop_during_output_count_keeps_the_paid_reply_without_continuing() {
    stop_during_output_count(false).await;
    stop_during_output_count(true).await;
}

async fn stop_during_output_count(streamed_continue: bool) {
    let text = if streamed_continue { "Synthetic pending streamed suffix" } else { "Synthetic unfinished reply" };
    let body = json!({"candidates":[{"content":{"parts":[{"text":text}]}}]}).to_string();
    let reply = if streamed_continue {
        Reply::EventStream { content_type: Some("text/event-stream"), steps: vec![(format!("data: {body}\n\n").into_bytes(), None)], interrupted: false }
    } else {
        Reply::Respond { status: "200 OK", body: body.into_bytes() }
    };
    let server = loopback::serve(vec![reply]).await;
    // Leave the session count cache untouched and hold only the request for the applied reply.
    let prompt = loopback::serve(count_replies(|| Reply::Respond { status: "503 Service Unavailable", body: b"{}".to_vec() })).await;
    let output = loopback::serve(vec![Reply::HoldHeaders]).await;
    let mut harness = widened_harness(json!({"aiModel":"gemini-2.5-flash-lite"}),
        json!({"googleClaudeTokenizing":true, "autoContinueChat":true, "useStreaming":streamed_continue}));
    if streamed_continue { harness.intent.mode = crate::native_generation::inputs::SendMode::Continue { used_continue_tokens: 0 }; }
    let before = harness.messages();
    let mut ready = OPENAI_MEMORY_LOOPBACK.scope(url::Url::parse(&prompt.origin).unwrap(), harness.ready()).await;
    let ticket = ready.ticket().clone();
    ready.set_gemini_test_origin(&server.origin);
    ready.set_google_count_test_origin(&output.origin);
    let task = harness.execute(ready);
    output.seen().await;
    let at_stop = harness.messages();
    service::cancel_generation(&mut harness.store, &ticket).unwrap();
    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Cancelled, "{execution:?}");
    assert_eq!(execution.result.unwrap().follow_up, None);

    let mut reopened = harness.store.open_native_job_store().unwrap();
    let status = service::resolve_owner(&mut reopened, &ticket).unwrap();
    assert_eq!((status.phase, status.checkpoint.0, status.follow_up), (Phase::Cancelled, 1, None));
    let stored = reopened.read_conversation("character", "conversation", None).unwrap().unwrap().value;
    let rows = stored["message"].as_array().unwrap();
    if streamed_continue {
        let mut expected = before;
        let tail = expected.last_mut().unwrap();
        tail["data"] = json!(format!("{}{text}", tail["data"].as_str().unwrap().trim_start()));
        let info = &rows.last().unwrap()["generationInfo"];
        assert_eq!(info["generationId"], status.message_id);
        tail["generationInfo"] = info.clone();
        tail["promptInfo"] = json!({});
        assert_eq!(rows, &expected);
    } else {
        assert_eq!(rows.len(), before.len() + 1);
        assert_eq!(&rows[..before.len()], before.as_slice());
        assert_eq!(rows.last().unwrap()["data"], text);
    }
    assert_eq!(rows, &at_stop);
    assert_eq!(server.requests().len(), 1);
    let asked = output.requests();
    assert_eq!(asked.len(), 1);
    let counted: Value = serde_json::from_slice(&asked[0].body).unwrap();
    assert_eq!(counted["contents"][0]["parts"][0]["text"], text);
}

#[tokio::test]
async fn gemini_counts_through_the_google_count_api_and_keeps_its_answers() {
    let model = "gemini-2.0-flash";
    let (gemma, _) = counted_send(model, false, 2, Vec::new()).await;
    // Only the one-token API answer puts COUNTED_REPLY below the two-token minimum.
    let one = || Reply::Respond { status: "200 OK", body: br#"{"totalTokens":1}"#.to_vec() };
    let (counted, asked) = counted_send(model, true, 2, count_replies(one)).await;
    assert!(!asked.is_empty());
    assert_eq!(asked.iter().map(|request| request.body.clone()).collect::<BTreeSet<_>>().len(), asked.len(), "each text is asked once");
    let (counted, follow_up) = counted.unwrap();
    let (gemma, local_follow_up) = gemma.unwrap();
    assert_eq!(local_follow_up, None);
    assert_eq!(follow_up, Some(FollowUp::Continue { used_continue_tokens: 1, unfinished: false }));
    let (counted, gemma) = (counted.as_u64().unwrap(), gemma.as_u64().unwrap());
    assert!(counted < gemma, "{counted} API tokens, {gemma} Gemma tokens");
    // The answers outlive the Send, the stored reply's included, as TS keeps its count cache for the session; with no
    // reply left on the server, a request for any of them would fail the Send.
    let (remembered, asked) = counted_send(model, true, 2, Vec::new()).await;
    assert_eq!((remembered, asked.len()), (Ok((json!(counted), follow_up)), 0));
}

#[tokio::test]
async fn a_google_count_past_a_request_limit_fails_the_send_as_a_count() {
    let server = loopback::serve(Vec::new()).await;
    let mut harness = super::output_harness(&server.origin, &json!({
        "root":{"google":{"accessToken":"k".repeat(owner::MAX_URL_BYTES)},"googleClaudeTokenizing":true},
        "preset":{"aiModel":"gemini-2.5-pro"}
    }));
    let ticket = harness.reserve();
    let origin = url::Url::parse(&server.origin).unwrap();
    let result = OPENAI_MEMORY_LOOPBACK.scope(origin, harness.prepare(&ticket)).await.unwrap();
    let ReadyPreparation::Failed { error, status } = result else { panic!("{result:?}") };
    assert_eq!((error, status.phase), (PreparationError::Tokenizer("google_count_failed".into()), Phase::Failed));
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn lua_google_counts_commit_the_memoized_total_gemma_fallback_and_caught_failure() {
    use crate::native_generation::{commands, prepare::PREPARATION_LIMITS};
    use crate::native_tokenizer::GenerationCounter;
    use risunest_ir::{Budget, Text};
    use risunest_tokenizer::id::TokenizerId;

    commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    const GEMMA: &str = "Lua 단어 수를 세어 주세요.";
    let first_listener = format!(r#"
        listenEdit("editRequest", function(id, messages)
            getTokens('wrong key', 'Lua denied'):await()
            getTokens(id, 'Lua unfinished')
            local fallback = getTokens(id, '{GEMMA}'):await()
            setChatVar(id, 'fallback', string.format('%d', fallback))
            return messages
        end)
    "#);
    let next_listener = r#"
        listenEdit("editRequest", function(id, messages)
            local first = getTokens(id, 'Lua memo'):await()
            local again = getTokens(id, 'Lua memo'):await()
            local caught = getTokens(id, 'Lua offline'):catch(function(e) return e.message end):await()
            setChatVar(id, 'counts', string.format('%d/%d', first, again))
            setChatVar(id, 'caught', caught)
            return messages
        end)
    "#;
    // The awaited request can finish only once the unawaited one is in flight, in either TCP arrival order.
    let held = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let closed = release.clone();
    let route = Arc::new(move |request: &loopback::Request| {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        match body["contents"][0]["parts"][0]["text"].as_str().unwrap() {
            "Lua unfinished" => {
                held.notify_one();
                Some(Reply::Stream(vec![(Vec::new(), Some(Arc::default()))]))
            }
            GEMMA => Some(super::gated(&held, Reply::Respond { status: "503 Service Unavailable", body: Vec::new() })),
            "Lua memo" => Some(super::gated(&closed, Reply::Respond { status: "200 OK", body: br#"{"totalTokens":37}"#.to_vec() })),
            "Lua offline" => None,
            _ => Some(Reply::Respond { status: "200 OK", body: br#"{"totalTokens":1}"#.to_vec() }),
        }
    });
    let counts = loopback::serve(count_replies(|| Reply::Route(route.clone()))).await;
    let server = loopback::serve(vec![Reply::Respond { status: "200 OK",
        body: json!({"candidates":[{"content":{"parts":[{"text":COUNTED_REPLY}]}}]}).to_string().into_bytes() }]).await;
    let listener = |code: &str| json!({"comment":"","type":"manual","conditions":[],"effect":[{"type":"triggerlua","code":code}]});
    let mut harness = super::output_harness(&server.origin, &json!({
        "root":{"google":{"accessToken":KEY},"googleClaudeTokenizing":true,"useStreaming":false,"requestRetrys":0},
        "preset":{"aiModel":"gemini-2.5-pro"},
        "character":{"lowLevelAccess":false,"triggerscript":[listener(&first_listener),listener(next_listener)]}
    }));
    let origin = url::Url::parse(&counts.origin).unwrap();
    // The next listener cannot finish until the previous listener's unfinished request has closed.
    let preparing = OPENAI_MEMORY_LOOPBACK.scope(origin, harness.ready());
    let resume = async { counts.stream_closed().await; release.notify_one(); };
    let (mut ready, ()) = tokio::time::timeout(std::time::Duration::from_secs(60), async { tokio::join!(preparing, resume) })
        .await.expect("Lua request listeners did not finish");
    ready.set_gemini_test_origin(&server.origin);
    ready.set_google_count_test_origin(&counts.origin);
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
    assert_eq!(harness.messages().last().unwrap()["data"], COUNTED_REPLY);
    let budget = Budget::new(PREPARATION_LIMITS, Arc::default()).unwrap();
    let gemma = GenerationCounter::resolve(TokenizerId::Gemma).unwrap()
        .evaluate(&Text::from_str(GEMMA, &budget).unwrap(), &budget).unwrap();
    let stored = harness.conversation();
    assert_eq!(stored["scriptstate"]["$fallback"], gemma.to_string());
    assert_eq!(stored["scriptstate"]["$counts"], "37/37");
    assert_eq!(stored["scriptstate"]["$caught"], "Token count failed");
    assert!(!journal(&harness.store).contains(KEY));
    let mut asked = Vec::new();
    for request in counts.requests() {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        let text = body["contents"][0]["parts"][0]["text"].as_str().unwrap();
        if text.starts_with("Lua ") {
            assert_eq!(request.path, format!("/v1beta/models/gemini-2.5-pro:countTokens?key={KEY}"));
            asked.push(text.to_owned());
        }
    }
    asked.sort();
    assert_eq!(asked, ["Lua memo", "Lua offline", "Lua unfinished", GEMMA]);
}
