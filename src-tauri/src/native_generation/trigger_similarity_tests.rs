//! Start trigger similarity searches through the reserved route: the TypeScript oracle replayed through the page's MiniLM
//! calls, a remote model over loopback, the refusals before reservation, and what a user Stop and a hard stop do to a
//! search that waits for the page.
use super::*;
use crate::native_generation::host_port::HostExchange;
use crate::persistent_store::device_store::hypa::HypaEmbeddingWrite;
use base64::{engine::general_purpose::STANDARD, Engine};
use sha2::{Digest, Sha256};

// The capture the page sends with an ordinary send, which offers its MiniLM.
fn mini_lm_host() -> Value {
    json!({"timeZone":{"transitions":[[0,0]],"end":8_640_000_000_000_000_i64},"regexExcluded":false,"localMiniLM":true})
}

// The Ollama fixture with `root` merged into its settings, `character` replacing the character's fields it names, and
// `scriptstate` as the conversation's variables.
fn search_harness(origin: &str, root: Value, character: Value, scriptstate: Value) -> Harness {
    let fixture = fixture();
    let mut database = fixture["root"].clone();
    database["ollamaURL"] = json!(origin);
    for (key, value) in root.as_object().unwrap() { database[key] = value.clone(); }
    let mut conversation = fixture["conversation"].clone();
    conversation["message"] = fixture["messages"].clone();
    conversation["scriptstate"] = scriptstate;
    let mut record = fixture["character"].clone();
    for (key, value) in character.as_object().unwrap() { record[key] = value.clone(); }
    record["chats"] = json!([conversation]);
    setup_database(database, fixture["preset"].clone(), record)
}

fn search_trigger(value: &str) -> Value {
    json!({"lowLevelAccess":true,"triggerscript":[{"comment":"","type":"start","conditions":[],"effect":[{"type":"v2CheckSimilarity",
        "source":"q","sourceType":"value","value":value,"valueType":"value","outputVar":"sim","indent":0}]}]})
}

fn rows(value: &Value) -> Vec<Vec<f32>> {
    value.as_array().unwrap().iter().map(|row| row.as_array().unwrap().iter().map(|value| value.as_f64().unwrap() as f32).collect()).collect()
}

// The page's reply to one MiniLM call: the vectors as little-endian Float32 rows.
fn answer(rows: &[Vec<f32>]) -> Value {
    let bytes = rows.iter().flatten().flat_map(|value| value.to_le_bytes()).collect::<Vec<_>>();
    json!({"ok":true,"value":{"dimensions":rows[0].len(),"data":STANDARD.encode(bytes)}})
}

// The device's embedding cache rows, in the shape the oracle records them.
fn cache_rows(harness: &Harness) -> Value {
    with_store(harness.state(), |store| {
        let device = store.device_store()?;
        let mut statement = device.connection().prepare("SELECT cache_key, producer, model, endpoint, preprocess_version, dimensions, \
            metadata, lower(hex(vector)) FROM hypa_embeddings WHERE tombstone=0 ORDER BY cache_key").unwrap();
        let rows = statement.query_map([], |row| Ok(json!({"key":row.get::<_, String>(0)?,"producer":row.get::<_, String>(1)?,
            "model":row.get::<_, String>(2)?,"endpoint":row.get::<_, Option<String>>(3)?,"preprocessVersion":row.get::<_, i64>(4)?,
            "dimensions":row.get::<_, i64>(5)?,"metadata":row.get::<_, Option<String>>(6)?,"bytes":row.get::<_, String>(7)?})))
            .unwrap().map(Result::unwrap).collect();
        Ok(Value::Array(rows))
    }).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_trigger_similarity_replays_the_typescript_oracle_through_the_page_minilm() {
    let source = include_bytes!("../../../tests/fixtures/rust-core/triggers/similarity.cases.json");
    let corpus: Value = serde_json::from_slice(source).unwrap();
    let expected: Value = serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/triggers/similarity.expected.json")).unwrap();
    assert_eq!(expected["fixtureSha256"], json!(hex::encode(Sha256::digest(source))));
    let (cases, recorded) = (corpus["cases"].as_array().unwrap(), expected["cases"].as_array().unwrap());
    assert_eq!(cases.len(), recorded.len());
    for (case, recorded) in cases.iter().zip(recorded) {
        let id = case["id"].as_str().unwrap();
        assert_eq!(recorded["id"], case["id"]);
        let result = &recorded["result"];
        let server = serve("200 OK", &reply(json!("Synthetic response.")), false).await;
        let harness = search_harness(&server.origin, json!({}), case["character"].clone(), corpus["base"]["chat"]["scriptstate"].clone());
        // The rows TS keyed before its run, under the keys it computed.
        let seeds = result["seeded"].as_array().unwrap().iter().map(|row| HypaEmbeddingWrite {
            cache_key: row["key"].as_str().unwrap().into(), producer: row["producer"].as_str().unwrap().into(),
            model: row["model"].as_str().unwrap().into(), endpoint: row["endpoint"].as_str().map(Into::into),
            preprocess_version: row["preprocessVersion"].as_i64().unwrap(), dimensions: row["dimensions"].as_i64().unwrap(),
            vector: hex::decode(row["bytes"].as_str().unwrap()).unwrap(), metadata: None,
        }).collect::<Vec<_>>();
        if !seeds.is_empty() {
            with_store_mut(harness.state(), |store| store.device_store_mut()?.write_hypa_embeddings(&seeds)).unwrap();
        }
        let reserved = bounded(harness.reservation_with_host(mini_lm_host())).await;
        let Reservation::Ticket { ticket, local_embedding: true, finish_local_embedding_on_stop: true, .. } = reserved
            else { panic!("{id}: a MiniLM search reserves the page's MiniLM: {reserved:?}") };
        let consumer = uuid::Uuid::new_v4().to_string();
        let exchange = |holding, answer, wait| commands::preparation_host_exchange(harness.handle(), ticket.clone(),
            consumer.clone(), true, holding, answer, wait);
        let execution = spawn_execute(&harness, &ticket);
        // Each call the page answers embeds the texts TS's `runEmbedding` call embedded, in the same order.
        let calls = result["calls"].as_array().unwrap();
        assert_eq!(calls.len(), case["embeddings"].as_array().unwrap().len(), "{id}");
        for (call, tape) in calls.iter().zip(case["embeddings"].as_array().unwrap()) {
            let offered = exchange(None, None, Some(25_000)).await.unwrap();
            let HostExchange::Call { id: call_id, .. } = offered else { panic!("{id}: expected a MiniLM call: {offered:?}") };
            assert_eq!(serde_json::to_value(&offered).unwrap()["call"],
                json!({"kind":"embed","model":"MiniLM","texts":call["texts"],"finishOnStop":true}), "{id}");
            let text = match tape["failure"].as_str() {
                Some(message) => json!({"ok":false,"message":message}),
                None => answer(&rows(&tape["vectors"])),
            };
            let part = serde_json::from_value(json!({"id":call_id,"index":0,"last":true,"text":text.to_string()})).unwrap();
            exchange(Some(call_id), Some(part), None).await.unwrap();
        }
        bounded(execution).await.unwrap().unwrap();
        let status = harness.settled(&ticket).await;
        match result.get("error") {
            None => {
                assert_eq!(status.phase, Phase::Completed, "{id}");
                assert_eq!(server.requests(), 1, "{id}");
            }
            Some(error) => {
                assert_eq!(status.phase, Phase::Failed, "{id}");
                let failure = status.failure.unwrap();
                assert_eq!((failure.category.as_str(), failure.sdk_message.as_deref()), ("memory", error["message"].as_str()), "{id}");
                assert_eq!(server.requests(), 0, "{id}");
            }
        }
        let scriptstate = result["scriptstate"].as_array().unwrap().iter()
            .map(|pair| (pair[0].as_str().unwrap().to_owned(), pair[1].clone())).collect::<serde_json::Map<_, _>>();
        assert_eq!(harness.conversation()["scriptstate"], Value::Object(scriptstate), "{id}");
        assert_eq!(cache_rows(&harness), result["durable"], "{id}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_trigger_similarity_embeds_with_a_remote_model_over_native_http() {
    let server = serve("200 OK", &reply(json!("Synthetic response.")), false).await;
    let embeddings = serve("200 OK", &json!({"data":[{"embedding":[0.5,0.25]}]}).to_string(), false).await;
    let root = json!({"hypaModel":"custom","hypaCustomSettings":{"url":embeddings.origin,"model":"synthetic-embedding","key":""}});
    let harness = search_harness(&server.origin, root, search_trigger("only"), json!({}));
    let reserved = bounded(harness.reservation()).await;
    let Reservation::Ticket { ticket, local_embedding: false, .. } = reserved
        else { panic!("a remote search reserves without the page's MiniLM: {reserved:?}") };
    harness.execute(&ticket).await;
    assert_eq!(harness.settled(&ticket).await.phase, Phase::Completed);
    // The documents, then the query, as `HypaProcesser.getEmbeds` posts them to `<url>/embeddings`.
    let bodies = embeddings.bodies().iter().map(|body| serde_json::from_slice::<Value>(body).unwrap()).collect::<Vec<_>>();
    assert_eq!(bodies, [json!({"input":["only"],"model":"synthetic-embedding"}), json!({"input":"q","model":"synthetic-embedding"})]);
    assert_eq!(harness.conversation()["scriptstate"], json!({"$sim":"only"}));
    let cached = cache_rows(&harness);
    let bytes = [0.5f32, 0.25].iter().flat_map(|value| value.to_le_bytes()).map(|byte| format!("{byte:02x}")).collect::<String>();
    assert_eq!(cached, json!([{"key":cached[0]["key"],"producer":"hypa-v1-text","model":"custom:synthetic-embedding",
        "endpoint":embeddings.origin,"preprocessVersion":cached[0]["preprocessVersion"],"dimensions":2,"metadata":null,"bytes":bytes}]));
    assert_eq!(server.requests(), 1);
}

// Only ordinary sends offer local inference. A search the trigger cannot reach refuses nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_trigger_similarity_refuses_a_model_the_route_does_not_run_before_reservation() {
    let server = serve("200 OK", &reply(json!("Never requested.")), false).await;
    let mut without_low_level = search_trigger("a§b");
    without_low_level["lowLevelAccess"] = json!(false);
    for (label, root, character, host, refused) in [
        ("unknown model", json!({"hypaModel":"nomicGPU2"}), search_trigger("a§b"), Some(mini_lm_host()), true),
        ("local model without a host", json!({"hypaModel":"nomic"}), search_trigger("a§b"), None, true),
        ("MiniLM without the page's MiniLM", json!({}), search_trigger("a§b"), None, true),
        ("no low-level access", json!({}), without_low_level, None, false),
        ("a remote model", json!({"hypaModel":"ada"}), search_trigger("a§b"), None, false),
    ] {
        let harness = search_harness(&server.origin, root, character, json!({}));
        let before = harness.conversation();
        let mut request = harness.reserve_request();
        if let Some(host) = host { request["host"] = host; }
        match bounded(harness.reserve_request_value(request)).await.unwrap() {
            Reservation::Unsupported { unsupported } => {
                assert!(refused && unsupported == "memory-local-embedding", "{label}: {unsupported}");
                assert!(harness.active().await.is_empty(), "{label}");
                assert_eq!(harness.conversation(), before, "{label}");
            }
            Reservation::Ticket { local_embedding, .. } => assert!(!refused && !local_embedding, "{label}"),
        }
    }
    assert_eq!(server.requests(), 0);
}

// TS's `HypaProcesser` has no abort signal, so a user Stop lets the search and the trigger finish and keeps what they
// stored; a hard stop releases the page's call and stores nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_trigger_similarity_finishes_after_a_user_stop_and_ends_at_a_hard_stop() {
    for hard in [false, true] {
        let server = serve("200 OK", &reply(json!("Never requested.")), false).await;
        let harness = search_harness(&server.origin, json!({}), search_trigger("only"), json!({"$keep":"1"}));
        let reserved = bounded(harness.reservation_with_host(mini_lm_host())).await;
        let Reservation::Ticket { ticket, local_embedding: true, finish_local_embedding_on_stop: true, .. } = reserved
            else { panic!("a MiniLM search reserves the page's MiniLM: {reserved:?}") };
        let consumer = uuid::Uuid::new_v4().to_string();
        let exchange = |holding, answer, wait| commands::preparation_host_exchange(harness.handle(), ticket.clone(),
            consumer.clone(), true, holding, answer, wait);
        let execution = spawn_execute(&harness, &ticket);
        let offered = exchange(None, None, Some(25_000)).await.unwrap();
        let HostExchange::Call { id, .. } = offered else { panic!("expected the documents call: {offered:?}") };
        if hard {
            abandon(execution).await;
            assert!(match exchange(Some(id), None, Some(25_000)).await.unwrap() {
                HostExchange::Cancelled { id: cancelled } => cancelled == id,
                HostExchange::Closed => true,
                _ => false,
            }, "the held call is released");
            let status = harness.settled(&ticket).await;
            assert_eq!((status.phase, status.cancel_decision, status.dispatch), (Phase::Cancelled, Some(CancelReason::Lifecycle), RouteDispatch::None));
            assert_eq!(harness.conversation()["scriptstate"], json!({"$keep":"1"}));
        } else {
            let stopped = commands::cancel(harness.handle(), ticket.clone(), CancelReason::User).await.unwrap();
            assert_eq!((stopped.phase, stopped.cancel_decision), (Phase::Running, Some(CancelReason::User)));
            assert!(matches!(exchange(Some(id), None, None).await.unwrap(), HostExchange::Idle), "the held search stays active after Stop");
            let part = serde_json::from_value(json!({"id":id,"index":0,"last":true,"text":answer(&[vec![1.0]]).to_string()})).unwrap();
            exchange(Some(id), Some(part), None).await.unwrap();
            let offered = exchange(None, None, Some(25_000)).await.unwrap();
            let HostExchange::Call { id, .. } = offered else { panic!("expected the query call: {offered:?}") };
            let part = serde_json::from_value(json!({"id":id,"index":0,"last":true,"text":answer(&[vec![1.0]]).to_string()})).unwrap();
            exchange(Some(id), Some(part), None).await.unwrap();
            bounded(execution).await.unwrap().unwrap();
            let status = harness.settled(&ticket).await;
            assert_eq!((status.phase, status.dispatch), (Phase::Cancelled, RouteDispatch::None));
            assert_eq!(harness.conversation()["scriptstate"], json!({"$keep":"1","$sim":"only"}));
        }
        assert_eq!(server.requests(), 0);
    }
}

// HypaV3 with a local similarity share reserves a page that stops its embedding calls on Stop. A Stop pressed while the
// page embeds the trigger's documents still lets the search and the trigger finish and keeps their writes, as TS's
// HypaProcesser has no abort signal; HypaV3 then stops the send before any of its own calls.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_trigger_similarity_finishes_after_a_stop_that_stops_hypa_v3_embeddings() {
    let corpus: Value = serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/memory/send.cases.json")).unwrap();
    let entry = corpus["cases"].as_array().unwrap().iter().find(|case| case["id"] == "hypav3-remote-similarity-picks-middle").unwrap();
    let base = &corpus["base"];
    let server = serve("200 OK", &reply(json!("Never requested.")), false).await;
    let mut root = base["root"].clone();
    for (key, value) in entry["root"].as_object().unwrap() { root[key] = value.clone(); }
    root.as_object_mut().unwrap().remove("hypaCustomSettings");
    root["hypaModel"] = json!("nomicGPU");
    root["ollamaURL"] = json!(server.origin);
    let mut conversation = base["conversation"].clone();
    for (key, value) in entry["conversation"].as_object().unwrap() { conversation[key] = value.clone(); }
    conversation["message"] = base["messages"].clone();
    conversation["id"] = json!("conversation");
    let mut character = base["character"].clone();
    for (key, value) in search_trigger("only").as_object().unwrap() { character[key] = value.clone(); }
    character["chats"] = json!([conversation]);
    let harness = setup_database(root, base["preset"].clone(), character);
    let before = harness.conversation();
    let reserved = bounded(harness.reservation_with_host(mini_lm_host())).await;
    let Reservation::Ticket { ticket, local_embedding: true, finish_local_embedding_on_stop: false, .. } = reserved
        else { panic!("HypaV3 reserves the local embedding host that stops on Stop: {reserved:?}") };
    let consumer = uuid::Uuid::new_v4().to_string();
    let exchange = |holding, answer, wait| commands::preparation_host_exchange(harness.handle(), ticket.clone(),
        consumer.clone(), true, holding, answer, wait);
    let execution = spawn_execute(&harness, &ticket);
    let offered = exchange(None, None, Some(25_000)).await.unwrap();
    let HostExchange::Call { id, .. } = offered else { panic!("expected the trigger's documents call: {offered:?}") };
    let stopped = commands::cancel(harness.handle(), ticket.clone(), CancelReason::User).await.unwrap();
    assert_eq!((stopped.phase, stopped.cancel_decision), (Phase::Running, Some(CancelReason::User)));
    assert!(matches!(exchange(Some(id), None, None).await.unwrap(), HostExchange::Idle), "the held search stays active after Stop");
    // The page finishes a call after Stop only when native marks it.
    let marked = |texts: Value| json!({"kind":"embed","model":"nomicGPU","texts":texts,"finishOnStop":true});
    assert_eq!(serde_json::to_value(&offered).unwrap()["call"], marked(json!(["only"])), "trigger embedding model and documents");
    let part = serde_json::from_value(json!({"id":id,"index":0,"last":true,"text":answer(&[vec![1.0]]).to_string()})).unwrap();
    exchange(Some(id), Some(part), None).await.unwrap();
    let offered = exchange(None, None, Some(25_000)).await.unwrap();
    let HostExchange::Call { id, .. } = offered else { panic!("expected the trigger's query call: {offered:?}") };
    assert_eq!(serde_json::to_value(&offered).unwrap()["call"], marked(json!(["q"])));
    let part = serde_json::from_value(json!({"id":id,"index":0,"last":true,"text":answer(&[vec![1.0]]).to_string()})).unwrap();
    exchange(Some(id), Some(part), None).await.unwrap();
    // HypaV3 meets the Stop before it asks the page for anything, so the run ends with no further call.
    bounded(execution).await.unwrap().unwrap();
    let status = harness.settled(&ticket).await;
    assert_eq!((status.phase, status.dispatch, status.failure.is_none()), (Phase::Cancelled, RouteDispatch::None, true));
    let left = exchange(None, None, None).await.unwrap();
    assert!(!matches!(left, HostExchange::Call { .. }), "no HypaV3 call reaches the page: {left:?}");
    let mut expected = before;
    expected["scriptstate"]["$sim"] = json!("only");
    let cached = cache_rows(&harness);
    assert_eq!(cached[0]["model"], "nomicGPU");
    assert_eq!(cached[0]["key"], hex::encode(Sha256::digest(b"hypa-v1-text\0only\0nomicGPU\0\x001\0")));
    assert_eq!(harness.conversation(), expected);
    assert_eq!(server.requests(), 0);
}
