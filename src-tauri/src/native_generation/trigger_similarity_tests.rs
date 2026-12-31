//! Prompt and trigger similarity searches through the reserved route: the TypeScript oracle replayed through the page's MiniLM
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
pub(super) fn answer(rows: &[Vec<f32>]) -> Value {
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
async fn editoutput_dynamic_assets_resolve_plugin_aliases_and_honor_stop() {
    for stop in [false, true] {
        let server = serve("200 OK", &reply(json!(" sky")), false).await;
        let mut messages = fixture()["messages"].clone();
        if !stop {
            messages.as_array_mut().unwrap().push(json!({"role":"char","data":"Night","chatId":"continue-base","saying":"character","time":100}));
        }
        let list = |name: &str, path: &str| {
            let mut entries = vec![json!([name,path,"png"])];
            if !stop {
                // Long lists are pinned. Unnamed entries must not affect the search or its order.
                entries.extend((0..512).map(|i| json!(["",format!("assets/{name}-unnamed-{i}.png"),"png"])));
            }
            entries
        };
        let harness = setup_character(&server.origin, json!({"dynamicAssets":true,"enabledModules":["selected"],"modules":[
            {"id":"unused","assets":[["Hidden","assets/hidden.png","png"]]},
            {"id":"selected","assets":list("Stars","assets/stars.png")}
        ]}), Some(messages), json!({"additionalAssets":list("Sun","assets/sun.png"),
            "customscript":[{"type":"editinput","in":"absent","out":"unused"}]}));
        let before = harness.messages();
        let mut request = harness.reserve_request();
        if !stop { request["intent"] = json!({"kind":"continue"}); }
        request["host"] = mini_lm_host();
        request["host"]["regexExcluded"] = json!(true);
        request["host"]["plugins"] = json!({"settled":true,"editProcess":0,"editOutput":1,
            "replacerBeforeRequest":0,"replacerAfterRequest":0,"chatOutput":0,"bodyIntercepters":0});
        let reserved = bounded(harness.reserve_request_value(request)).await.unwrap();
        let Reservation::Ticket { ticket, local_embedding: true, .. } = reserved
            else { panic!("dynamic assets did not reserve MiniLM: {reserved:?}") };
        let consumer = uuid::Uuid::new_v4().to_string();
        let plugin = |holding, part, wait| commands::host_exchange(harness.handle(), ticket.clone(), consumer.clone(), true, holding, part, wait);
        let embed = |holding, part, wait| commands::preparation_host_exchange(harness.handle(), ticket.clone(), consumer.clone(), true, holding, part, wait);
        let part = |id, value: Value| serde_json::from_value(json!({"id":id,"index":0,"last":true,"text":value.to_string()})).unwrap();
        let execution = spawn_execute(&harness, &ticket);
        // Continue calls the plugin first on the suffix and then on the original text plus that suffix.
        for (pass, text) in ["sky", "Night sky"].into_iter().enumerate() {
            let call = plugin(None, None, Some(25_000)).await.unwrap();
            let HostExchange::Call { id, .. } = call else { panic!("editoutput pass {pass}: {call:?}") };
            assert_eq!(serde_json::to_value(&call).unwrap()["call"], json!({"kind":"script","mode":"editoutput","text":text}));
            let tags = if pass == 0 { "{{img::night\nsky}} {{image::day}}" } else {
                concat!("{{img::night\nsky}} {{img::night\nsky}} {{bg::night\nsky}} {{image::day}} {{img::Sun}} ",
                    "{{emotion::joy}} {{source::moon}} {{other::abc}} {{img::}}private{{img::nested}}")
            };
            plugin(Some(id), Some(part(id, json!({"ok":true,"value":format!("{text} {tags}")}))), None).await.unwrap();
            if pass == 1 { break; }
            let docs = embed(None, None, Some(25_000)).await.unwrap();
            let HostExchange::Call { id, .. } = docs else { panic!("asset names: {docs:?}") };
            assert_eq!(serde_json::to_value(&docs).unwrap()["call"],
                json!({"kind":"embed","model":"MiniLM","texts":["Sun","Stars"],"finishOnStop":true}));
            if stop {
                commands::cancel(harness.handle(), ticket.clone(), CancelReason::User).await.unwrap();
                let released = embed(Some(id), None, Some(25_000)).await.unwrap();
                assert!(matches!(released, HostExchange::Cancelled { .. } | HostExchange::Closed), "{released:?}");
                break;
            }
            embed(Some(id), Some(part(id, answer(&[vec![1.0, 0.0], vec![0.0, 1.0]]))), None).await.unwrap();
            for (alias, vector) in [("night\nsky", vec![0.0, 1.0]), ("day", vec![1.0, 0.0])] {
                let query = embed(None, None, Some(25_000)).await.unwrap();
                let HostExchange::Call { id, .. } = query else { panic!("unknown name {alias}: {query:?}") };
                assert_eq!(serde_json::to_value(&query).unwrap()["call"],
                    json!({"kind":"embed","model":"MiniLM","texts":[alias],"finishOnStop":true}));
                embed(Some(id), Some(part(id, answer(&[vector]))), None).await.unwrap();
            }
        }
        let next = embed(None, None, Some(25_000)).await.unwrap();
        assert!(matches!(next, HostExchange::Closed), "unexpected additional embedding: {next:?}");
        bounded(execution).await.unwrap().unwrap();
        let status = harness.settled(&ticket).await;
        assert_eq!(server.requests(), 1);
        if stop {
            assert_eq!((status.phase, status.cancel_decision, harness.messages()), (Phase::Cancelled, Some(CancelReason::User), before));
        } else {
            assert_eq!(status.phase, Phase::Completed, "{:?}", status.failure);
            let rows = harness.messages();
            assert_eq!(rows.len(), before.len());
            assert_eq!(rows.last().unwrap()["data"],
                concat!("Night sky {{img::Stars}} {{img::Stars}} {{bg::Stars}} {{image::Sun}} {{img::Sun}} ",
                    "{{emotion::joy}} {{source::moon}} {{other::abc}} {{img::}}private{{img::nested}}"));
            assert_eq!(cache_rows(&harness).as_array().unwrap().len(), 2);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lua_similarity_replays_minilm_through_the_send_owner() {
    let source = include_bytes!("../../../tests/fixtures/rust-core/lua/interactions.cases.json");
    let corpus: Value = serde_json::from_slice(source).unwrap();
    let expected: Value = serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/lua/interactions.expected.json")).unwrap();
    assert_eq!(expected["fixtureSha256"], json!(hex::encode(Sha256::digest(source))));
    let case = corpus["cases"].as_array().unwrap().iter().find(|row| row["id"] == "similarity").unwrap();
    let result = &expected["cases"].as_array().unwrap().iter().find(|row| row["id"] == case["id"]).unwrap()["result"];
    // Replay the recorded call, including a Stop with a search in flight, then use the same script during output.
    for (entry, stop) in [("onStart", false), ("onStart", true), ("onOutput", false)] {
        let code = case["code"].as_str().unwrap().replace("onStart", entry);
        let mut character = start_trigger(json!([{"type":"triggerlua","code":code}]));
        character["lowLevelAccess"] = case["lowLevelAccess"].clone();
        let server = serve("200 OK", &reply(json!("Synthetic response.")), false).await;
        let harness = search_harness(&server.origin, json!({}), character, json!({}));
        let reserved = bounded(harness.reservation_with_host(mini_lm_host())).await;
        let Reservation::Ticket { ticket, local_embedding: true, finish_local_embedding_on_stop: true, .. } = reserved
            else { panic!("Lua search did not reserve MiniLM: {reserved:?}"); };
        let consumer = uuid::Uuid::new_v4().to_string();
        let exchange = |holding, answer, wait| commands::preparation_host_exchange(harness.handle(), ticket.clone(),
            consumer.clone(), true, holding, answer, wait);
        let execution = spawn_execute(&harness, &ticket);
        let calls = result["hosts"].as_array().unwrap();
        let embeddings = case["embeddings"].as_array().unwrap();
        assert_eq!((calls.len(), embeddings.len()), (2, 2));
        for (index, (call, vectors)) in calls.iter().zip(embeddings).enumerate() {
            let offered = exchange(None, None, Some(25_000)).await.unwrap();
            let HostExchange::Call { id, .. } = offered else { panic!("expected a Lua MiniLM call: {offered:?}"); };
            assert_eq!(serde_json::to_value(&offered).unwrap()["call"],
                json!({"kind":call[0],"model":"MiniLM","texts":call[1],"finishOnStop":true}));
            if stop && index == 0 {
                let status = commands::cancel(harness.handle(), ticket.clone(), CancelReason::User).await.unwrap();
                assert_eq!(status.cancel_decision, Some(CancelReason::User));
            }
            let part = serde_json::from_value(json!({"id":id,"index":0,"last":true,"text":answer(&rows(vectors)).to_string()})).unwrap();
            exchange(Some(id), Some(part), None).await.unwrap();
        }
        bounded(execution).await.unwrap().unwrap();
        assert_eq!(harness.settled(&ticket).await.phase, if stop { Phase::Cancelled } else { Phase::Completed }, "{entry}");
        assert_eq!(server.requests(), usize::from(!stop));
        assert_eq!(harness.conversation()["scriptstate"]["$result"], result["result"]);
        assert_eq!(cache_rows(&harness).as_array().unwrap().len(), embeddings[0].as_array().unwrap().len());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lua_similarity_page_loss_stops_catch_before_write_or_primary() {
    let server = serve("200 OK", &reply(json!("Synthetic response.")), false).await;
    let mut character = start_trigger(json!([{"type":"triggerlua","code":r#"
        onStart = async(function(id)
            local message = similarity(id, 'q', {'only'}):catch(function(e) return e.message end):await()
            setChatVar(id, 'caught', message)
        end)
    "#}]));
    character["lowLevelAccess"] = json!(true);
    let harness = search_harness(&server.origin, json!({}), character, json!({"$keep":"1"}));
    let reserved = bounded(harness.reservation_with_host(mini_lm_host())).await;
    let Reservation::Ticket { ticket, local_embedding: true, .. } = reserved
        else { panic!("Lua search did not reserve MiniLM: {reserved:?}"); };
    let consumer = uuid::Uuid::new_v4().to_string();
    let exchange = |holding| commands::preparation_host_exchange(harness.handle(), ticket.clone(),
        consumer.clone(), true, holding, None, Some(25_000));
    let execution = spawn_execute(&harness, &ticket);
    let offered = bounded(exchange(None)).await.unwrap();
    let HostExchange::Call { id, .. } = offered else { panic!("expected a Lua MiniLM call: {offered:?}"); };
    harness.state().reset_renderer_session().unwrap();
    assert!(match bounded(exchange(Some(id))).await.unwrap() {
        HostExchange::Cancelled { id: cancelled } => cancelled == id,
        HostExchange::Closed => true,
        _ => false,
    }, "the held MiniLM call is released");
    bounded(execution).await.unwrap().unwrap();
    let status = harness.settled(&ticket).await;
    assert_eq!((harness.conversation()["scriptstate"].clone(), server.requests()), (json!({"$keep":"1"}), 0),
        "renderer loss must suppress the Lua catch write and primary request");
    assert_eq!((status.phase, status.cancel_decision, status.dispatch), (Phase::Cancelled, Some(CancelReason::Authority), RouteDispatch::None));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_trigger_search_past_a_request_limit_names_it_and_keeps_the_earlier_changes() {
    let server = serve("200 OK", &reply(json!("Unused.")), false).await;
    let mut character = search_trigger("a\u{a7}b");
    character["triggerscript"][0]["effect"].as_array_mut().unwrap().insert(0,
        json!({"type":"v2SetVar","var":"before","value":"yes","valueType":"value","operator":"=","indent":0}));
    let address = format!("{}/{}", server.origin, "a".repeat(owner::OwnerLimits::production().transport.max_url_bytes));
    let root = json!({"hypaModel":"custom","hypaCustomSettings":{"url":address,"model":"synthetic-embedding","key":""}});
    let harness = search_harness(&server.origin, root, character, json!({}));
    let ticket = bounded(harness.reserve()).await;
    bounded(harness.execute(&ticket)).await;
    let status = harness.settled(&ticket).await;
    let failure = status.failure.unwrap();
    assert_eq!((status.phase, failure.category.as_str(), failure.sdk_message.as_deref(), server.requests()),
        (Phase::Failed, "memory", Some("native-http-url-bytes"), 0));
    assert_eq!(harness.conversation()["scriptstate"]["$before"], "yes");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lua_similarity_exposes_a_missing_server_as_an_error() {
    let server = serve("200 OK", &reply(json!("Synthetic response.")), false).await;
    let mut character = start_trigger(json!([{"type":"triggerlua","code":r#"
        onStart = async(function(id)
            local message = similarity(id, 'q', {'only'}):catch(function(e) return e.message end):await()
            setChatVar(id, 'error', message)
        end)
    "#}]));
    character["lowLevelAccess"] = json!(true);
    let harness = search_harness(&server.origin, json!({"hypaModel":"custom","hypaCustomSettings":{"url":""}}), character, json!({}));
    let ticket = bounded(harness.reserve()).await;
    bounded(harness.execute(&ticket)).await;
    assert_eq!(harness.settled(&ticket).await.phase, Phase::Completed);
    assert_eq!(harness.conversation()["scriptstate"]["$error"], "Custom model requires a Custom Server URL");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lua_similarity_uses_remote_http_without_a_page() {
    let server = serve("200 OK", &reply(json!("Synthetic response.")), false).await;
    let embeddings = serve("200 OK", &json!({"data":[{"embedding":[0.5,0.25]}]}).to_string(), false).await;
    let root = json!({"hypaModel":"custom","hypaCustomSettings":{"url":embeddings.origin,"model":"synthetic-embedding","key":""}});
    let mut character = start_trigger(json!([{"type":"triggerlua","code":
        "onOutput = async(function(id) local ranked = similarity(id, 'q', {'only'}):await() setChatVar(id, 'sim', ranked[1]) end)"}]));
    character["lowLevelAccess"] = json!(true);
    let harness = search_harness(&server.origin, root, character, json!({}));
    let reserved = bounded(harness.reservation()).await;
    let Reservation::Ticket { ticket, local_embedding: false, .. } = reserved
        else { panic!("a remote Lua search needs no page: {reserved:?}"); };
    bounded(harness.execute(&ticket)).await;
    assert_eq!(harness.settled(&ticket).await.phase, Phase::Completed);
    let bodies = embeddings.bodies().iter().map(|body| serde_json::from_slice::<Value>(body).unwrap()).collect::<Vec<_>>();
    assert_eq!(bodies, [json!({"input":["only"],"model":"synthetic-embedding"}), json!({"input":"q","model":"synthetic-embedding"})]);
    assert_eq!(harness.conversation()["scriptstate"]["$sim"], "only");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lua_similarity_awaits_second_remote_search_while_first_is_pending() {
    let server = serve("200 OK", &reply(json!("Synthetic response.")), true).await;
    let embeddings = serve("200 OK", &json!({"data":[{"embedding":[0.5,0.25]}]}).to_string(), true).await;
    let root = json!({"hypaModel":"custom","hypaCustomSettings":{"url":embeddings.origin,"model":"synthetic-embedding","key":""}});
    let character = llm_trigger(json!([{"type":"triggerlua","code":r#"
        onStart = async(function(id)
            local pending = similarity(id, 'first query', {'held'})
            local ranked = similarity(id, 'second query', {'awaited'}):await()
            setChatVar(id, 'sim', ranked[1])
        end)
    "#}]));
    let harness = search_harness(&server.origin, root, character, json!({}));
    let ticket = bounded(harness.reserve()).await;
    let execution = spawn_execute(&harness, &ticket);
    // Both document requests must arrive before either gets a reply. TCP arrival order can differ from Lua call order.
    embeddings.requested(2).await;
    let inputs = || embeddings.bodies().iter()
        .map(|body| serde_json::from_slice::<Value>(body).unwrap()["input"].clone()).collect::<Vec<_>>();
    let documents = inputs();
    assert_eq!(documents.len(), 2);
    assert_eq!(embeddings.dropped(), 0);
    let held = documents.iter().position(|input| *input == json!(["held"])).unwrap();
    assert_eq!(documents[1 - held], json!(["awaited"]));
    embeddings.release_except(held);
    // The unawaited search must close with the handler, even while the primary request is still pending.
    server.requested(1).await;
    embeddings.closed_by_client(1).await;
    assert_eq!(&inputs()[2..], &[json!("second query")]);
    server.release();
    bounded(execution).await.unwrap().unwrap();
    assert_eq!(harness.settled(&ticket).await.phase, Phase::Completed);
    assert_eq!(harness.conversation()["scriptstate"]["$sim"], "awaited");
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

/// An output trigger searches with the page's MiniLM or a remote model once the reply is stored.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn output_trigger_similarity_searches_after_the_reply_is_stored() {
    for (remote, unknown) in [(false, false), (true, false), (true, true)] {
        let server = serve("200 OK", &reply(json!("Synthetic response.")), false).await;
        let embeddings = serve("200 OK", &json!({"data":[{"embedding":[0.5,0.25]}]}).to_string(), false).await;
        let root = if unknown { json!({"hypaModel":"nomicGPU2"}) } else if remote {
            json!({"hypaModel":"custom","hypaCustomSettings":{"url":embeddings.origin,"model":"synthetic-embedding","key":""}})
        } else { json!({}) };
        let mut character = search_trigger("only");
        character["triggerscript"][0]["type"] = json!("output");
        let harness = search_harness(&server.origin, root, character, json!({}));
        let reserved = if remote { bounded(harness.reservation()).await } else { bounded(harness.reservation_with_host(mini_lm_host())).await };
        let Reservation::Ticket { ticket, local_embedding, .. } = reserved else { panic!("an output search reserves: {reserved:?}") };
        assert_eq!(local_embedding, !remote);
        let execution = spawn_execute(&harness, &ticket);
        if !remote {
            let consumer = uuid::Uuid::new_v4().to_string();
            let exchange = |holding, answer, wait| commands::preparation_host_exchange(harness.handle(), ticket.clone(),
                consumer.clone(), true, holding, answer, wait);
            for text in ["only", "q"] {
                let offered = exchange(None, None, Some(25_000)).await.unwrap();
                let HostExchange::Call { id, .. } = offered else { panic!("expected the embedding of {text}: {offered:?}") };
                assert_eq!(serde_json::to_value(&offered).unwrap()["call"]["texts"], json!([text]));
                assert_eq!(harness.messages().last().unwrap()["data"], "Synthetic response.");
                let part = serde_json::from_value(json!({"id":id,"index":0,"last":true,"text":answer(&[vec![0.5, 0.25]]).to_string()})).unwrap();
                exchange(Some(id), Some(part), None).await.unwrap();
            }
        }
        bounded(execution).await.unwrap().unwrap();
        let status = harness.settled(&ticket).await;
        if unknown {
            let failure = status.failure.unwrap();
            assert_eq!((status.phase, failure.category.as_str(), failure.sdk_message.as_deref()),
                (Phase::Failed, "sdk", Some("Unsupported embedding model.")));
            assert_eq!(harness.messages().last().unwrap()["data"], "Synthetic response.");
            continue;
        }
        assert_eq!(status.phase, Phase::Completed, "{:?}", status.failure);
        assert_eq!((embeddings.requests(), server.requests()), (if remote { 2 } else { 0 }, 1));
        assert_eq!(harness.conversation()["scriptstate"], json!({"$sim":"only"}));
        assert_eq!(cache_rows(&harness).as_array().unwrap().len(), 1);
    }
}

// The provider is paid by the time an output script waits for the page. A page that is gone costs that script alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_output_script_that_loses_its_page_fails_alone_and_keeps_the_reply() {
    let lua = |code: &str| json!({"lowLevelAccess":true,"triggerscript":[{"comment":"","type":"manual","conditions":[],
        "effect":[{"type":"triggerlua","code":code}]}]});
    let assets = || json!({"additionalAssets":[["Night","assets/night.png","png"]],
        "customscript":[{"type":"editinput","in":"absent","out":"unused"}]});
    let mut trigger = search_trigger("only");
    trigger["triggerscript"][0]["type"] = json!("output");
    let dialog = || lua("listenEdit('editOutput', function(id, text) return text .. alertInput(id, 'name?'):await() end)");
    for (label, character, streamed, dialog) in [
        ("asset names", assets(), false, false),
        ("asset names of a stream", assets(), true, false),
        ("asset names at the end of a stream", assets(), true, false),
        ("trigger search", trigger, false, false),
        ("Lua trigger search", lua("onOutput = async(function(id) similarity(id, 'q', {'only'}):await() setChatVar(id, 'after', '1') end)"), false, false),
        ("listener dialog", dialog(), false, true),
        ("listener dialog at the end of a stream", dialog(), true, true),
    ] {
        for released in [false, true] {
            let at_end = label.contains("at the end");
            let (first, rest) = if at_end { ("See", " {{img::dusk}} and the rest.") } else { ("See {{img::dusk}}", " and the rest.") };
            let server = if streamed {
                let first = json!({"message":{"content":first},"done":false}).to_string() + "\n";
                loopback::serve_split("200 OK", &(reply(json!(rest)) + "\n"), true, None, Some(first)).await
            } else { serve("200 OK", &reply(json!(format!("{first}{rest}"))), false).await };
            let harness = search_harness(&server.origin, json!({"dynamicAssets":true,"useStreaming":streamed}), character.clone(), json!({}));
            let mut expected = harness.messages();
            let mut host = mini_lm_host();
            host["pageCalls"] = json!(true);
            let reserved = bounded(harness.reservation_with_host(host)).await;
            let Reservation::Ticket { ticket, .. } = reserved else { panic!("{label}: {reserved:?}") };
            let consumer = uuid::Uuid::new_v4().to_string();
            let execution = spawn_execute(&harness, &ticket);
            if at_end { server.release(); }
            let call = if dialog {
                commands::host_exchange(harness.handle(), ticket.clone(), consumer.clone(), true, None, None, Some(25_000)).await
            } else {
                commands::preparation_host_exchange(harness.handle(), ticket.clone(), consumer.clone(), true, None, None, Some(25_000)).await
            }.unwrap();
            assert!(matches!(call, HostExchange::Call { .. }), "{label}: {call:?}");
            if !released { harness.state().reset_renderer_session().unwrap(); }
            else if dialog { commands::release_host(harness.handle(), ticket.clone()).await.unwrap(); }
            else { commands::release_preparation_host(harness.handle(), ticket.clone(), consumer).await.unwrap(); }
            server.release();
            let _ = bounded(execution).await.unwrap();
            let status = harness.settled(&ticket).await;
            assert_eq!((status.phase, status.dispatch, status.cancel_decision), (Phase::Failed, RouteDispatch::Issued, None), "{label} {released}");
            let failure = status.failure.unwrap();
            assert_eq!((failure.category.as_str(), failure.field.as_deref(), failure.stage.as_deref(), failure.sdk_message.as_deref()),
                ("plugin", Some("lost"), Some("output"), Some("Plugin sandbox terminated")), "{label} {released}");
            let rows = harness.messages();
            expected.push(json!({"role":"char","data":format!("{first}{rest}"),"chatId":status.message_id}));
            let texts = |rows: &[Value]| rows.iter().map(|row| (row["role"].clone(), row["data"].clone(), row["chatId"].clone())).collect::<Vec<_>>();
            assert_eq!(texts(&rows), texts(&expected), "{label} {released}");
            assert!(harness.conversation()["scriptstate"].get("$after").is_none(), "{label} {released}");
            assert_eq!((server.requests(), server.dropped()), (1, 0), "{label} {released}");
        }
    }
}

// Only a search the send can reach with a model of the page asks for the page. A name of no model fails the search.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_trigger_similarity_asks_for_the_page_it_needs_and_shows_an_unknown_model() {
    let server = serve("200 OK", &reply(json!("Never requested.")), false).await;
    let mut without_low_level = search_trigger("a§b");
    without_low_level["lowLevelAccess"] = json!(false);
    for (label, root, character, local, unknown) in [
        ("a page model", json!({"hypaModel":"nomic"}), search_trigger("a§b"), true, false),
        ("no low-level access", json!({}), without_low_level, false, false),
        ("a remote model", json!({"hypaModel":"ada"}), search_trigger("a§b"), false, false),
        ("unknown model", json!({"hypaModel":"nomicGPU2"}), search_trigger("a§b"), false, true),
        ("unknown Additional Text model", json!({"hypaModel":"nomicGPU2"}), json!({"additionalText":"only"}), false, true),
    ] {
        let harness = search_harness(&server.origin, root, character, json!({}));
        let before = harness.conversation();
        let Reservation::Ticket { ticket, local_embedding, .. } = bounded(harness.reservation()).await else { panic!("{label}: refused") };
        assert_eq!(local_embedding, local, "{label}");
        if !unknown { continue; }
        bounded(spawn_execute(&harness, &ticket)).await.unwrap().unwrap();
        let status = harness.settled(&ticket).await;
        let failure = status.failure.unwrap();
        assert_eq!((status.phase, failure.category.as_str(), failure.sdk_message.as_deref()),
            (Phase::Failed, "memory", Some("Unsupported embedding model.")), "{label}");
        assert_eq!(harness.conversation(), before, "{label}");
    }
    assert_eq!(server.requests(), 0);
}

// TS's `HypaProcesser` has no abort signal, so a user Stop lets the search and the trigger finish and keeps what they
// stored; a hard stop releases the page's call and stores nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_trigger_similarity_finishes_after_a_user_stop_and_ends_at_a_hard_stop() {
    assert_search_stops(search_trigger("only"), "q", json!({"$keep":"1","$sim":"only"})).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn additional_text_finishes_minilm_after_a_user_stop_and_ends_at_a_hard_stop() {
    assert_search_stops(json!({"additionalText":"only"}), "First question.", json!({"$keep":"1"})).await;
}

async fn assert_search_stops(character: Value, query_fragment: &str, after_stop: Value) {
    for hard in [false, true] {
        let server = serve("200 OK", &reply(json!("Never requested.")), false).await;
        let harness = search_harness(&server.origin, json!({}), character.clone(), json!({"$keep":"1"}));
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
            let query = &serde_json::to_value(&offered).unwrap()["call"];
            assert_eq!(query["finishOnStop"], true);
            assert!(query["texts"][0].as_str().unwrap().contains(query_fragment), "MiniLM query after Stop");
            let part = serde_json::from_value(json!({"id":id,"index":0,"last":true,"text":answer(&[vec![1.0]]).to_string()})).unwrap();
            exchange(Some(id), Some(part), None).await.unwrap();
            bounded(execution).await.unwrap().unwrap();
            let status = harness.settled(&ticket).await;
            assert_eq!((status.phase, status.dispatch), (Phase::Cancelled, RouteDispatch::None));
            assert_eq!(harness.conversation()["scriptstate"], after_stop);
            assert_eq!(cache_rows(&harness).as_array().unwrap().len(), 1);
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
