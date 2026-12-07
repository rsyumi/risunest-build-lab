use super::{
    finish, loopback,
    openai_send_oracle_support::{assert_reopened_send, assert_request, replay_reply},
    owner, service, setup_database, wait_for_live_text, ReadyPreparation,
};
use serde_json::{json, Value};

#[tokio::test]
#[ignore = "requires the fresh stock DeepSeek TypeScript Send capture"]
async fn live_deepseek_send_matches_fresh_typescript_oracle() {
    let path = std::env::var_os("RISUNEST_STOCK_DEEPSEEK_SEND_ORACLE")
        .expect("fresh DeepSeek Send capture");
    let oracle: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(oracle["schema"], 1);
    let cases = oracle["cases"].as_array().unwrap();
    assert_eq!(
        cases.iter().map(|case| case["id"].as_str().unwrap()).collect::<Vec<_>>(),
        ["chat-buffered-prefix", "reasoner-buffered-prefix", "v4-pro-off-buffered",
         "v4-flash-high-stream", "v4-pro-max-bound-stop"],
    );
    let observed_tokens = |index: usize| cases[index]["output"]["generationInfo"]["inputTokens"].as_u64().unwrap();
    assert_eq!(observed_tokens(0), observed_tokens(1), "both legacy models use the same tokenizer");
    assert_ne!(observed_tokens(0), observed_tokens(2), "same history must distinguish legacy and V4 tokenizers");

    for case in cases {
        let id = case["id"].as_str().unwrap();
        let db = &case["database"];
        let key = db["root"]["OaiCompAPIKeys"]["deepseek"].as_str().unwrap();
        assert!(key.starts_with("synthetic-"), "only synthetic credentials may be replayed");
        let mut database = db["root"].clone();
        database["botPresets"] = db["presets"].clone();
        database["characters"] = json!([db["character"]]);
        let mut harness = setup_database(database);
        harness.intent.effective_preset_id = case["effectivePresetId"].as_str().unwrap().into();
        assert_eq!(json!(harness.messages()), db["character"]["chats"][0]["message"], "{id}");
        let ticket = service::reserve_ollama(&mut harness.store, &harness.intent)
            .unwrap_or_else(|error| panic!("{id}: admission failed: {error:?}"));
        let mut ready = match harness.prepare(&ticket).await {
            Ok(ReadyPreparation::Ready(ready)) => ready,
            other => panic!("{id}: preparation did not become ready: {other:?}"),
        };

        let expected_requests = case["requests"].as_array().unwrap();
        assert_eq!(expected_requests.len(), 1, "{id}");
        let expected = &expected_requests[0];
        let server = loopback::serve(vec![replay_reply(&expected["reply"])]).await;
        ready.set_deepseek_test_origin(&server.origin);
        let running = harness.execute(ready);
        if case["stopped"] == true {
            server.seen().await;
            let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket)
                .unwrap_or_else(|| panic!("{id}: no live stream after dispatch"));
            let text = case["output"]["text"].as_str().unwrap();
            wait_for_live_text(&live, |observed| observed == text).await;
            service::cancel_generation(&mut harness.store, &ticket).unwrap();
            server.stream_closed().await;
        }
        let execution = finish(running).await;
        let requests = server.requests();
        assert_eq!(requests.len(), 1, "{id}: {execution:?}");
        assert_request(&requests[0], expected, "https://api.deepseek.com", id);
        assert_reopened_send(&harness, &ticket, &execution, case, key);
    }
}
