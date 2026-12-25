use super::*;
use crate::native_generation::ollama_transport_tests::generation::loopback::{respond, serve, End, Reply as Answer, Server};
use crate::persistent_store::{commands::PersistentStoreState, PersistentStore};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::json;
use std::time::Duration;

const PAGE: &str = "00000000-0000-0000-0000-000000000001";
const KEY: &str = "synthetic-embedding-key";

fn cache() -> (tempfile::TempDir, NativeCache) {
    let directory = tempfile::tempdir().unwrap();
    let store = PersistentStore::open(directory.path()).unwrap();
    (directory, NativeCache::new(Arc::new(PersistentStoreState::with_test_store(store)), Arc::new(|| {})))
}

fn request(settings: Value, input: &str) -> Request {
    Request { operation: uuid::Uuid::new_v4().to_string(), settings, input: input.to_owned() }
}

async fn exchange(operation: &str, serve: bool, holding: Option<&Value>, answer: Option<String>, close: bool) -> Value {
    let part = answer.map(|text| serde_json::from_value(json!({ "id": holding.unwrap(), "index": 0, "last": true, "text": text })).unwrap());
    let holding = holding.map(|id| serde_json::from_value(id.clone()).unwrap());
    let end = close.then_some(HostEnd::Close);
    let reply = input_host::exchange(operations(), operation, PAGE, serve, holding, part, Some(10_000), end).await.unwrap();
    // The page receives this text. A `Value` cannot hold its isolated surrogates.
    serde_json::from_str(&serde_json::to_string(&reply).unwrap().replace(r"\ud800", r"\ufffd")).unwrap()
}

/// Runs a call while its page answers one local inference for each of `vectors`. Returns the texts the page was given.
async fn with_page(request: Request, cache: &NativeCache, vectors: &[&[&[f32]]]) -> (Value, Vec<Value>) {
    let operation = request.operation.clone();
    let page = async {
        let mut given = Vec::new();
        for rows in vectors {
            let offered = exchange(&operation, true, None, None, false).await;
            assert_eq!(offered["call"]["model"], "MiniLM", "{offered}");
            given.push(offered["call"]["texts"].clone());
            let bytes: Vec<u8> = rows.iter().flat_map(|row| row.iter()).flat_map(|value| value.to_le_bytes()).collect();
            let answer = json!({ "ok": true, "value": { "dimensions": rows[0].len(), "data": STANDARD.encode(bytes) } });
            exchange(&operation, false, Some(&offered["id"]), Some(answer.to_string()), false).await;
        }
        given
    };
    let (reply, given) = tokio::join!(run(request, cache.clone()), page);
    (serde_json::to_value(reply.unwrap()).unwrap(), given)
}

fn embeddings(rows: &Value) -> Answer {
    let data: Vec<_> = rows.as_array().unwrap().iter().map(|row| json!({ "embedding": row })).collect();
    respond("200 OK", &[("content-type", "application/json")], vec![json!({ "data": data }).to_string().into_bytes()], End::Finish)
}

fn custom(server: &Server) -> Value {
    json!({ "hypaModel": "custom", "supaMemoryKey": "synthetic-other-key",
        "hypaCustomSettings": { "url": format!(" {}/v1 ", server.origin), "model": "synthetic-model", "key": format!(" {KEY} ") } })
}

fn bodies(server: &Server) -> Vec<Value> {
    server.requests().iter().map(|request| serde_json::from_slice(&request.body).unwrap()).collect()
}

#[tokio::test]
async fn the_page_embeds_for_its_own_search_and_the_cache_keeps_the_documents() {
    let (_directory, cache) = cache();
    let settings = json!({ "hypaModel": "MiniLM" });
    let input = r#"{"documents":["near","far","between"],"query":"q"}"#;
    let (reply, given) = with_page(request(settings.clone(), input), &cache, &[&[&[1.0, 0.0], &[0.0, 1.0], &[0.5, 0.5]], &[&[1.0, 0.25]]]).await;
    assert_eq!(given, [json!(["near", "far", "between"]), json!(["q"])]);
    assert_eq!(reply, json!({ "scored": [["near", 1], ["between", 0.625], ["far", 0.25]] }));

    let (reply, given) = with_page(request(settings.clone(), r#"{"documents":["far","near"],"query":"other"}"#), &cache, &[&[&[0.0, 1.0]]]).await;
    assert_eq!(given, [json!(["other"])], "cached documents are not embedded again");
    assert_eq!(reply, json!({ "scored": [["far", 1], ["near", 0]] }));

    // An index takes its texts before anything searches it.
    let (reply, given) = with_page(request(settings.clone(), r#"{"documents":["near","added"]}"#), &cache, &[&[&[0.5, 0.0]]]).await;
    assert_eq!((reply, given), (json!("prepared"), vec![json!(["added"])]));
    let (reply, given) = with_page(request(settings.clone(), r#"{"documents":["near","added"],"query":"q"}"#), &cache, &[&[&[1.0, 0.0]]]).await;
    assert_eq!((reply, given), (json!({ "scored": [["near", 1], ["added", 0.5]] }), vec![json!(["q"])]));

    // Only a server limits the text of one request.
    let long = ["a".repeat(60_000), "b".repeat(60_000)];
    let (reply, given) = with_page(request(settings, &json!({ "documents": long }).to_string()), &cache, &[&[&[1.0, 0.0], &[0.0, 1.0]]]).await;
    assert_eq!((reply, given), (json!("prepared"), vec![json!(long)]));
}

#[tokio::test]
async fn an_isolated_surrogate_comes_back_as_it_was_sent() {
    let (_directory, cache) = cache();
    let request = request(json!({ "hypaModel": "MiniLM" }), r#"{"documents":["a\ud800b"],"query":"q"}"#);
    let operation = request.operation.clone();
    let page = async {
        for text in ["a\u{fffd}b", "q"] {
            let offered = exchange(&operation, true, None, None, false).await;
            assert_eq!(offered["call"]["texts"], json!([text]));
            let answer = json!({ "ok": true, "value": { "dimensions": 1, "data": STANDARD.encode(1.0_f32.to_le_bytes()) } });
            exchange(&operation, false, Some(&offered["id"]), Some(answer.to_string()), false).await;
        }
    };
    let (reply, ()) = tokio::join!(run(request, cache), page);
    let Reply::Scored(rows) = reply.unwrap() else { panic!("expected a ranking") };
    assert_eq!(rows.get(), r#"[["a\ud800b",1]]"#);
}

#[tokio::test]
async fn a_remote_search_sends_the_given_settings_and_ranks_the_answer() {
    let (_directory, cache) = cache();
    let server = serve(|_, _| vec![embeddings(&json!([[0.1, 0], [0.3, 0]])), embeddings(&json!([[0.7, 0]]))]).await;
    let reply = run(request(custom(&server), r#"{"documents":["a","b"],"query":"q"}"#), cache).await.unwrap();
    assert_eq!(serde_json::to_value(reply).unwrap(), json!({ "scored": [["b", 0.3 * 0.7], ["a", 0.1 * 0.7]] }));
    assert_eq!(bodies(&server), [json!({ "input": ["a", "b"], "model": "synthetic-model" }), json!({ "input": "q", "model": "synthetic-model" })]);
    for sent in server.requests() {
        assert_eq!(sent.path, "/v1/embeddings");
        assert_eq!(sent.header("authorization"), Some(format!("Bearer {KEY}").as_str()));
    }
}

#[tokio::test]
async fn a_failure_names_its_cause_without_the_key() {
    let (_directory, cache) = cache();
    let refusal = || respond("401 Unauthorized", &[("content-type", "application/json")],
        vec![json!({ "error": format!("{KEY} is refused") }).to_string().into_bytes()], End::Finish);
    let server = serve(|_, _| vec![refusal(), refusal(), refusal()]).await;
    for input in [r#"{"documents":["a"],"query":"q"}"#, r#"{"documents":["a"]}"#, r#"{"texts":["a"],"purpose":"document"}"#] {
        let reply = run(request(custom(&server), input), cache.clone()).await.unwrap();
        let Reply::Failed { message, thrown_text: true } = reply else { panic!("{input}: {reply:?}") };
        assert_eq!(message, r#"{"error":"[redacted] is refused"}"#);
    }
    for (settings, expected) in [
        (json!({ "hypaModel": "custom", "hypaCustomSettings": { "url": " " } }), "Custom model requires a Custom Server URL"),
        (json!({ "hypaModel": "voyageContext4" }), "A Voyage API Key is required."),
        (json!({ "hypaModel": "synthetic-unknown" }), "Unsupported embedding model."),
    ] {
        let reply = run(request(settings, r#"{"documents":[],"query":"q"}"#), cache.clone()).await.unwrap();
        assert_eq!(serde_json::to_value(reply).unwrap(), json!({ "failed": { "message": expected, "thrownText": false } }));
    }
    assert_eq!(server.requests().len(), 3);
}

#[tokio::test]
async fn vectors_alone_are_requested_in_batches_and_leave_the_cache_empty() {
    let (_directory, cache) = cache();
    let rows = |from: usize, to: usize| Value::Array((from..to).map(|row| json!([row, 0.1])).collect());
    let server = serve(|_, _| vec![embeddings(&rows(0, 50)), embeddings(&rows(50, 60)), embeddings(&json!([[7]])), embeddings(&rows(0, 1)), embeddings(&rows(0, 1)),
        embeddings(&rows(0, 1)), embeddings(&rows(1, 2))]).await;
    let texts: Vec<_> = (0..60).map(|row| format!("text {row}")).collect();
    let input = json!({ "texts": texts, "purpose": "document" }).to_string();
    let reply = run(request(custom(&server), &input), cache.clone()).await.unwrap();
    assert_eq!(serde_json::to_value(reply).unwrap()["vectors"], serde_json::to_value((0..60).map(|row| [f64::from(row), 0.1]).collect::<Vec<_>>()).unwrap());
    let reply = run(request(custom(&server), r#"{"texts":"one","purpose":"query"}"#), cache.clone()).await.unwrap();
    assert_eq!(serde_json::to_value(reply).unwrap(), json!({ "vectors": [[7.0]] }));
    run(request(custom(&server), r#"{"documents":["text 0"],"query":"q"}"#), cache.clone()).await.unwrap();
    // Together they pass what one request may hold.
    let long = ["a".repeat(60_000), "b".repeat(60_000)];
    run(request(custom(&server), &json!({ "texts": long, "purpose": "document" }).to_string()), cache).await.unwrap();
    let inputs: Vec<_> = bodies(&server).into_iter().map(|body| body["input"].clone()).collect();
    assert_eq!(inputs, [json!(texts[..50]), json!(texts[50..]), json!("one"), json!(["text 0"]), json!("q"), json!(long[..1]), json!(long[1..])]);
}

#[tokio::test]
async fn closing_the_call_ends_a_running_search() {
    let (_directory, cache) = cache();
    let server = serve(|_, _| vec![Answer::HoldHeaders]).await;
    let request = request(custom(&server), r#"{"documents":["a"],"query":"q"}"#);
    let operation = request.operation.clone();
    let close = async {
        server.seen().await;
        assert_eq!(exchange(&operation, false, None, None, true).await["state"], "closed");
    };
    let (reply, ()) = tokio::time::timeout(Duration::from_secs(30), async { tokio::join!(run(request, cache), close) })
        .await.expect("the search went on after its call was closed");
    assert!(matches!(reply.unwrap(), Reply::Cancelled));
    server.client_closed().await;
}
