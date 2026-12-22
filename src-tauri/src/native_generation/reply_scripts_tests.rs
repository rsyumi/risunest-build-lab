//! CBS and regex scripts on a reply.

use super::*;

#[tokio::test]
async fn a_rule_with_an_unevaluable_pattern_is_left_out_of_the_send() {
    use std::sync::atomic::Ordering;
    for streaming in [false, true] {
        let terminal = Arc::new(Notify::new());
        let server = serve(vec![if streaming {
            Reply::Stream(vec![
                (stream_line(&json!({"message":{"content":"Seed"},"done":false})), None),
                (stream_line(&json!({"message":{"content":"."},"done":true})), Some(terminal.clone())),
            ])
        } else { reply(r#""Seed.""#, None) }]).await;
        // The reservation captured no viewport, so nothing can give this pattern its value.
        let mut harness = output_harness(&server.origin, &json!({"root":{"useStreaming":streaming},"character":{"customscript":[
            {"type":"editoutput","in":"{{screenwidth}}","out":"replaced","ableFlag":true,"flag":"g<cbs>"},
            output_rule("Seed", "Grown")
        ]}}));
        let notices = Arc::new(AtomicUsize::new(0));
        let seen = notices.clone();
        harness.host = harness.host.clone().with_regex_notice(Arc::new(move || { seen.fetch_add(1, Ordering::SeqCst); }));
        let ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let task = harness.execute(ready);
        if streaming {
            server.seen().await;
            let live = owner::stream_output(&owner::scope(&harness.store).unwrap(), &ticket).unwrap();
            assert_eq!(&*live_text(&live).await, "Grown");
            terminal.notify_one();
        }
        let execution = finish(task).await;
        assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
        assert_output_row(&harness, &ticket, &execution, "Grown.");
        assert_eq!(notices.load(Ordering::SeqCst), 1, "streaming={streaming}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_script_enabled_during_the_request_brings_the_dynamic_asset_search() {
    let release = Arc::new(Notify::new());
    let server = serve(vec![gated(&release, reply(r#""See {{img::dusk}}.""#, None))]).await;
    let embeddings = serve((0..2).map(|_| Reply::Respond {
        status: "200 OK", body: br#"{"data":[{"embedding":[1,0]}]}"#.to_vec(),
    }).collect()).await;
    let mut harness = output_harness(&server.origin, &json!({
        "root":{"dynamicAssets":true,"hypaModel":"custom",
            "hypaCustomSettings":{"url":embeddings.origin,"model":"synthetic-embedding","key":""}},
        "character":{"additionalAssets":[["Night","assets/night.png","png"]]}
    }));
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let task = harness.execute(ready);
    server.seen().await;
    let mut preset = harness.store.read_preset("preset-a", None).unwrap().unwrap().value;
    preset["regex"] = json!([output_rule("absent", "safe")]);
    harness.commit(WorkingSetCommit { replace_presets: Some(vec![preset]), ..Default::default() });
    release.notify_one();
    let execution = finish(task).await;
    assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
    assert_output_row(&harness, &ticket, &execution, "See {{img::Night}}.");
    assert_eq!(embeddings.requests().len(), 2);
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn an_output_trigger_whose_cbs_fails_keeps_the_reply() {
    let server = serve(vec![reply(r#""Seed.""#, None)]).await;
    // The reservation captured no viewport.
    let mut harness = output_harness(&server.origin, &json!({"character":{"triggerscript":[
        {"comment":"","type":"output","conditions":[],"effect":[
            {"type":"v2SetVar","operator":"=","var":"before","valueType":"value","value":"{{lastmessage}}","indent":0},
            {"type":"v2SetVar","operator":"=","var":"width","valueType":"value","value":"{{screenwidth}}","indent":0}
        ]}
    ]}}));
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Failed, "{:?}", execution.diagnostic);
    assert_eq!(harness.evidence(&ticket).failure, failure("unsupported-output", Some("cbs.screenwidth"), Some("output")));
    assert_output_row(&harness, &ticket, &execution, "Seed.");
    assert_eq!(harness.conversation()["scriptstate"]["$before"], "Seed.");
    assert!(harness.conversation()["scriptstate"].get("$width").is_none());
    assert_eq!(server.requests().len(), 1);
}
