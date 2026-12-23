use super::{
    finish, loopback,
    openai_send_oracle_support::{assert_reopened_send, assert_request, replay_reply},
    owner, page_host, service, setup_database, wait_for_live_text, ReadyPreparation,
};
use risunest_tokenizer::tiktoken::Encoding;
use serde_json::{json, Value};

#[tokio::test]
#[ignore = "requires the fresh stock NanoGPT TypeScript Send capture"]
async fn live_nanogpt_send_matches_fresh_typescript_oracle() {
    let path = std::env::var_os("RISUNEST_STOCK_NANOGPT_SEND_ORACLE")
        .expect("fresh NanoGPT Send capture");
    let oracle: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(oracle["schema"], 1);
    let cases = oracle["cases"].as_array().unwrap();
    assert_eq!(
        cases.iter().map(|case| case["id"].as_str().unwrap()).collect::<Vec<_>>(),
        ["catalog-buffered", "catalog-stream", "subscription-manual-stop"],
    );

    let token_delta = |encoding: Encoding| {
        let count = |index: usize| encoding.count(cases[index]["question"].as_str().unwrap()).unwrap() as i64;
        count(1) - count(0)
    };
    let observed_tokens = |index: usize| cases[index]["output"]["generationInfo"]["inputTokens"].as_i64().unwrap();
    let cl100k = token_delta(Encoding::Cl100kBase);
    assert_ne!(cl100k, token_delta(Encoding::O200kBase), "fixture must distinguish Cl100k and O200k");
    assert_eq!(observed_tokens(1) - observed_tokens(0), cl100k, "TypeScript NanoGPT input count delta");

    for case in cases {
        let id = case["id"].as_str().unwrap();
        let db = &case["database"];
        let key = db["root"]["nanogptKey"].as_str().unwrap();
        assert!(key.starts_with("synthetic-"), "only synthetic credentials may be replayed");
        let mut database = db["root"].clone();
        database["botPresets"] = db["presets"].clone();
        database["characters"] = json!([db["character"]]);
        let mut harness = setup_database(database);
        harness.intent.effective_preset_id = case["effectivePresetId"].as_str().unwrap().into();
        harness.intent.host = Some(page_host());
        let before = harness.messages();
        assert_eq!(json!(before), db["character"]["chats"][0]["message"], "{id}");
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
        ready.set_nanogpt_test_origin(&server.origin);
        let running = harness.execute(ready);
        if case["stopped"] == true {
            server.seen().await;
            let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket)
                .unwrap_or_else(|| panic!("{id}: no live stream after dispatch"));
            let expected_text = case["output"]["text"].as_str().unwrap();
            wait_for_live_text(&live, |text| text == expected_text).await;
            service::cancel_generation(&mut harness.store, &ticket).unwrap();
            server.stream_closed().await;
        }

        let execution = finish(running).await;
        let requests = server.requests();
        assert_eq!(requests.len(), 1, "{id}: {execution:?}");
        let request = &requests[0];
        assert_request(request, expected, "https://nano-gpt.com", id);
        assert_eq!(request.header("x-provider"), expected["headers"]["x-provider"].as_str(), "{id}");
        assert_reopened_send(&harness, &ticket, &execution, case, key);
    }
}
