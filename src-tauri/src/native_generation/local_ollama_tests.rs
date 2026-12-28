//! A model on this device is asked directly.
use super::{loopback::{serve, Reply}, output_harness, view_hooks::bounded};
use serde_json::json;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_local_ollama_is_asked_without_the_proxy_of_the_system() {
    const CHILD: &str = "RISUNEST_TEST_LOCAL_OLLAMA_PROXY";
    if std::env::var_os(CHILD).is_none() {
        let module = module_path!().split_once("::").unwrap().1;
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("{module}::a_local_ollama_is_asked_without_the_proxy_of_the_system"), "--nocapture"])
            .env(CHILD, "1").env("HTTP_PROXY", "http://127.0.0.1:9").env("http_proxy", "http://127.0.0.1:9")
            .env_remove("NO_PROXY").env_remove("no_proxy").status().unwrap();
        assert!(status.success(), "{status}");
        return;
    }
    let server = serve(vec![Reply::Respond { status: "200 OK",
        body: json!({"message":{"role":"assistant","content":"Local."},"done":true}).to_string().into_bytes() }]).await;
    let mut harness = output_harness(&server.origin, &json!({"root":{"useStreaming":false,"requestRetrys":0},"preset":{"aiModel":"ollama-hosted"}}));
    let ready = harness.ready().await;
    let execution = bounded(harness.execute(ready)).await.unwrap();
    assert_eq!((server.requests().len(), harness.messages().last().unwrap()["data"].as_str()), (1, Some("Local.")), "{:?}", execution.diagnostic);
}
