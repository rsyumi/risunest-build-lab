use super::{
    finish, gated, loopback,
    openai_send_oracle_support::{assert_request, replay_reply},
    phase, service, setup_database, Phase, ReadyPreparation,
};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::Notify;

#[tokio::test]
#[ignore = "requires the fresh direct buffered Reroll TypeScript capture"]
async fn live_direct_reroll_matches_fresh_typescript_oracle() {
    let path = std::env::var_os("RISUNEST_DIRECT_REROLL_ORACLE")
        .expect("fresh direct buffered Reroll capture");
    let oracle: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(oracle["schema"], 1);
    let cases = oracle["cases"].as_array().unwrap();
    assert_eq!(
        cases.iter().map(|case| case["id"].as_str().unwrap()).collect::<Vec<_>>(),
        ["chat-completions-replace", "chat-completions-stop", "responses-replace", "gemini-bound-replace"],
    );

    for case in cases {
        let id = case["id"].as_str().unwrap();
        let family = case["family"].as_str().unwrap();
        let db = &case["database"];
        let key = if family == "gemini" { &db["root"]["google"]["accessToken"] } else { &db["root"]["openAIKey"] };
        assert!(key.as_str().unwrap().starts_with("synthetic-"), "only synthetic credentials may be replayed");
        let active = &case["active"];
        let history = active["message"].as_array().unwrap();
        let recovery = &active["rerollRecovery"];
        assert_eq!(recovery["phase"], "generating", "{id}");
        assert_eq!(recovery["startIndex"], history.len(), "{id}");
        assert_eq!(recovery["original"][0]["data"], "Original reply.", "{id}");

        // The renderer has already durably entered its generating checkpoint when it reserves the owner.
        let mut character = db["character"].clone();
        character["chats"][0] = active.clone();
        let mut database = db["root"].clone();
        database["botPresets"] = db["presets"].clone();
        database["characters"] = json!([character]);
        let mut harness = setup_database(database);
        harness.intent.effective_preset_id = case["effectivePresetId"].as_str().unwrap().into();
        let ticket = service::reserve_ollama(&mut harness.store, &harness.intent)
            .unwrap_or_else(|error| panic!("{id}: admission failed: {error:?}"));
        let mut ready = match harness.prepare(&ticket).await {
            Ok(ReadyPreparation::Ready(ready)) => ready,
            other => panic!("{id}: preparation did not become ready: {other:?}"),
        };

        let expected_requests = case["requests"].as_array().unwrap();
        assert_eq!(expected_requests.len(), 1, "{id}");
        let expected = &expected_requests[0];
        let release = Arc::new(Notify::new());
        let server = loopback::serve(vec![gated(&release, replay_reply(&expected["reply"]))]).await;
        let origin = match family {
            "chat" => {
                ready.set_openai_direct_test_url(format!("{}/v1/chat/completions", server.origin));
                "https://api.openai.com"
            }
            "responses" => {
                ready.set_openai_direct_test_url(format!("{}/v1/responses", server.origin));
                "https://api.openai.com"
            }
            "gemini" => {
                ready.set_gemini_test_origin(&server.origin);
                "https://generativelanguage.googleapis.com"
            }
            _ => panic!("{id}: unexpected Reroll provider {family}"),
        };
        let running = harness.execute(ready);
        server.seen().await;
        let waiting = harness.conversation();
        assert_eq!(&waiting["message"], &active["message"], "{id}");
        assert_eq!(&waiting["rerollRecovery"], recovery, "{id}");

        let stopped = case["stopped"] == true;
        if stopped {
            service::cancel_generation(&mut harness.store, &ticket).unwrap();
        } else {
            release.notify_one();
        }
        let execution = finish(running).await;
        let requests = server.requests();
        assert_eq!(requests.len(), 1, "{id}");
        assert_request(&requests[0], expected, origin, id);

        let mut reopened = harness.store.open_native_job_store().unwrap();
        let status = service::resolve_owner(&mut reopened, &ticket).unwrap();
        assert_eq!(status.phase, phase(&execution), "{id}");
        let conversation = reopened.read_conversation("character", "conversation", None).unwrap().unwrap().value;
        let rows = conversation["message"].as_array().unwrap();
        if stopped {
            assert_eq!(status.phase, Phase::Cancelled, "{id}");
            assert!(execution.output.is_none(), "{id}");
            assert_eq!(rows, history, "{id}");
            assert_eq!(&conversation["rerollRecovery"], recovery, "{id}");
        } else {
            assert_eq!(status.phase, Phase::Completed, "{id}");
            assert_eq!(rows.len(), history.len() + 1, "{id}");
            assert_eq!(&rows[..history.len()], history, "{id}");
            let row = rows.last().unwrap();
            let expected = &case["output"];
            assert_eq!(row["data"], expected["text"], "{id}");
            for field in ["model", "inputTokens", "outputTokens", "maxContext"] {
                assert_eq!(row["generationInfo"][field], expected["generationInfo"][field], "{id}: {field}");
            }
            assert_eq!(row["chatId"], status.message_id, "{id}");
            let mut tracked = recovery.clone();
            tracked["firstOutput"] = json!({ "id": status.message_id, "offset": 0 });
            tracked["outputs"][status.message_id.as_str()] = row.clone();
            assert_eq!(conversation["rerollRecovery"], tracked, "{id}");
        }
    }
}
