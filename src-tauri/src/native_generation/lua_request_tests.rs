use super::*;
use crate::native_services::{http::NativeHttp, lua_request};

fn setup_requests(provider: &loopback::Server, streaming: bool, privileged: bool, code: &str,
    resolve: impl Fn(&str) -> String + Send + Sync + 'static) -> Harness {
    let mut character = start_trigger(json!([{"type":"triggerlua","code":code}]));
    character["lowLevelAccess"] = json!(privileged);
    let harness = setup_character(&provider.origin, json!({"useStreaming":streaming}), None, character);
    lua_request::set_http(&harness.handle(), NativeHttp::resolving(resolve));
    harness
}

async fn other_request(harness: &Harness, url: Option<&str>) -> Value {
    let reply = bounded(lua_request::request(&harness.handle(), url.map(str::to_owned))).await;
    serde_json::from_str(&reply).unwrap()
}

async fn assert_remaining_attempts(harness: &Harness, remaining: usize) {
    for attempt in 1..=remaining {
        assert_eq!(other_request(harness, None).await, json!({"status":400,"data":"internal error"}), "attempt {attempt}");
    }
    assert_eq!(other_request(harness, None).await["status"], 429);
}

fn response(state: &Value, key: &str) -> Value {
    serde_json::from_str(state[key].as_str().unwrap_or_else(|| panic!("missing Lua response {key}"))).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lua_request_shares_six_attempts_across_start_output_and_a_script_outside_the_send() {
    let code = r#"
        local url = "https://example.invalid/info?q=1"
        onStart = async(function(id)
            local refused = request(id .. "-other", url):await()
            setChatVar(id, "wrong", tostring(refused))
            setChatVar(id, "missing", request(id):await())
            setChatVar(id, "scheme", request(id, "http://example.invalid"):await())
            setChatVar(id, "long", request(id, url .. string.rep("x", 121)):await())
            setChatVar(id, "start", request(id, url):await())
        end)
        listenEdit("editRequest", function(id, messages)
            local refused = request(id, url):await()
            messages[#messages].content = "Request listener " .. tostring(refused)
            return messages
        end)
        listenEdit("editOutput", function(id, text)
            local refused = request(id, url):await()
            return text .. " Output listener " .. tostring(refused)
        end)
        onOutput = async(function(id)
            setChatVar(id, "sixth", request(id, url):await())
            setChatVar(id, "seventh", request(id, url):await())
        end)
    "#;
    for streaming in [false, true] {
        let provider = serve("200 OK", &(reply(json!("Answer.")) + "\n"), false).await;
        let api = serve("422 Unprocessable Entity", "Rejected \"사과\".\n", false).await;
        let origin = api.origin.clone();
        let harness = setup_requests(&provider, streaming, true, code, move |url| {
            assert_eq!(url, "https://example.invalid/info?q=1");
            format!("{origin}/info?q=1")
        });
        let url = Some("https://example.invalid/info?q=1");
        assert_eq!(other_request(&harness, url).await, json!({"status":422,"data":"Rejected \"사과\".\n"}));
        assert_eq!(api.requests(), 1);
        let reservation = harness.reservation().await;
        let Reservation::Ticket { ticket, page_calls: false, .. } = reservation else { panic!("{reservation:?}"); };
        bounded(harness.execute(&ticket)).await;
        let status = harness.settled(&ticket).await;
        assert_eq!(status.phase, Phase::Completed, "{:?}", status.failure);
        assert_eq!((provider.requests(), api.requests()), (1, 3));
        let wire: Value = serde_json::from_slice(&provider.bodies()[0]).unwrap();
        assert_eq!(wire["stream"], streaming);
        assert_eq!(wire["messages"].as_array().unwrap().last().unwrap()["content"], "Request listener nil");
        assert_eq!(harness.messages().last().unwrap()["data"], "Answer. Output listener nil");
        let saved = harness.conversation();
        let state = &saved["scriptstate"];
        assert_eq!(state["$wrong"], "nil");
        assert_eq!(response(state, "$missing"), json!({"status":400,"data":"internal error"}));
        assert_eq!(response(state, "$scheme")["status"], 400);
        assert_eq!(response(state, "$long")["status"], 413);
        for key in ["$start", "$sixth"] {
            assert_eq!(response(state, key), json!({"status":422,"data":"Rejected \"사과\".\n"}), "{key}");
        }
        assert_eq!(response(state, "$seventh"), json!({"status":429,"data":"Too many requests. you can request 5 times per minute"}));
        assert_eq!(other_request(&harness, url).await, response(state, "$seventh"));
        assert_eq!(api.requests(), 3);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_preview_sends_the_requests_of_its_scripts_and_stores_nothing() {
    let provider = serve("200 OK", &reply(json!("Answer.")), false).await;
    let api = serve("200 OK", "looked up", false).await;
    let origin = api.origin.clone();
    let harness = setup_requests(&provider, false, true, r#"
        onStart = async(function(id)
            setChatVar(id, "found", json.decode(request(id, "https://example.invalid/info"):await()).data)
        end)
        listenEdit("editRequest", function(id, messages)
            messages[#messages].content = getChatVar(id, "found")
            return messages
        end)
    "#, move |_| origin.clone());
    let revision = harness.revision();
    let mut request = harness.reserve_request();
    request["kind"] = json!("prompt");
    let preview = bounded(commands::preview(harness.handle(), serde_json::from_value(request).unwrap())).await.unwrap();
    let commands::Preview::Prompt { prompt, .. } = preview else { panic!("not a prompt") };
    let prompt: Value = serde_json::from_str(prompt.get()).unwrap();
    assert_eq!(prompt.as_array().unwrap().last().unwrap()["content"], "looked up");
    assert_eq!((harness.revision(), provider.requests(), api.requests()), (revision, 0, 1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lua_request_without_low_level_access_returns_nil_and_leaves_all_attempts_available() {
    let provider = serve("200 OK", &reply(json!("Answer.")), false).await;
    let api = serve("200 OK", "unexpected", false).await;
    let origin = api.origin.clone();
    let harness = setup_requests(&provider, false, false, r#"
        onStart = async(function(id)
            local reply = request(id, "https://example.invalid/info"):await()
            setChatVar(id, "result", tostring(reply))
        end)
    "#, move |_| origin.clone());
    let ticket = harness.reserve().await;
    bounded(harness.execute(&ticket)).await;
    assert_eq!(harness.settled(&ticket).await.phase, Phase::Completed);
    assert_eq!(harness.conversation()["scriptstate"]["$result"], "nil");
    assert_eq!((provider.requests(), api.requests()), (1, 0));
    assert_remaining_attempts(&harness, 6).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lua_request_finishes_start_on_stop_but_closes_on_edit_or_output_stop() {
    for (entry, reason) in [("onStart", CancelReason::User), ("onStart", CancelReason::Edit), ("onOutput", CancelReason::User)] {
        let provider = serve("200 OK", &reply(json!("Answer.")), false).await;
        let api = serve("200 OK", "Released.", true).await;
        let origin = api.origin.clone();
        let code = format!(r#"
            {entry} = async(function(id)
                setChatVar(id, "prior", "Before.")
                local result = request(id, "https://example.invalid/info"):await()
                setChatVar(id, "after", result)
            end)
        "#);
        let harness = setup_requests(&provider, false, true, &code, move |_| origin.clone());
        let ticket = harness.reserve().await;
        let execute = spawn_execute(&harness, &ticket);
        api.requested(1).await;
        let output = entry == "onOutput";
        let finish = !output && reason == CancelReason::User;
        if output {
            assert_eq!(harness.messages().last().unwrap()["data"], "Answer.");
            assert_eq!(harness.conversation()["scriptstate"]["$prior"], "Before.");
        }
        commands::cancel(harness.handle(), ticket.clone(), reason).await.unwrap();
        if finish { api.release(); } else { api.closed_by_client(1).await; }
        bounded(execute).await.unwrap().unwrap();
        let status = harness.settled(&ticket).await;
        assert_eq!((status.phase, status.cancel_decision), (Phase::Cancelled, Some(reason)), "{entry}");
        assert_eq!(provider.requests(), usize::from(output));
        let saved = harness.conversation();
        let state = &saved["scriptstate"];
        if finish {
            assert_eq!(response(state, "$after"), json!({"status":200,"data":"Released."}));
        } else {
            assert!(state.get("$after").is_none());
        }
        if output {
            assert_eq!(status.output, RouteOutput::Committed);
            assert_eq!(harness.messages().last().unwrap()["data"], "Answer.");
            assert_eq!(state["$prior"], "Before.");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lua_request_closes_unawaited_http_when_the_handler_returns() {
    let provider = serve("200 OK", &reply(json!("Answer.")), true).await;
    let pending = serve("200 OK", "Ignored.", true).await;
    let awaited = serve("200 OK", "Done.", true).await;
    let (first, second) = (pending.origin.clone(), awaited.origin.clone());
    let harness = setup_requests(&provider, false, true, r#"
        onStart = async(function(id)
            request(id, "https://example.invalid/held")
            local result = request(id, "https://example.invalid/ready"):await()
            setChatVar(id, "result", result)
        end)
    "#, move |url| match url {
        "https://example.invalid/held" => first.clone(),
        "https://example.invalid/ready" => second.clone(),
        _ => panic!("unexpected Lua request"),
    });
    let ticket = harness.reserve().await;
    let execute = spawn_execute(&harness, &ticket);
    pending.requested(1).await;
    awaited.requested(1).await;
    assert_eq!(pending.dropped(), 0);
    awaited.release();
    provider.requested(1).await;
    pending.closed_by_client(1).await;
    provider.release();
    bounded(execute).await.unwrap().unwrap();
    assert_eq!(harness.settled(&ticket).await.phase, Phase::Completed);
    assert_eq!(response(&harness.conversation()["scriptstate"], "$result"), json!({"status":200,"data":"Done."}));
    assert_remaining_attempts(&harness, 4).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lua_request_adopts_output_scripts_added_after_dispatch_without_a_page() {
    use crate::persistent_store::{lww::UnitMutation, WorkingSetCommit};
    let provider = serve("200 OK", &reply(json!("Answer.")), true).await;
    let api = serve("200 OK", "Adopted.", false).await;
    let origin = api.origin.clone();
    let harness = setup_character(&provider.origin, json!({}), None, json!({"lowLevelAccess":true,"triggerscript":[]}));
    lua_request::set_http(&harness.handle(), NativeHttp::resolving(move |_| origin.clone()));
    let ticket = harness.reserve().await;
    let execute = spawn_execute(&harness, &ticket);
    provider.requested(1).await;
    let code = r#"
        listenEdit("editOutput", function(id, text)
            local refused = request(id, "https://example.invalid/info"):await()
            return text .. " Listener " .. tostring(refused)
        end)
        onOutput = async(function(id)
            local result = request(id, "https://example.invalid/info"):await()
            setChatVar(id, "result", result)
        end)
    "#;
    let revision = harness.revision();
    with_store_mut(harness.state(), |store| store.commit(&WorkingSetCommit {
        expected_revision: revision,
        unit_mutations: Some(vec![UnitMutation::Set {
            key: UnitKey::new(&["character", "character", "triggerscript"]).unwrap(),
            value: start_trigger(json!([{"type":"triggerlua","code":code}]))["triggerscript"].take(),
        }]), ..Default::default()
    })).unwrap();
    provider.release();
    bounded(execute).await.unwrap().unwrap();
    let status = harness.settled(&ticket).await;
    assert_eq!(status.phase, Phase::Completed, "{:?}", status.failure);
    assert_eq!((provider.requests(), api.requests()), (1, 1));
    assert_eq!(harness.messages().last().unwrap()["data"], "Answer. Listener nil");
    assert_eq!(response(&harness.conversation()["scriptstate"], "$result"), json!({"status":200,"data":"Adopted."}));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r2mem_sends_while_other_engines_hold_the_allowance() {
    use crate::native_script::lua_thread::memory::ReviewHeld;
    let code = r#"
        function onStart(id) setChatVar(id, "start", "ran") end
        listenEdit("editRequest", function(id, messages) messages[#messages].content = "Edited request" return messages end)
        listenEdit("editOutput", function(id, text) return text .. " Edited output" end)
        function onOutput(id) setChatVar(id, "output", "ran") end
    "#;
    for streaming in [false, true] {
        for (when, left) in [("never", 0u64), ("before", 0), ("before", 200_000), ("before", 330_000), ("before", 600_000), ("output", 0), ("output", 200_000), ("output", 330_000), ("output", 600_000)] {
            let provider = serve("200 OK", &(reply(json!("Paid answer.")) + "\n"), true).await;
            let harness = setup_requests(&provider, streaming, false, code, |_| unreachable!());
            let rows = harness.messages().len();
            let ticket = harness.reserve().await;
            let mut held = (when == "before").then(|| ReviewHeld::all_but(left));
            let execute = spawn_execute(&harness, &ticket);
            if when != "before" {
                provider.requested(1).await;
                if when == "output" { held = Some(ReviewHeld::all_but(left)); }
            }
            provider.release();
            let ended = bounded(execute).await;
            let status = harness.settled(&ticket).await;
            drop(held);
            let messages = harness.messages();
            let state = harness.conversation()["scriptstate"].clone();
            println!("R2 SEND streaming {streaming} held {when} left {left}: ended {} phase {:?} failure {:?} provider {} rows {rows} -> {} last {:?} start {} output {}", ended.is_ok(),
                status.phase, status.failure, provider.requests(), messages.len(), messages.last().unwrap()["data"], state["$start"], state["$output"]);
        }
    }
}

// The same moment with a host failure the base already knows, and with an ordinary script error.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r2mem_how_a_failure_at_output_ends_a_send() {
    use crate::native_script::lua_thread::memory::ReviewHeld;
    let edit = |body: &str| format!(r#"listenEdit("editOutput", function(id, text) {body} return text .. " Edited" end)"#);
    let output = |body: &str| format!(r#"function onOutput(id) {body} setChatVar(id, "output", "ran") end"#);
    for streaming in [false, true] {
        for (name, code, full) in [("no failure, edit", edit(""), false), ("panic, edit", edit("risunestTestPanic()"), false),
            ("script error, edit", edit("error('synthetic')"), false), ("top-level error, edit", format!("error('synthetic') {}", edit("")), false),
            ("no room, edit", edit(""), true), ("panic, onOutput", output("risunestTestPanic()"), false),
            ("top-level error, onOutput", format!("error('synthetic') {}", output("")), false), ("no room, onOutput", output(""), true)] {
            let provider = serve("200 OK", &(reply(json!("Paid answer.")) + "\n"), true).await;
            let harness = setup_requests(&provider, streaming, false, &code, |_| unreachable!());
            let rows = harness.messages().len();
            let ticket = harness.reserve().await;
            let execute = spawn_execute(&harness, &ticket);
            provider.requested(1).await;
            let held = full.then(|| ReviewHeld::all_but(0));
            provider.release();
            let ended = bounded(execute).await;
            let status = harness.settled(&ticket).await;
            drop(held);
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            let messages = harness.messages();
            println!("R2 END streaming {streaming} {name}: ended {} phase {:?} failure {:?} rows {rows} -> {} last {:?} holds {}", ended.is_ok(), status.phase,
                status.failure.as_ref().map(|failure| (&failure.category, &failure.field, &failure.stage)), messages.len(), messages.last().unwrap()["data"],
                serde_json::to_string(&status).unwrap().chars().take(900).collect::<String>());
        }
    }
}
