use super::{
    finish, loopback,
    openai_send_oracle_support::{assert_reopened_send, assert_request, replay_reply},
    owner, service, setup_database, wait_for_live_text, GenerationError, PreparationError, ReadyPreparation,
};
use crate::native_generation::prepare::route_admission_host_requests;
use serde_json::{json, Value};

#[tokio::test]
#[ignore = "requires the fresh stock OpenRouter TypeScript Send capture"]
async fn live_openrouter_send_matches_fresh_typescript_oracle() {
    let path = std::env::var_os("RISUNEST_STOCK_OPENROUTER_SEND_ORACLE")
        .expect("fresh OpenRouter Send capture");
    let oracle: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(oracle["schema"], 1);
    let cases = oracle["cases"].as_array().unwrap();
    assert_eq!(
        cases.iter().map(|case| case["id"].as_str().unwrap()).collect::<Vec<_>>(),
        ["selected-buffered", "auto-stream", "bound-stop", "instruct-fallback", "free-fallback"],
    );
    for case in cases {
        let id = case["id"].as_str().unwrap();
        let db = &case["database"];
        let key = db["root"]["openrouterKey"].as_str().unwrap();
        assert!(key.starts_with("synthetic-"), "only synthetic credentials may be replayed");
        let mut database = db["root"].clone();
        database["botPresets"] = db["presets"].clone();
        database["characters"] = json!([db["character"]]);
        let mut harness = setup_database(database);
        harness.intent.effective_preset_id = case["effectivePresetId"].as_str().unwrap().into();
        let before = harness.messages();
        assert_eq!(json!(before), db["character"]["chats"][0]["message"], "{id}");
        let expected_requests = case["requests"].as_array().unwrap();
        let revision = harness.store.revision().unwrap();
        let reservation = service::reserve_ollama(&mut harness.store, &harness.intent);
        if let Some(expected) = case["decline"].as_str() {
            assert!(matches!(&reservation,
                Err(GenerationError::Preparation(PreparationError::Unsupported(field))) if field == expected),
                "{id}: {reservation:?}");
            assert_eq!(harness.store.revision().unwrap(), revision, "{id}");
            assert_eq!(harness.messages(), before, "{id}");
            assert!(service::active_generations(&harness.store).unwrap().is_empty(), "{id}");
            let snapshot = harness.store.generation_preparation_snapshot(&harness.intent).unwrap();
            assert_eq!(route_admission_host_requests(&snapshot),
                (Err(PreparationError::Unsupported(expected.into())), 0), "{id}");
            continue;
        }

        let ticket = reservation.unwrap_or_else(|error| panic!("{id}: admission failed: {error:?}"));
        let mut ready = match harness.prepare(&ticket).await {
            Ok(ReadyPreparation::Ready(ready)) => ready,
            other => panic!("{id}: preparation did not become ready: {other:?}"),
        };
        let server = loopback::serve(expected_requests.iter().map(|request| replay_reply(&request["reply"])).collect()).await;
        ready.set_openrouter_test_origin(&server.origin);
        let running = harness.execute(ready);
        let stopped = case["stopped"] == true;
        let expected_output = &case["output"];
        if stopped {
            server.seen().await;
            let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket)
                .unwrap_or_else(|| panic!("{id}: no live stream after dispatch"));
            let expected_text = expected_output["text"].as_str().unwrap();
            wait_for_live_text(&live, |text| text == expected_text).await;
            service::cancel_generation(&mut harness.store, &ticket).unwrap();
            server.stream_closed().await;
        }
        let execution = finish(running).await;
        let requests = server.requests();
        assert_eq!(requests.len(), expected_requests.len(), "{id}: {execution:?}");
        for (request, expected) in requests.iter().zip(expected_requests) {
            assert_request(request, expected, "https://openrouter.ai", id);
        }
        assert_reopened_send(&harness, &ticket, &execution, case, key);
    }
}
