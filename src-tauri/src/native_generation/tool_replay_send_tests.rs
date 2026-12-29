use super::{
    buffered_oracle, buffered_oracle_database, finish,
    openai_send_oracle_support::{assert_reopened_send, assert_request, replay_reply},
    serve, setup_database,
};
use serde_json::Value;

// The credential the TypeScript request carried, so the reopened store and the journal can be searched for it.
fn sent_key(request: &Value) -> String {
    if let Some(authorization) = request["headers"]["authorization"].as_str() {
        return authorization.strip_prefix("Bearer ").unwrap().to_owned();
    }
    let url = request["url"].as_str().unwrap();
    url.split_once("?key=").unwrap().1.to_owned()
}

#[tokio::test]
async fn stored_tool_calls_replay_matches_the_typescript_oracle_on_every_direct_route() {
    let (definitions, oracle) = buffered_oracle(
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/tool-replay/send.cases.json"),
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/tool-replay/send.expected.json"),
    );
    let first = &oracle["cases"][0]["result"];
    for (case, record) in definitions["cases"].as_array().unwrap().iter().zip(oracle["cases"].as_array().unwrap()) {
        let id = record["id"].as_str().unwrap();
        assert_eq!(case["id"], record["id"]);
        let result = &record["result"];
        let key = sent_key(&result["request"]);
        assert!(key.contains("synthetic"), "{id}: only synthetic credentials may be replayed");
        let server = serve(vec![replay_reply(&result["reply"])]).await;
        let origin = server.origin.clone();
        let mut harness = setup_database(buffered_oracle_database(first, result, &origin));
        let mut ready = harness.ready().await;
        assert!(server.requests().is_empty(), "{id}: preparing sent a request");
        let ticket = ready.ticket().clone();
        let host = match case["route"].as_str().unwrap() {
            "openai-chat" => { ready.set_openai_direct_test_url(format!("{origin}/v1/chat/completions")); "https://api.openai.com" }
            "openai-responses" => { ready.set_openai_direct_test_url(format!("{origin}/v1/responses")); "https://api.openai.com" }
            "openrouter" => { ready.set_openrouter_test_origin(&origin); "https://openrouter.ai" }
            "nanogpt" => { ready.set_nanogpt_test_origin(&origin); "https://nano-gpt.com" }
            "deepseek" => { ready.set_deepseek_test_origin(&origin); "https://api.deepseek.com" }
            "gemini" | "gemini-legacy" => { ready.set_gemini_test_origin(&origin); "https://generativelanguage.googleapis.com" }
            "gemini-custom" => { ready.set_gemini_test_origin(&origin); "https://synthetic-gemini-proxy.invalid" }
            "deepinfra" => { ready.set_deepinfra_test_origin(&origin); "https://api.deepinfra.com" }
            "mistral" => { ready.set_mistral_test_origin(&origin); "https://api.mistral.ai" }
            "mistral-custom" => { ready.set_mistral_test_origin(&origin); "https://synthetic-mistral-proxy.invalid" }
            other => panic!("{id}: unknown route {other}"),
        };
        let execution = finish(harness.execute(ready)).await;
        let requests = server.requests();
        assert_eq!(requests.len(), 1, "{id}: {execution:?}");
        assert_request(&requests[0], &result["request"], host, id);
        let mut observed = result.clone();
        observed["id"] = record["id"].clone();
        assert_reopened_send(&harness, &ticket, &execution, &observed, &key);
    }
}
