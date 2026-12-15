use super::{finish, gemini_send::{replay_reply, widened_harness}, journal, loopback, openai_send_oracle_support::assert_reopened_send,
    phase, service, setup_database, Harness, OwnerExecution, Phase, Reply};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde_json::{json, Value};

fn synthetic_key() -> &'static str {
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
static VERTEX_SENDS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn account(name: &str) -> String { format!("{name}@synthetic.iam.gserviceaccount.com") }

fn harness_for(name: &str, key: &str, retries: u32) -> Harness {
    let email = if name.is_empty() { String::new() } else { account(name) };
    widened_harness(json!({"aiModel":"gemini-2.5-flash-vertex"}), json!({
        "google":{"projectId":"synthetic-project","accessToken":"synthetic-studio-key"},
        "vertexRegion":"us-central1","vertexClientEmail":email,"vertexPrivateKey":key,
        "vertexAccessToken":STORED,"vertexAccessTokenExpires":STORED_EXPIRY,"requestRetrys":retries,
    }))
}

fn minted(token: &str) -> Reply {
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
#[ignore = "requires a fresh Vertex TypeScript Send capture"]
async fn vertex_send_matches_typescript() {
    let _guard = VERTEX_SENDS.lock().await;
    let path = std::env::var_os("RISUNEST_VERTEX_SEND_ORACLE").expect("fresh Vertex Send capture");
    let oracle: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(oracle["schema"], 1);
    let cases = oracle["cases"].as_array().unwrap();
    assert_eq!(cases.iter().map(|case| case["id"].as_str().unwrap()).collect::<Vec<_>>(),
        ["regional-mint", "reuse", "expired", "stored", "missing", "mint-error", "exhausted", "exhausted-retries"]);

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
