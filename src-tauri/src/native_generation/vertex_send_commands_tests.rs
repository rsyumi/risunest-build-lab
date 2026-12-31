use super::{finish, gemini_send::{replay_reply, widened_harness}, journal, loopback, openai_send_oracle_support::assert_reopened_send,
    page_host, phase, service, setup_database, Harness, OwnerExecution, Phase, Reply};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde_json::{json, Value};

pub(super) fn synthetic_key() -> &'static str {
    static KEY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    KEY.get_or_init(|| {
        let cases: Value = serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/providers/google/requests.cases.json")).unwrap();
        cases["baseDb"]["vertexPrivateKey"].as_str().unwrap().to_owned()
    })
}

const NOW: i64 = 1_800_000_000_000;
const STORED: &str = "synthetic-vertex-stored";
const STORED_EXPIRY: i64 = 4_102_444_800_000;
const MINTED: &str = "synthetic-vertex-minted";

// A send on a different account replaces the process-wide token cache.
pub(super) static VERTEX_SENDS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn account(name: &str) -> String { format!("{name}@synthetic.iam.gserviceaccount.com") }

fn vertex_root(name: &str, key: &str, retries: u32) -> Value {
    let email = if name.is_empty() { String::new() } else { account(name) };
    json!({
        "google":{"projectId":"synthetic-project","accessToken":"synthetic-studio-key"},
        "vertexRegion":"us-central1","vertexClientEmail":email,"vertexPrivateKey":key,
        "vertexAccessToken":STORED,"vertexAccessTokenExpires":STORED_EXPIRY,"requestRetrys":retries,
    })
}

fn harness_for(name: &str, key: &str, retries: u32) -> Harness {
    widened_harness(json!({"aiModel":"gemini-2.5-flash-vertex"}), vertex_root(name, key, retries))
}

pub(super) fn bind_image_writer(harness: &mut Harness) -> crate::test_app::MockApp {
    use tauri::Manager;
    let app = crate::test_app::mock_app();
    app.manage(crate::native_media::ipc::NativeMediaIpcState::default());
    harness.host = harness.host.clone().with_inlay_writer(app.handle().clone());
    app
}

pub(super) fn minted(token: &str) -> Reply {
    Reply::Respond { status: "200 OK", body: json!({"access_token":token}).to_string().into_bytes() }
}

fn assert_mint(request: &loopback::Request, email: &str, now_ms: i64) {
    assert_eq!(request.header("host"), Some("oauth2.googleapis.com"));
    assert_eq!(request.method, "POST");
    assert!(request.path == "/token" && request.header("authorization").is_none());
    assert_eq!(request.header("content-type"), Some("application/x-www-form-urlencoded"));
    let jwt = request.body.strip_prefix(b"grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Ajwt-bearer&assertion=")
        .expect("JWT bearer exchange");
    let parts = jwt.split(|byte| *byte == b'.').collect::<Vec<_>>();
    assert_eq!(parts.len(), 3);
    let claims: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
    assert_eq!(claims["iss"], email);
    assert_eq!(claims["iat"], now_ms / 1000);
    assert_eq!(claims["exp"], now_ms / 1000 + 3600);
    assert_eq!(claims["aud"], "https://oauth2.googleapis.com/token");
    assert!(!parts[2].is_empty());
}

fn assert_bearer(request: &loopback::Request, token: &str) {
    assert!(request.header("authorization").and_then(|value| value.strip_prefix("Bearer ")) == Some(token));
    assert!(!request.path.contains("key=") && !request.path.contains(token));
}

fn diagnostic(execution: &OwnerExecution) -> String {
    String::from_utf16_lossy(execution.diagnostic.as_ref().unwrap().message.as_ref().unwrap())
}

fn assert_private(harness: &Harness, execution: &OwnerExecution, requests: &[loopback::Request]) {
    let mut visible = format!("{} {} {execution:?}", journal(&harness.store), harness.conversation());
    if let Some(message) = execution.diagnostic.as_ref().and_then(|detail| detail.message.as_ref()) {
        visible.push_str(&String::from_utf16_lossy(message));
    }
    assert!(!visible.contains("BEGIN PRIVATE KEY") && !visible.contains(MINTED) && !visible.contains(STORED));
    for request in requests {
        if let Some((_, jwt)) = url::form_urlencoded::parse(&request.body).find(|(name, _)| name == "assertion") {
            assert!(!visible.contains(jwt.as_ref()), "OAuth assertion escaped the transport");
        }
    }
}

#[tokio::test]
async fn vertex_tool_rounds_keep_the_bearer_out_of_follow_up_bodies_and_records() {
    let _guard = VERTEX_SENDS.lock().await;
    let call = |id: &str| Reply::Respond { status: "200 OK", body: json!({"candidates":[{"content":{"parts":[
        {"text":format!("Rolling {MINTED}")},
        {"functionCall":{"id":id,"name":"rollDice","args":{"notation":"1d1","echo":MINTED}}}
    ]}}]}).to_string().replace("synthetic-", r"\u0073ynthetic-").into_bytes() };
    let done = Reply::Respond { status: "200 OK", body: json!({"candidates":[{"content":{"parts":[
        {"text":format!("Done {MINTED}")}
    ]}}]}).to_string().into_bytes() };
    let server = loopback::serve(vec![minted(MINTED), call("first"), call("second"), done]).await;
    let mut root = vertex_root("tools", synthetic_key(), 0);
    root["modules"] = json!([{"id":"tool","mcp":{"url":"internal:dice"}}]);
    root["enabledModules"] = json!(["tool"]);
    root["rememberToolUsage"] = json!(true);
    let mut harness = widened_harness(json!({"aiModel":"gemini-2.5-flash-vertex"}), root);
    let mut ready = harness.ready().await;
    ready.set_vertex_test_origin(&server.origin, NOW);
    ready.attach_tools(crate::native_mcp::tests::standard().as_ref().clone());
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
    let requests = server.requests();
    assert_eq!(requests.len(), 4);
    assert_mint(&requests[0], &account("tools"), NOW);
    for request in &requests[1..] {
        assert_bearer(request, MINTED);
        assert_eq!(request.header("host"), Some("us-central1-aiplatform.googleapis.com"));
        assert_eq!(request.path, requests[1].path);
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert!(!body.to_string().contains(MINTED), "bearer in Gemini tool request");
    }
    let chat = harness.conversation();
    for id in ["first", "second"] {
        assert_eq!(chat["toolCalls"][id]["call"]["arg"], json!({"notation":"1d1","echo":"[redacted]"}));
    }
    assert!(harness.messages().last().unwrap()["data"].as_str().unwrap().ends_with("Done [redacted]"));
    assert_private(&harness, &execution, &requests);
}

#[tokio::test]
async fn vertex_capture_excludes_credentials_and_auth_echoes_with_masking_off() {
    use crate::native_generation::{hypa_http_tests::isolate_loopback_test, provider_http};
    use risunest_network_log::{Query, Recorder, Settings};

    if isolate_loopback_test(concat!(module_path!(), "::vertex_capture_excludes_credentials_and_auth_echoes_with_masking_off")) { return; }
    let _guard = VERTEX_SENDS.lock().await;
    let directory = tempfile::tempdir().unwrap();
    let recorder = Recorder::open(directory.path().join("recent"), directory.path().join("retained")).unwrap();
    recorder.configure(Settings { enabled: true, hide_auth: false, capture_binary: true, ..Default::default() }).unwrap();
    risunest_network_log::install(recorder.clone());

    let echo = Reply::Respond { status: "403 Forbidden", body: format!("Rejected {MINTED}").into_bytes() };
    let server = loopback::serve(vec![minted(MINTED), echo]).await;
    let mut harness = harness_for("capture", synthetic_key(), 0);
    let mut ready = harness.ready().await;
    ready.set_vertex_test_origin(&server.origin, NOW);
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Failed);
    let logs = recorder.list(Query::default()).unwrap().items;
    for (source, status) in [(provider_http::VERTEX_TOKEN_SOURCE, 200), (provider_http::VERTEX_SOURCE, 403)] {
        let row = logs.iter().find(|row| row.source == source).expect("missing Vertex exchange");
        let record = recorder.record(row.id.clone()).unwrap();
        assert_eq!(record.response.status, Some(status));
        for message in [&record.request, &record.response] {
            assert!(message.headers.is_empty(), "unmasked Vertex headers were recorded");
            assert_eq!(message.body.captured_bytes, 0);
        }
    }
    recorder.shutdown();
    assert_bearer(&server.requests()[1], MINTED);
}

#[tokio::test]
async fn recorded_requests_carry_the_reply_they_were_sent_for() {
    use crate::native_generation::hypa_http_tests::isolate_loopback_test;
    use risunest_network_log::{Query, Recorder, Replies, Settings};

    if isolate_loopback_test(concat!(module_path!(), "::recorded_requests_carry_the_reply_they_were_sent_for")) { return; }
    let _guard = VERTEX_SENDS.lock().await;
    let directory = tempfile::tempdir().unwrap();
    let recorder = Recorder::open(directory.path().join("recent"), directory.path().join("retained")).unwrap();
    recorder.configure(Settings { enabled: true, ..Default::default() }).unwrap();
    risunest_network_log::install(recorder.clone());

    let token = std::sync::Arc::new(tokio::sync::Notify::new());
    let parts = |parts: Value| Reply::Respond { status: "200 OK", body: json!({"candidates":[{"content":{"parts":parts}}]}).to_string().into_bytes() };
    let server = loopback::serve(vec![
        // The first reply: a token, a failed try, its retry and the fallback model.
        minted(MINTED), Reply::Respond { status: "503 Service Unavailable", body: b"Busy".to_vec() },
        Reply::Respond { status: "403 Forbidden", body: b"Rejected".to_vec() },
        Reply::Respond { status: "200 OK", body: br#"{"message":{"role":"assistant","content":"Fallback."},"done":true}"#.to_vec() },
        // The second reply: a tool round and the round after it.
        parts(json!([{"functionCall":{"id":"first","name":"rollDice","args":{"notation":"1d1"}}}])), parts(json!([{"text":"Done."}])),
        // The third reply, whose token comes after its library was replaced.
        Reply::Gated(token.clone(), Box::new(minted(MINTED))), parts(json!([{"text":"Late."}])),
    ]).await;
    let mut root = vertex_root("replies", synthetic_key(), 1);
    root["ollamaURL"] = json!(server.origin);
    root["ollamaModel"] = json!("synthetic");
    root["modules"] = json!([{"id":"tool","mcp":{"url":"internal:dice"}}]);
    root["enabledModules"] = json!(["tool"]);
    let mut harness = widened_harness(json!({"aiModel":"gemini-2.5-flash-vertex","fallbackModels":{"model":["","ollama-hosted"]}}), root);
    let mut replies = Vec::new();
    for sources in [vec!["native-generation-ollama", "native-generation-vertex", "native-generation-vertex", "native-generation-vertex-token"],
        vec!["native-generation-vertex", "native-generation-vertex"]] {
        let mut ready = harness.ready().await;
        ready.set_vertex_test_origin(&server.origin, NOW);
        ready.attach_tools(crate::native_mcp::tests::standard().as_ref().clone());
        let execution = finish(harness.execute(ready)).await;
        assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
        let reply = harness.messages().last().unwrap()["generationInfo"]["generationId"].as_str().unwrap().to_owned();
        let mut found = recorder.list(Query { replies: Replies::All, ..Query::default() }).unwrap().items
            .into_iter().filter(|item| item.reply_id.as_ref() == Some(&reply)).map(|item| item.source).collect::<Vec<_>>();
        found.sort();
        assert_eq!(found, sources);
        replies.push(reply);
    }
    assert_ne!(replies[0], replies[1]);
    let requests = server.requests();
    assert_eq!(requests.len(), 6);
    // The message view lists every try with its body and its model, but neither the token request nor the error text of Vertex.
    let vertex = format!("{}/…/models/gemini-2.5-flash:generateContent", server.origin);
    let ollama = format!("{}/api/chat", server.origin);
    for (reply, sent) in replies.iter().zip([[(1, &*vertex, "[REDACTED]"), (2, &vertex, "[REDACTED]"), (3, &ollama, "Fallback.")].as_slice(),
        &[(4, &vertex, "rollDice"), (5, &vertex, "Done.")]]) {
        let shown = harness.store.request_history().requests(reply);
        assert_eq!(shown.len(), sent.len());
        for (shown, &(index, url, response)) in shown.iter().zip(sent) {
            assert!(shown.body.as_bytes() == requests[index].body && !shown.truncated, "body {index}");
            assert_eq!(shown.url, url, "{index}");
            if index < 3 { assert_eq!(shown.response, response, "{index}"); } else { assert!(shown.response.contains(response), "{index}"); }
        }
    }
    // A library takes its requests along when another one replaces it, and its send under way adds none.
    let mut ready = harness.ready().await;
    ready.set_vertex_test_origin(&server.origin, NOW + 3_500_001);
    ready.attach_tools(crate::native_mcp::tests::standard().as_ref().clone());
    let late = ready.status().message_id.clone();
    let task = harness.execute(ready);
    while server.requests().len() < 7 { server.seen().await; }
    let stage = harness.store.replace_begin().unwrap();
    harness.store.replace_put_root(&stage.staging_id, &json!({"syntheticReplacement":true})).unwrap();
    harness.store.replace_put_presets(&stage.staging_id, &[]).unwrap();
    harness.store.replace_commit(&stage.staging_id, Some(harness.store.revision().unwrap())).unwrap();
    for reply in &replies { assert_eq!(harness.store.request_history().requests(reply), []); }
    token.notify_one();
    finish(task).await;
    assert_eq!(server.requests().len(), 8, "the send went on");
    assert_eq!(harness.store.request_history().requests(&late), []);
    recorder.shutdown();
}

#[tokio::test]
async fn vertex_cache_isolated_by_credentials() {
    let _guard = VERTEX_SENDS.lock().await;
    use crate::persistent_store::{RootMutation, WorkingSetCommit};
    let reply = |text: &str| Reply::Respond { status: "200 OK",
        body: json!({"candidates":[{"content":{"parts":[{"text":text}]}}]}).to_string().into_bytes() };
    let plain = "Synthetic reply.";
    let echo = format!("{plain} {MINTED} api42 ordinary-trace deleted-key");
    let refreshed = "synthetic-vertex-minted-fresh";
    let other = "synthetic-vertex-minted-other";
    let server = loopback::serve(vec![minted(MINTED), reply(plain), reply(&echo), minted(refreshed), reply(plain), minted(other), reply(plain)]).await;
    for (name, key, elapsed, mint, token) in [
        ("first", synthetic_key(), 0, true, MINTED),
        ("first", synthetic_key(), 3_500_000, false, MINTED),
        ("first", synthetic_key(), 3_500_001, true, refreshed),
        ("second", synthetic_key(), 3_500_002, true, other),
        ("second", "", 3_500_003, false, ""),
        ("", synthetic_key(), 3_500_004, false, ""),
    ] {
        let start = server.requests().len();
        let mut harness = harness_for(name, key, 0);
        let cached = !mint && !token.is_empty();
        if cached {
            harness.commit(WorkingSetCommit { root_mutations: Some(vec![
                RootMutation::Set { key: "applyAdditionalParamsToAll".into(), value: json!(true) },
                RootMutation::Set { key: "additionalParams".into(), value: json!([
                    ["header::apiKey","api42"], ["header::X-Trace","ordinary-trace"],
                    ["header::X-Api-Key","deleted-key"], ["header::X-Api-Key","{{none}}"]
                ]) },
            ]), ..Default::default() });
        }
        let mut ready = harness.ready().await;
        ready.set_vertex_test_origin(&server.origin, NOW + elapsed);
        let execution = finish(harness.execute(ready)).await;
        let requests = &server.requests()[start..];
        assert_private(&harness, &execution, requests);
        if key.is_empty() || name.is_empty() {
            assert_eq!(phase(&execution), Phase::Failed);
            assert!(diagnostic(&execution) == risunest_providers::google::token::MISSING_CREDENTIALS);
            assert!(requests.is_empty());
        } else {
            assert_eq!(phase(&execution), Phase::Completed);
            assert_eq!(requests.len(), if mint { 2 } else { 1 });
            if mint { assert_mint(&requests[0], &account(name), NOW + elapsed); }
            let sent = requests.last().unwrap();
            assert_bearer(sent, token);
            if cached {
                assert_eq!(sent.header("apikey"), Some("api42"));
                assert_eq!(sent.header("x-trace"), Some("ordinary-trace"));
                assert_eq!(sent.header("x-api-key"), None);
            }
            let expected = if cached { "Synthetic reply. [redacted] [redacted] ordinary-trace deleted-key" } else { plain };
            assert_eq!(harness.messages().last().unwrap()["data"], expected, "Vertex reply masks only effective credentials");
        }
        let root = harness.store.open_native_job_store().unwrap().read_root(None).unwrap().value;
        assert!(root["vertexAccessToken"] == STORED && root["vertexAccessTokenExpires"] == STORED_EXPIRY);
    }
}

#[tokio::test]
async fn vertex_oauth_stop_and_redirect() {
    let _guard = VERTEX_SENDS.lock().await;
    for stop in [true, false] {
        let reply = if stop { Reply::HoldHeaders } else {
            Reply::Respond { status: "307 Temporary Redirect\r\nLocation: /unexpected", body: Vec::new() }
        };
        let server = loopback::serve(vec![reply]).await;
        let mut harness = harness_for("oauth", synthetic_key(), 0);
        let before = harness.messages();
        let mut ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        ready.set_vertex_test_origin(&server.origin, NOW);
        let running = harness.execute(ready);
        if stop {
            server.seen().await;
            service::cancel_generation(&mut harness.store, &ticket).unwrap();
        }
        let execution = finish(running).await;
        assert_eq!(phase(&execution), if stop { Phase::Cancelled } else { Phase::Failed });
        assert!(harness.messages() == before);
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert_mint(&requests[0], &account("oauth"), NOW);
        assert_private(&harness, &execution, &requests);
    }
}

#[tokio::test]
async fn vertex_retries_and_redacts() {
    let _guard = VERTEX_SENDS.lock().await;
    for token_error in [true, false] {
        let replies = if token_error { vec![Reply::RejectBody] } else {
            vec![minted(MINTED), Reply::Respond { status: "503 Service Unavailable", body: b"Busy".to_vec() },
                Reply::Respond { status: "403 Forbidden", body: format!("Rejected {MINTED}").into_bytes() }]
        };
        let server = loopback::serve(replies).await;
        let mut harness = harness_for("retry", synthetic_key(), 1);
        let mut ready = harness.ready().await;
        ready.set_vertex_test_origin(&server.origin, NOW);
        let execution = finish(harness.execute(ready)).await;
        let requests = server.requests();
        assert_eq!(phase(&execution), Phase::Failed);
        assert_eq!(requests.len(), if token_error { 1 } else { 3 });
        assert_private(&harness, &execution, &requests);
        assert_mint(&requests[0], &account("retry"), NOW);
        let message = diagnostic(&execution);
        if token_error {
            assert!(message.contains("Failed to refresh google access token") && message.contains("[redacted]"));
        } else {
            for request in &requests[1..] { assert_bearer(request, MINTED); }
            assert!(message == "\"Rejected [redacted]\" (status: 403)");
        }
    }
}

#[tokio::test]
async fn vertex_image_send_mints_once_and_saves_the_gallery_alias() {
    for asked in [true, false] { vertex_image_round(false, asked).await; }
}

#[tokio::test]
async fn vertex_image_tool_failure_keeps_the_published_inlay_without_retry() {
    for asked in [true, false] { vertex_image_round(true, asked).await; }
}

async fn vertex_image_round(with_tool: bool, asked: bool) {
    let _guard = VERTEX_SENDS.lock().await;
    let mut png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(3, 2).write_to(&mut png, image::ImageFormat::Png).unwrap();
    let encoded = base64::engine::general_purpose::STANDARD.encode(png.get_ref());
    let image = json!({"inlineData":{"mimeType":"image/png","data":encoded}});
    let name = if with_tool { "image-tools" } else { "image" };
    let mut root = vertex_root(name, synthetic_key(), 1);
    let mut parts = vec![image];
    if with_tool {
        root["modules"] = json!([{"id":"dice","mcp":{"url":"internal:dice"}}]);
        root["enabledModules"] = json!(["dice"]);
        root["rememberToolUsage"] = json!(true);
        root["simplifiedToolUse"] = json!(false);
        parts.push(json!({"functionCall":{"id":"image_roll","name":"rollDice","args":{"notation":"1d1"}}}));
    }
    let reply = json!({"candidates":[{"content":{"parts":parts}}]});
    let mut replies = vec![minted(MINTED), Reply::Respond {
        status: "200 OK", body: serde_json::to_vec(&reply).unwrap(),
    }];
    if with_tool {
        replies.push(Reply::Respond { status: "503 Service Unavailable", body: b"Busy".to_vec() });
    }
    let server = loopback::serve(replies).await;
    // An image model never streams.
    root["useStreaming"] = json!(asked);
    root["risunestInlayFormat"] = json!("original");
    let sent_model = if asked { "gemini-2.5-flash-image" } else { "gemini-2.5-flash" };
    let model = format!("{sent_model}-vertex");
    let mut harness = widened_harness(json!({"aiModel":model}), root);
    let _app = bind_image_writer(&mut harness);
    let mut ready = harness.ready().await;
    ready.set_vertex_test_origin(&server.origin, NOW);
    if with_tool { ready.attach_tools(crate::native_mcp::tests::standard().as_ref().clone()); }
    let execution = finish(harness.execute(ready)).await;
    let requests = server.requests();
    assert_private(&harness, &execution, &requests);
    assert_eq!(phase(&execution), Phase::Completed);
    assert_eq!(requests.len(), if with_tool { 3 } else { 2 }, "unexpected exchange or image retry");
    assert_mint(&requests[0], &account(name), NOW);
    let sent = &requests[1];
    assert_bearer(sent, MINTED);
    assert_eq!(sent.header("host"), Some("us-central1-aiplatform.googleapis.com"));
    assert!(sent.path == format!("/v1/projects/synthetic-project/locations/us-central1/publishers/google/models/{sent_model}:generateContent"));
    let body: Value = serde_json::from_slice(&sent.body).unwrap();
    assert_eq!(body["generation_config"]["responseModalities"], if asked { json!(["TEXT","IMAGE"]) } else { Value::Null });
    if with_tool {
        assert!(body["tools"]["functionDeclarations"].as_array().unwrap().iter().any(|tool| tool["name"] == "rollDice"));
        let follow = &requests[2];
        assert_bearer(follow, MINTED);
        assert_eq!(follow.header("host"), sent.header("host"));
        assert_eq!(follow.path, sent.path);
        let body: Value = serde_json::from_slice(&follow.body).unwrap();
        assert!(!body.to_string().contains(MINTED));
        let contents = body["contents"].as_array().unwrap();
        assert!(contents[contents.len() - 2]["parts"].as_array().unwrap().ends_with(&parts));
        let rolled = "Rolled 1d1: 1 (Details: 1d1: [1] = 1)";
        assert_eq!(contents.last().unwrap()["parts"][0]["functionResponse"]["response"]["data"], rolled);
        assert_eq!(harness.conversation()["toolCalls"]["image_roll"]["response"][0]["text"], rolled);
        assert_eq!(execution.tool_alerts, ["Failed to fetch model response after tool execution"]);
    } else {
        assert!(body.get("tools").is_none());
    }

    let mut reopened = harness.store.open_native_job_store().unwrap();
    let saved = reopened.read_root(None).unwrap().value;
    assert!(saved["vertexAccessToken"] == STORED && saved["vertexAccessTokenExpires"] == STORED_EXPIRY);
    let page = reopened.gallery_page(&serde_json::from_value(json!({"type":"image"})).unwrap()).unwrap();
    assert_eq!(page.total, 1);
    let alias = &page.items[0].alias;
    assert_eq!(alias.metadata["charId"], "character");
    assert_eq!(alias.metadata["chatId"], "conversation");
    let cas = crate::asset_repository::PayloadCas::new(reopened.repository_root()).unwrap();
    assert_eq!(cas.read_object(alias.object_hash.as_ref().unwrap()).unwrap().unwrap(), png.into_inner());
    let messages = harness.messages();
    let row = messages.last().unwrap();
    assert_eq!(row["generationInfo"]["model"], model);
    let marker = format!("{{{{inlayeddata::{}}}}}", alias.key);
    let expected = if with_tool { format!("{marker}\n\n<tool_call>image_roll\u{f100}rollDice</tool_call>") } else { marker };
    assert_eq!(row["data"], expected);
}

#[tokio::test]
#[ignore = "requires a fresh Vertex TypeScript Send capture"]
async fn vertex_send_matches_typescript() {
    let _guard = VERTEX_SENDS.lock().await;
    let path = std::env::var_os("RISUNEST_VERTEX_SEND_ORACLE").expect("fresh Vertex Send capture");
    let oracle: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(oracle["schema"], 1);
    let cases = oracle["cases"].as_array().unwrap();
    assert_eq!(cases.iter().map(|case| case["id"].as_str().unwrap()).collect::<Vec<_>>(),
        ["regional-mint", "reuse", "expired", "stored", "missing", "mint-error", "exhausted", "exhausted-retries", "image-preset"]);

    // Keep the same origin across the two sends sharing a process token. Captures omit all credential material.
    let replacement = "synthetic-vertex-minted-replacement";
    let mut replies = Vec::new();
    for case in cases {
        // TypeScript uses the stored bearer here. Native must mint one with the current credentials instead.
        if case["id"] == "stored" { replies.push(minted(replacement)); }
        for step in case["result"]["requests"].as_array().unwrap() {
            let reply = &step["reply"];
            replies.push(if step["kind"] == "mint" && reply["status"] == 200 {
                assert!(reply["body"] == "");
                minted(MINTED)
            } else { replay_reply(reply) });
        }
    }
    let server = loopback::serve(replies).await;
    for case in cases {
        let id = case["id"].as_str().unwrap();
        let result = &case["result"];
        let db = &result["database"];
        let mut root = db["root"].clone();
        assert!(root["vertexPrivateKey"] == "" && root["vertexAccessToken"] == "", "{id}");
        assert!(root["googleClaudeTokenizing"] == false, "{id}");
        if id != "missing" { root["vertexPrivateKey"] = json!(synthetic_key()); }
        if matches!(id, "stored" | "expired") { root["vertexAccessToken"] = json!(STORED); }
        root["botPresets"] = json!([db["preset"]]);
        root["characters"] = json!([db["character"]]);
        let mut harness = setup_database(root);
        harness.intent.host = Some(page_host());
        let _app = (id == "image-preset").then(|| bind_image_writer(&mut harness));
        let before = harness.store.read_root(None).unwrap().value;
        let start = server.requests().len();
        let mut ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        ready.set_vertex_test_origin(&server.origin, NOW);
        let execution = finish(harness.execute(ready)).await;
        let requests = &server.requests()[start..];
        let expected = result["requests"].as_array().unwrap();
        assert_private(&harness, &execution, requests);
        let requests = if id == "stored" {
            assert!(before["vertexAccessToken"] == STORED && before["vertexAccessTokenExpires"].as_i64().unwrap() > NOW);
            assert_eq!(expected.len(), 1);
            assert_eq!(expected[0]["auth"], "stored");
            assert_eq!(requests.len(), 2);
            assert_mint(&requests[0], before["vertexClientEmail"].as_str().unwrap(), NOW);
            &requests[1..]
        } else { requests };
        assert_eq!(requests.len(), expected.len(), "{id}");
        for (request, step) in requests.iter().zip(expected) {
            assert_eq!(request.header("host"), step["host"].as_str(), "{id}");
            assert_eq!(request.header("content-type"), step["contentType"].as_str(), "{id}");
            assert_eq!(Some(request.method.as_str()), step["method"].as_str(), "{id}");
            assert!(Some(request.path.as_str()) == step["path"].as_str(), "{id}: request path");
            if step["kind"] == "mint" {
                assert_mint(request, before["vertexClientEmail"].as_str().unwrap(), NOW);
            } else {
                assert_eq!(step["kind"], "generate", "{id}");
                assert_eq!(step["auth"], if id == "stored" { "stored" } else { "minted" }, "{id}");
                assert_bearer(request, if id == "stored" { replacement } else { MINTED });
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                let expected_body: Value = serde_json::from_str(step["body"].as_str().unwrap()).unwrap();
                assert!(body == expected_body, "{id}: different generation body");
            }
        }

        let mut reopened = harness.store.open_native_job_store().unwrap();
        let after = reopened.read_root(None).unwrap().value;
        for key in ["vertexAccessToken", "vertexAccessTokenExpires"] {
            assert!(after[key] == before[key], "{id}: changed {key}");
        }
        if result["output"].is_null() {
            let status = service::resolve_owner(&mut reopened, &ticket).unwrap();
            assert_eq!(status.phase, Phase::Failed, "{id}");
            assert_eq!(phase(&execution), Phase::Failed, "{id}");
            assert!(execution.output.is_none(), "{id}");
            let conversation = reopened.read_conversation("character", "conversation", None).unwrap().unwrap().value;
            assert!(conversation["message"] == db["character"]["chats"][0]["message"], "{id}");
            let text = result["thrown"].as_str().unwrap_or_else(|| {
                let last = result["alerts"].as_array().unwrap().last().unwrap();
                assert_eq!(last["type"], "error", "{id}");
                last["msg"].as_str().unwrap()
            });
            assert!(diagnostic(&execution) == text, "{id}: different failure message");
            if id.starts_with("exhausted") {
                assert_eq!(execution.diagnostic.as_ref().unwrap().failure.http_status, Some(429), "{id}");
            }
        } else {
            let mut observation = result.clone();
            observation["id"] = json!(id);
            assert_reopened_send(&harness, &ticket, &execution, &observation, MINTED);
        }
    }
}
