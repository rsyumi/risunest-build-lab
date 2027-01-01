use super::*;
use crate::native_generation::anthropic_transport::tests::{KEY, PROXY_KEY};

fn reply(row: &Value) -> Reply {
    let status = match row["status"].as_u64().unwrap() {
        200 => "200 OK",
        400 => "400 Bad Request",
        500 => "500 Internal Server Error",
        other => panic!("unexpected batch fixture status {other}"),
    };
    let body = row["body"].as_str().unwrap().as_bytes().to_vec();
    if row["contentType"] == "application/x-ndjson" { Reply::Stream(vec![(body, None)]) }
    else { Reply::Respond { status, body } }
}

fn check_requests(requests: &[loopback::Request], tape: &[Value], key: &str, id: &str) -> usize {
    let mut creations = std::collections::HashSet::new();
    assert_eq!(requests.len(), tape.len(), "{id}");
    for (request, captured) in requests.iter().zip(tape) {
        let mut expected = captured.clone();
        if request.path.ends_with("/batches") {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            let token = body["requests"][0]["custom_id"].as_str().unwrap();
            let uuid = uuid::Uuid::parse_str(token).unwrap();
            assert_eq!(uuid.get_version_num(), 4, "{id}");
            assert_eq!(uuid.get_variant(), uuid::Variant::RFC4122, "{id}");
            assert!(creations.insert(uuid), "{id}: reused a batch id across attempts");
            expected["body"] = json!(captured["body"].as_str().unwrap().replace("{uuid}", token));
        } else if captured["method"] == "GET" {
            expected["body"] = json!("");
        }
        anthropic_wire(request, &expected, key, id);
    }
    creations.len()
}

#[tokio::test]
async fn batch_closed_without_snapshot_skips_editoutput_only_for_server_cancellation() {
    let (_, oracle) = buffered_oracle(ANTHROPIC_CASES, ANTHROPIC_CAPTURE);
    let first = &oracle["cases"][0]["result"];
    let ok = |body: Value| Reply::Respond { status: "200 OK", body: body.to_string().into_bytes() };
    let success = |text: &str| json!({"type":"succeeded","message":{"content":[{"type":"text","text":text}]}});
    for (continued, result, expected) in [
        (false, json!({"type":"canceled"}), ""),
        (false, success(""), "Empty reply."),
        (false, success("seed{setvar::batch::yes}}Reply."), "Reply."),
        (true, json!({"type":"canceled"}), "Second question."),
        (true, success(""), "Edited prefix."),
    ] {
        let server = serve(vec![
            ok(json!({"id":"msgbatch_end"})), ok(json!({"processing_status":"ended"})), ok(json!({"result":result})),
        ]).await;
        let mut database = buffered_oracle_database(first, first, &server.origin);
        database["claudeAPIKey"] = json!(KEY);
        database["claudeBatching"] = json!(true);
        database["characters"][0]["customscript"] = json!([output_rule("^$", "Empty reply."), output_rule("^seed", "{"),
            output_rule("^Second question[.]$", "Edited prefix.")]);
        let mut harness = setup_database(database);
        if continued { harness.intent.mode = crate::native_generation::inputs::SendMode::Continue { used_continue_tokens: 0 }; }
        harness.intent.host = Some(output_host(false));
        let mut ready = harness.ready().await;
        ready.set_anthropic_test_url(format!("{}/v1/messages", server.origin));
        ready.set_anthropic_batch_test_timing(0, 0, 250);
        let execution = finish(harness.execute(ready)).await;
        assert_eq!(phase(&execution), Phase::Completed, "{execution:?}");
        let rows = harness.messages();
        assert_eq!(rows.len(), harness.message_count + usize::from(!continued));
        assert_eq!(rows.last().unwrap()["data"], expected, "batch stream snapshot processing");
        assert_eq!(execution.output.unwrap().output_hash, risunest_sync_wire::hash(expected.as_bytes()));
        if expected == "Reply." {
            assert_eq!(harness.conversation()["scriptstate"]["$batch"], "yes");
        }
    }
}

#[tokio::test]
async fn batch_continue_stop_before_the_first_snapshot_keeps_the_original_tail() {
    let (_, oracle) = buffered_oracle(ANTHROPIC_CASES, ANTHROPIC_CAPTURE);
    let first = &oracle["cases"][0]["result"];
    let create = Arc::new(Notify::new());
    let server = serve(vec![
        gated(&create, Reply::Respond { status: "200 OK", body: br#"{"id":"msgbatch_pending"}"#.to_vec() }),
        Reply::HoldHeaders,
        Reply::Respond { status: "200 OK", body: br#"{"processing_status":"canceling"}"#.to_vec() },
    ]).await;
    let mut database = buffered_oracle_database(first, first, &server.origin);
    database["claudeAPIKey"] = json!(KEY);
    database["claudeBatching"] = json!(true);
    let mut harness = setup_database(database);
    harness.intent.mode = crate::native_generation::inputs::SendMode::Continue { used_continue_tokens: 0 };
    let original = harness.messages();
    let mut ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    ready.set_anthropic_test_url(format!("{}/v1/messages", server.origin));
    ready.set_anthropic_batch_test_timing(0, 0, 250);
    let task = harness.execute(ready);
    server.seen().await;
    create.notify_one();
    server.seen().await;
    assert!(harness.store.generation_stream_partial(&ticket).unwrap().is_none());
    assert!(owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).is_none());
    service::cancel_generation(&mut harness.store, &ticket).unwrap();
    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Cancelled, "{execution:?}");
    assert!(execution.output.is_none());
    assert_eq!(harness.messages(), original);
    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[2].path, "/v1/messages/batches/msgbatch_pending/cancel");
}

#[tokio::test]
async fn a_stopped_batch_records_its_status_read_and_its_cancel_with_the_reply() {
    use crate::native_generation::hypa_http_tests::isolate_loopback_test;
    use risunest_network_log::{Query, Recorder, Settings};

    if isolate_loopback_test(concat!(module_path!(), "::a_stopped_batch_records_its_status_read_and_its_cancel_with_the_reply")) { return; }
    let directory = tempfile::tempdir().unwrap();
    let recorder = Recorder::open(directory.path().join("recent"), directory.path().join("retained")).unwrap();
    recorder.configure(Settings { enabled: true, ..Default::default() }).unwrap();
    risunest_network_log::install(recorder.clone());
    let (_, oracle) = buffered_oracle(ANTHROPIC_CASES, ANTHROPIC_CAPTURE);
    let first = &oracle["cases"][0]["result"];
    let server = serve(vec![
        Reply::Respond { status: "200 OK", body: br#"{"id":"msgbatch_pending"}"#.to_vec() }, Reply::HoldHeaders,
        Reply::Respond { status: "200 OK", body: br#"{"processing_status":"canceling"}"#.to_vec() },
    ]).await;
    let mut database = buffered_oracle_database(first, first, &server.origin);
    database["claudeAPIKey"] = json!(KEY);
    database["claudeBatching"] = json!(true);
    let mut harness = setup_database(database);
    let mut ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    ready.set_anthropic_test_url(format!("{}/v1/messages", server.origin));
    ready.set_anthropic_batch_test_timing(0, 0, 5_000);
    let task = harness.execute(ready);
    server.seen().await;
    server.seen().await;
    service::cancel_generation(&mut harness.store, &ticket).unwrap();
    assert_eq!(phase(&finish(task).await), Phase::Cancelled);
    let rows = recorder.list(Query::default()).unwrap().items;
    let mut paths = rows.iter().map(|row| (row.method.as_str(), row.url.strip_prefix(&server.origin).unwrap())).collect::<Vec<_>>();
    paths.sort();
    assert_eq!(paths, [("GET", "/v1/messages/batches/msgbatch_pending"), ("POST", "/v1/messages/batches"),
        ("POST", "/v1/messages/batches/msgbatch_pending/cancel")]);
    assert!(rows[0].reply_id.is_some());
    assert!(rows.iter().all(|row| row.reply_id == rows[0].reply_id));
    let shown = harness.store.request_history().requests(rows[0].reply_id.as_ref().unwrap());
    assert_eq!(shown.iter().map(|request| request.body.as_bytes()).collect::<Vec<_>>(), [&*server.requests()[0].body], "only the batch is listed");
    recorder.shutdown();
}

#[tokio::test]
async fn replay_send_oracle() {
    let (definitions, oracle) = buffered_oracle(
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/anthropic/batch-send.cases.json"),
        include_bytes!("../../../tests/fixtures/rust-core/native-generation/anthropic/batch-send.expected.json"),
    );
    let first = &oracle["cases"][0]["result"];
    let cases = definitions["cases"].as_array().unwrap();
    assert!(!cases.is_empty());
    for (definition, record) in cases.iter().zip(oracle["cases"].as_array().unwrap()) {
        assert_eq!(definition["id"], record["id"]);
        let id = record["id"].as_str().unwrap();
        let result = &record["result"];
        let stop = id == "batch-stop";
        let tape = result["requests"]["tape"].as_array().unwrap();
        // Stop ends native polling at the cancel POST. TS continues to poll after abandoning the reader.
        let tape = if stop {
            assert!(tape[2]["wire"]["path"].as_str().unwrap().ends_with("/cancel"));
            &tape[..3]
        } else { &tape[..] };
        let replies = definition["replies"].as_array().unwrap();
        assert_eq!(replies.len(), result["requests"]["count"].as_u64().unwrap() as usize, "{id}");
        let observe = matches!(id, "batch-succeeded" | "batch-proxy" | "batch-stop");
        let create = Arc::new(Notify::new());
        let poll = Arc::new(Notify::new());
        // Hold both Stop exchanges open so only cancellation and the independent cancel deadline can end them.
        let server = serve(replies[..tape.len()].iter().enumerate().map(|(index, row)| match index {
            0 if observe => Reply::Gated(create.clone(), Box::new(reply(row))),
            1 | 2 if stop => Reply::HoldHeaders,
            1 if observe => Reply::Gated(poll.clone(), Box::new(reply(row))),
            _ => reply(row),
        }).collect()).await;
        let mut database = buffered_oracle_database(first, result, &server.origin);
        let proxy = database["botPresets"][0]["aiModel"] == "reverse_proxy";
        database["claudeAPIKey"] = json!(KEY);
        if proxy { database["botPresets"][0]["proxyKey"] = json!(PROXY_KEY); }
        if id == "batch-succeeded" { assert_ne!(database["useStreaming"], true); }
        let mut harness = setup_database(database);
        let original = harness.messages();
        let (ticket, streaming, ..) = service::reserve_ollama_with_route(&mut harness.store, &harness.intent, None).unwrap();
        assert!(streaming, "{id}: batch reservation");
        if id == "batch-succeeded" {
            harness.commit(WorkingSetCommit { root_mutations: Some(vec![
                RootMutation::Set { key: "claudeBatching".into(), value: json!(false) },
            ]), ..Default::default() });
        }
        let mut ready = harness.ready_for(&ticket, RegistryLimits::PRODUCTION).await;
        if !proxy { ready.set_anthropic_test_url(format!("{}/v1/messages", server.origin)); }
        let elapsed = if id == "batch-timeout" { 87_060_000 } else { 0 };
        ready.set_anthropic_batch_test_timing(0, elapsed, 250);
        let task = harness.execute(ready);
        let mut created_at = None;
        if observe {
            server.seen().await;
            let scope = owner::scope(&harness.store).unwrap();
            assert!(owner::stream_output(&scope, &ticket).is_none(), "{id}: visible before create");
            assert!(harness.store.generation_stream_partial(&ticket).unwrap().is_none(), "{id}: before create");
            let before_id = now_millis();
            create.notify_one();
            server.seen().await;
            assert_eq!(harness.store.generation_stream_partial(&ticket).unwrap(), Some((1, String::new())), "{id}: empty checkpoint at create");
            assert_eq!(owner::stream_output(&scope, &ticket).unwrap().newest().as_deref(), Some(""), "{id}: live row");
            let status = harness.store.generation_status(&ticket).unwrap();
            assert_eq!(status.phase, Phase::Running, "{id}");
            assert!((before_id..=now_millis()).contains(&status.message_time), "{id}: creation time");
            created_at = Some(status.message_time);
            assert_eq!(harness.messages(), original, "{id}: committed before settlement");
            if stop { service::cancel_generation(&mut harness.store, &ticket).unwrap(); }
            else { poll.notify_one(); }
        }
        let execution = finish(task).await;
        let expected = if stop { Phase::Cancelled } else if result["returned"] == true { Phase::Completed } else { Phase::Failed };
        assert_eq!(phase(&execution), expected, "{id}: {execution:?}");
        let attempts = check_requests(&server.requests(), tape, if proxy { PROXY_KEY } else { KEY }, id);
        let dispatch = harness.store.generation_execution(&ticket).unwrap().unwrap();
        assert_eq!(dispatch.dispatch_attempts as usize, attempts, "{id}: only create claims a new attempt");
        assert_eq!(dispatch.dispatch_id, execution.dispatch_id, "{id}");
        let expected_error = result["thrown"].as_str().or_else(|| result["alerts"][0]["text"].as_str());
        let error = execution.diagnostic.as_ref().map(|d| String::from_utf16_lossy(d.message.as_ref().unwrap()));
        assert_eq!(error.as_deref(), expected_error, "{id}");
        assert!(harness.store.generation_stream_partial(&ticket).unwrap().is_none(), "{id}: settled checkpoint");
        if matches!(id, "batch-succeeded" | "batch-poll-http") {
            let shown = harness.store.request_history().requests(&harness.store.generation_status(&ticket).unwrap().message_id);
            let requests = server.requests();
            let last = requests.last().unwrap();
            assert_eq!(last.path.ends_with("/results"), id == "batch-succeeded", "{id}");
            assert_eq!(shown.len(), 1, "{id}: one request with its result");
            assert_eq!(shown[0].body.as_bytes(), requests[0].body, "{id}");
            assert_eq!(shown[0].url, format!("{}{}", server.origin, last.path), "{id}");
            assert_eq!(shown[0].response, replies.last().unwrap()["body"].as_str().unwrap(), "{id}");
        }
        let rows = harness.messages();
        assert_eq!(rows.len() as u64, result["stored"]["messageCount"].as_u64().unwrap(), "{id}");
        let output = &result["stored"]["outputs"][0];
        if let Some(text) = output["text"].as_str() {
            assert_labeled_output_row(&harness, &ticket, &execution, text, output["generationInfo"]["model"].as_str().unwrap());
            let row = rows.last().unwrap();
            for field in ["inputTokens", "outputTokens", "maxContext", "stopReason", "truncated", "tokenBreakdown"] {
                assert_eq!(row["generationInfo"][field], output["generationInfo"][field], "{id}: {field}");
            }
            if let Some(time) = created_at {
                assert_eq!(result["stored"]["timeAtCreate"], true, "{id}");
                assert_eq!(row["time"].as_u64(), Some(time), "{id}: completion changed the creation time");
            }
        } else {
            assert_eq!(rows, original, "{id}");
            assert!(execution.output.is_none(), "{id}");
        }
    }
}
