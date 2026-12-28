//! Regular expression keys of lorebook entries.

use super::*;
use super::super::{stopped_search, stuck_pattern};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_past_a_native_limit_matches_nothing_for_the_send() {
    use std::sync::atomic::Ordering;
    let nested = format!("/{}a{}/", "(?:".repeat(300), ")".repeat(300));
    let server = serve(vec![reply(r#""Reply.""#, None)]).await;
    let entry = |key: &str, content: &str| json!({"key":key,"content":content,"useRegex":true,"insertorder":100});
    let mut harness = output_harness(&server.origin, &json!({
        "root":{"loreBookDepth":10,"loreBookToken":1000},
        "character":{"loreSettings":{"recursiveScanning":false},"lowLevelAccess":true,
            "globalLore":[entry(&nested, "Nested entry."), entry(&format!("/{}/", stuck_pattern()), "Backtracking entry."), entry(&format!("{nested},/a!/"), "Kept entry.")],
            "triggerscript":[{"comment":"","type":"start","conditions":[],"effect":[{"type":"triggerlua","code":
                "onStart = async(function(id) setChatVar(id, 'active', json.encode(loadLoreBooks(id))) end)"}]}]},
        "messages":[{"role":"user","chatId":"first","data":format!("{}!", "a".repeat(3000))}]
    }));
    let notices = Arc::new(AtomicUsize::new(0));
    let seen = notices.clone();
    harness.host = harness.host.clone().with_regex_notice(Arc::new(move || { seen.fetch_add(1, Ordering::SeqCst); }));
    let ready = harness.ready().await;
    let execution = finish(harness.execute(ready)).await;
    assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
    let request = String::from_utf8(server.requests()[0].body.clone()).unwrap();
    let active = harness.conversation()["scriptstate"]["$active"].as_str().unwrap().to_owned();
    for text in [&request, &active] {
        assert!(text.contains("Kept entry.") && !text.contains("Nested entry.") && !text.contains("Backtracking entry."), "{text}");
    }
    assert_eq!(notices.load(Ordering::SeqCst), 1);
}

/// `loadLoreBooks` gives no notice, so the scan of the prompt does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_left_out_of_the_lorebook_of_a_script_is_told_by_the_send() {
    use std::sync::atomic::Ordering;
    let entry = |key: &str, content: &str| json!({"key":key,"content":content,"useRegex":true,"insertorder":100});
    let mut seen = Vec::new();
    // A page that another test loads in between empties the memory.
    for attempt in 0..3 {
        let pattern = format!("(?=a)a|#lore {attempt}");
        let server = serve(vec![reply(r#""Reply.""#, None)]).await;
        let mut harness = output_harness(&server.origin, &json!({
            "root":{"loreBookDepth":10,"loreBookToken":1000},
            "character":{"loreSettings":{"recursiveScanning":false},"lowLevelAccess":true,
                "globalLore":[entry(&format!("/{pattern}/"), "Stopped entry."), entry("/(?=b)b/", "Kept entry.")],
                "triggerscript":[{"comment":"","type":"start","conditions":[],"effect":[{"type":"triggerlua","code":
                    "onStart = async(function(id) setChatVar(id, 'active', json.encode(loadLoreBooks(id))) end)"}]}]},
            "messages":[{"role":"user","chatId":"first","data":"ab"}]
        }));
        let notices = Arc::new(AtomicUsize::new(0));
        let given = notices.clone();
        stopped_search::pattern(crate::render_display_regex::run_limits(None), &pattern, "", "ab", 0);
        harness.host = harness.host.clone().with_regex_notice(Arc::new(move || { given.fetch_add(1, Ordering::SeqCst); }));
        let ready = harness.ready().await;
        let execution = finish(harness.execute(ready)).await;
        assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
        let request = String::from_utf8(server.requests()[0].body.clone()).unwrap();
        let active = harness.conversation()["scriptstate"]["$active"].as_str().unwrap().to_owned();
        let lore = [&request, &active].map(|text| (text.contains("Stopped entry."), text.contains("Kept entry.")));
        let run = (lore, notices.load(Ordering::SeqCst));
        if run == ([(false, true); 2], 1) { return; }
        seen.push(run);
    }
    panic!("{seen:?}");
}
