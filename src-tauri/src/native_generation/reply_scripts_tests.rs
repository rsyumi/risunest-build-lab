//! CBS and regex scripts on a reply.

use super::*;
use super::super::{commands, preview_tests, stopped_search, stuck_pattern};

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
        // A text of 256 MB is past what a parse may build, so nothing can give this pattern its value.
        let pattern = format!("{{{{replace::{0}::a::{0}}}}}", "a".repeat(16_000));
        let mut harness = output_harness(&server.origin, &json!({"root":{"useStreaming":streaming},"character":{"customscript":[
            {"type":"editoutput","in":pattern,"out":"replaced","ableFlag":true,"flag":"g<cbs>"},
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

#[tokio::test]
async fn a_rule_past_a_native_limit_is_left_out_of_the_send() {
    use std::sync::atomic::Ordering;
    let nested = format!("{}a{}", "(?:".repeat(300), ")".repeat(300));
    let text = format!("{}!", "a".repeat(3000));
    for kind in ["editprocess", "editoutput"] {
        let server = serve(vec![reply(&json!(text).to_string(), None)]).await;
        let rule = |pattern: &str, replacement: &str| json!({"type":kind,"in":pattern,"out":replacement});
        let mut harness = output_harness(&server.origin, &json!({
            "character":{"customscript":[rule(&nested, "X"), rule(&stuck_pattern(), "X"), rule("!", "?")]},
            "messages":[{"role":"user","chatId":"first","data":text},{"role":"char","chatId":"second","data":text},
                {"role":"user","chatId":"third","data":text}]
        }));
        let notices = Arc::new(AtomicUsize::new(0));
        let seen = notices.clone();
        harness.host = harness.host.clone().with_regex_notice(Arc::new(move || { seen.fetch_add(1, Ordering::SeqCst); }));
        let ready = harness.ready().await;
        let ticket = ready.ticket().clone();
        let execution = finish(harness.execute(ready)).await;
        assert_eq!(phase(&execution), Phase::Completed, "{kind}: {:?}", execution.diagnostic);
        let changed = text.replace('!', "?");
        let (sent, stored) = if kind == "editprocess" { (&changed, &text) } else { (&text, &changed) };
        let request: Value = serde_json::from_slice(&server.requests()[0].body).unwrap();
        let turns: Vec<_> = request["messages"].as_array().unwrap().iter().filter(|row| row["content"].as_str().unwrap().starts_with("aaaa")).collect();
        assert_eq!(turns.len(), 3, "{kind}");
        assert!(turns.iter().all(|row| row["content"] == **sent), "{kind}: {turns:?}");
        assert_output_row(&harness, &ticket, &execution, stored);
        assert_eq!(notices.load(Ordering::SeqCst), 1, "{kind}");
    }
}

#[tokio::test]
async fn a_rule_that_ran_out_of_time_in_an_earlier_send_is_left_out_of_the_same_text() {
    use std::sync::atomic::Ordering;
    let server = serve(vec![reply(r#""abc""#, None)]).await;
    let rule = |kind: &str| json!({"type":kind,"in":"(?=a)a","out":"X"});
    let mut harness = output_harness(&server.origin, &json!({
        "character":{"customscript":[rule("editprocess"), rule("editoutput")]},
        "messages":[{"role":"user","chatId":"first","data":"abc"},{"role":"char","chatId":"second","data":"abd"},{"role":"user","chatId":"third","data":"abc"}]
    }));
    let notices = Arc::new(AtomicUsize::new(0));
    let seen = notices.clone();
    // Both sends take the memory here, before a page that another test loads can empty it in between.
    let earlier = harness.host.clone().with_regex_notice(Arc::new(|| {}));
    harness.host = harness.host.clone().with_regex_notice(Arc::new(move || { seen.fetch_add(1, Ordering::SeqCst); }));
    for kind in ["editprocess", "editoutput"] { stopped_search::rule(earlier.regex_limits().unwrap(), &rule(kind), "abc"); }
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
    let request: Value = serde_json::from_slice(&server.requests()[0].body).unwrap();
    let turns: Vec<_> = request["messages"].as_array().unwrap().iter().filter_map(|row| row["content"].as_str())
        .filter(|text| text.ends_with("bc") || text.ends_with("bd")).collect();
    assert_eq!(turns, ["abc", "Xbd", "abc"]);
    assert_output_row(&harness, &ticket, &execution, "abc");
    assert_eq!(notices.load(Ordering::SeqCst), 0);
}

/// A preview gives no notice, so the send after it does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rule_left_out_of_a_preview_is_told_by_the_next_send() {
    use std::sync::atomic::Ordering;
    let (root, preset, mut character) = preview_tests::case_records("ollama-hosted");
    let messages = json!([{"role":"user","chatId":"first","data":"abc"}]);
    character["chats"][0]["message"] = messages.clone();
    let mut seen = Vec::new();
    // A page that another test loads in between empties the memory.
    for attempt in 0..3 {
        let rule = json!({"type":"editprocess","in":"(?=a)a","out":format!("X{attempt}")});
        character["customscript"] = json!([rule]);
        let page = preview_tests::setup(&root, &preset, &character);
        stopped_search::rule(crate::render_display_regex::run_limits(None), &rule, "abc");
        let host = json!({"timeZone":{"transitions":[[0,0]],"end":8_640_000_000_000_000_i64},"regexExcluded":false});
        let preview = commands::preview(page.handle(), page.request("prompt", Some(host))).await.unwrap();
        let mut runs = vec![(serde_json::to_value(&preview).unwrap()["prompt"].to_string().contains("\"abc\""), 0)];
        for _ in 0..2 {
            let server = serve(vec![reply(r#""Reply.""#, None)]).await;
            let mut harness = output_harness(&server.origin, &json!({"character":{"customscript":[rule]}, "messages":messages}));
            let notices = Arc::new(AtomicUsize::new(0));
            let seen = notices.clone();
            harness.host = harness.host.clone().with_regex_notice(Arc::new(move || { seen.fetch_add(1, Ordering::SeqCst); }));
            let ready = harness.ready().await;
            let execution = finish(harness.execute(ready)).await;
            assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
            runs.push((String::from_utf8(server.requests()[0].body.clone()).unwrap().contains("\"abc\""), notices.load(Ordering::SeqCst)));
        }
        if runs == [(true, 0), (true, 1), (true, 0)] { return; }
        seen.push(runs);
    }
    panic!("{seen:?}");
}

#[tokio::test]
async fn a_rule_over_a_long_block_changes_the_prompt_and_the_reply() {
    let thinking = format!("<thinking>{}</thinking>", "A line of thought.\n".repeat(1000));
    let server = serve(vec![reply(&json!(format!("{thinking}Answer.")).to_string(), None)]).await;
    let rule = |kind: &str| json!({"type":kind,"in":"<thinking>(.|\\n)*?</thinking>","out":""});
    let mut harness = output_harness(&server.origin, &json!({
        "character":{"customscript":[rule("editprocess"), rule("editoutput")]},
        "messages":[{"role":"char","chatId":"first","data":format!("{thinking}Earlier.")},{"role":"user","chatId":"second","data":"Next."}]
    }));
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
    let request = String::from_utf8(server.requests()[0].body.clone()).unwrap();
    assert!(request.contains("Earlier.") && !request.contains("A line of thought."), "{} bytes", request.len());
    assert_output_row(&harness, &ticket, &execution, "Answer.");
}

/// A search a limit stopped finds nothing, in the triggers before, around and after the request.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_trigger_search_past_a_limit_leaves_the_send_going() {
    use std::sync::atomic::Ordering;
    let text = format!("{}!", "a".repeat(3000));
    let test = |var: &str| json!({"type":"v2RegexTest","valueType":"value","value":text,"regexType":"value","regex":stuck_pattern(),
        "flagsType":"value","flags":"","outputVar":var,"indent":0});
    let trigger = |kind: &str, effect: Value| json!({"comment":"","type":kind,"conditions":[],"effect":effect});
    let server = serve(vec![reply(r#""Reply.""#, None)]).await;
    let mut harness = output_harness(&server.origin, &json!({
        "character":{"triggerscript":[trigger("start", json!([test("before")])), trigger("output", json!([test("after")])),
            trigger("request", json!([test("around"),
                {"type":"v2SetRequestState","indexType":"value","index":"0","valueType":"var","value":"around","indent":0}]))]}
    }));
    let notices = Arc::new(AtomicUsize::new(0));
    let seen = notices.clone();
    harness.host = harness.host.clone().with_regex_notice(Arc::new(move || { seen.fetch_add(1, Ordering::SeqCst); }));
    let ready = harness.ready().await;
    let ticket = ready.ticket().clone();
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
    let request: Value = serde_json::from_slice(&server.requests()[0].body).unwrap();
    assert_eq!(request["messages"][0]["content"], "0");
    let state = harness.conversation()["scriptstate"].clone();
    assert_eq!((&state["$before"], &state["$after"]), (&json!("0"), &json!("0")));
    assert_output_row(&harness, &ticket, &execution, "Reply.");
    assert_eq!(notices.load(Ordering::SeqCst), 1);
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
    assert_eq!(harness.evidence(&ticket).failure, failure("invalid", Some("cbs-declined:screenwidth"), Some("output")));
    assert_output_row(&harness, &ticket, &execution, "Seed.");
    assert_eq!(harness.conversation()["scriptstate"]["$before"], "Seed.");
    assert!(harness.conversation()["scriptstate"].get("$width").is_none());
    assert_eq!(server.requests().len(), 1);
}

// The response oracle's script-inject-new, stream-inject and continue-inject-read use the same rules.
#[tokio::test]
async fn an_injected_reply_row_ends_as_the_processed_reply() {
    use std::sync::atomic::Ordering;
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    // Before a listener runs, the owner stores what the rules wrote.
    let listener = json!([{"comment":"","type":"manual","conditions":[],"effect":[{"type":"triggerlua",
        "code":"listenEdit('editOutput', function(id, value) setChatVar(id, 'seen', value) return value end)"}]}]);
    for triggers in [json!([]), listener] {
        for (streaming, continuing, received, expected) in [
            (false, false, ["A sec", "ret word."], "A secret word."),
            (true, false, ["A sec", "ret word. END"], "A  word. [A secret word. END]"),
            (false, true, ["sec", "ret word. END"], "Before:  word. [Before: secret word. END]"),
            (true, true, ["sec", "ret word. END"], "Before:  word. [Before: secret word. END]"),
        ] {
            let server = serve(vec![if streaming {
                Reply::Stream(received.iter().enumerate()
                    .map(|(index, content)| (stream_line(&json!({"message":{"content":content},"done":index == 1})), None)).collect())
            } else { reply(&json!(received.concat()).to_string(), None) }]).await;
            let mut messages = text_fixture()["messages"].clone();
            if continuing {
                messages.as_array_mut().unwrap().push(json!({"role":"char","data":"Before: ","chatId":"continue-base","saying":"character","time":100}));
            }
            let mut harness = output_harness(&server.origin, &json!({
                "root":{"useStreaming":streaming}, "messages":messages,
                "character":{"triggerscript":triggers,"customscript":[output_rule("secret", "@@inject"), output_rule("^([AB].*)END$", "$1[{{lastmessage}}]")]}
            }));
            if continuing { harness.intent.mode = crate::native_generation::inputs::SendMode::Continue { used_continue_tokens: 0 }; }
            let notices = Arc::new(AtomicUsize::new(0));
            let seen = notices.clone();
            harness.host = harness.host.clone().with_regex_notice(Arc::new(move || { seen.fetch_add(1, Ordering::SeqCst); }));
            let ready = harness.ready().await;
            let execution = finish(harness.execute(ready)).await;
            let name = format!("streaming={streaming} continuing={continuing} {triggers}");
            assert_eq!(phase(&execution), Phase::Completed, "{name}: {:?}", execution.diagnostic);
            let rows = harness.messages();
            let kept = messages.as_array().unwrap().len() - usize::from(continuing);
            assert_eq!((rows.len(), &rows[..kept]), (kept + 1, &messages.as_array().unwrap()[..kept]), "{name}");
            assert_eq!(rows[kept]["data"], expected, "{name}");
            assert_eq!(notices.load(Ordering::SeqCst), 0, "{name}");
        }
    }
}
