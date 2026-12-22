//! Errors a send reports.
use super::{finish, output_harness, phase, serve, Phase, Reply};
use serde_json::json;

// The models are asked one after the other, so the address of a fallback counts only once the send gets to it.
#[tokio::test]
async fn an_ollama_fallback_without_a_usable_address_fails_only_the_send_that_reaches_it() {
    for (address, reply, expected) in [("http://[", "Reply.", Phase::Completed), ("http://[", " ", Phase::Failed),
        ("https://synthetic-user@host.invalid", " ", Phase::Failed)] {
        let body = json!({"choices":[{"message":{"role":"assistant","content":reply}}]});
        let server = serve(vec![Reply::Respond { status: "200 OK", body: body.to_string().into_bytes() }]).await;
        let mut harness = output_harness(address, &json!({
            "root":{"openAIKey":"synthetic-openai-key","requestRetrys":0},
            "preset":{"aiModel":"gpt4o","fallbackModels":{"model":["gpt4o","ollama-hosted"]},"fallbackWhenBlankResponse":true}
        }));
        let before = harness.messages();
        let mut ready = harness.ready().await;
        ready.set_openai_direct_test_url(format!("{}/v1/chat/completions", server.origin));
        let execution = finish(harness.execute(ready)).await;
        assert_eq!(phase(&execution), expected, "{address} {reply:?}: {execution:?}");
        assert_eq!(server.requests().len(), 1, "{address} {reply:?}");
        if expected == Phase::Completed {
            assert_eq!(harness.messages().last().unwrap()["data"], reply);
            continue;
        }
        assert_eq!(harness.messages(), before, "{address}");
        assert_eq!(String::from_utf16_lossy(execution.diagnostic.unwrap().message.as_deref().unwrap()), "Invalid URL", "{address}");
    }
}
