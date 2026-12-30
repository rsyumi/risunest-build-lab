//! The same send over a chat that is in memory as a whole and over one that holds only its last message.
use super::*;
use super::reply_edits::{begin_reroll, case_harness, resends, tape};
use crate::native_generation::{inputs::SendMode, operation::FollowUp};
use futures::FutureExt;
use std::panic::AssertUnwindSafe;

/// Messages of the user and the character in turn. The user has the last one of an odd number.
fn chat(count: usize, change: impl FnOnce(&mut Vec<Value>)) -> Value {
    let mut rows = (0..count).map(|index| json!({"role":if index % 2 == 0 { "user" } else { "char" },"data":format!("Row {index}."),
        "chatId":format!("row-{index}"),"time":1_600_000_000_000_u64 + 61_000 * index as u64})).collect();
    change(&mut rows);
    json!(rows)
}

/// `sees` are texts that the request or the library of the complete read holds.
fn case(id: &str, messages: Value, fields: Value, sees: &[&str]) -> Value {
    let mut case = json!({"id":id,"messages":messages,"replies":[{"content":"Synthetic reply."}],"sees":sees});
    case.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
    case
}

/// Names what a run draws anew by its first appearance: the IDs it made, and the times around now.
fn settle(value: &mut Value, made: &mut Vec<String>) {
    match value {
        Value::Object(fields) => {
            fields.shift_remove("stageTiming");
            fields.values_mut().for_each(|value| settle(value, made));
        }
        Value::Array(values) => values.iter_mut().for_each(|value| settle(value, made)),
        Value::Number(number) => if number.as_u64().is_some_and(|time| time.abs_diff(now_millis()) < 86_400_000) { *value = json!("now"); },
        Value::String(text) => {
            let mut at = 0;
            while at + 36 <= text.len() {
                let Some(id) = text.get(at..at + 36).filter(|id| uuid::Uuid::try_parse(id).is_ok()).map(str::to_owned) else { at += 1; continue };
                let place = made.iter().position(|known| *known == id).unwrap_or_else(|| { made.push(id); made.len() - 1 });
                let name = format!("made-{place}");
                text.replace_range(at..at + 36, &name);
                at += name.len();
            }
        }
        _ => {}
    }
}

/// Everything that the provider, the library and the user get from a send and the sends that follow it.
async fn send(case: &Value, paged: bool) -> Value {
    let case = &if case["reroll"] == true { begin_reroll(case) } else { case.clone() };
    let server = serve(tape(case)).await;
    let mut harness = case_harness(&server.origin, case);
    harness.intent.host.as_mut().unwrap().cbs = Some(page_cbs());
    if paged { harness.page_history(); }
    let shown = Arc::new(Mutex::new(Vec::new()));
    let show = |kind: &'static str| { let shown = shown.clone(); move |text: String| shown.lock().unwrap().push(format!("{kind}: {text}")) };
    let (progress, request, output, trigger) = (show("progress"), show("request listener"), show("output listener"), show("output trigger"));
    harness.host = harness.host.clone().with_hypa_progress(Arc::new(move |update| progress(match update {
        Some(owner::HypaProgress::Stored(_)) => "stored".into(),
        update => format!("{update:?}"),
    }))).with_listener_notices(Arc::new(move |notice| request(format!("{notice:?}"))), Arc::new(move |notice| output(format!("{notice:?}"))),
        Arc::new(move |notice| trigger(format!("{notice:?}"))));
    let readers = harness.store.active_revision_readers();
    let (mut ended, mut parent) = (Vec::new(), None::<Ticket>);
    while ended.len() < 8 {
        harness.intent.target.expected_revision = harness.store.revision().unwrap();
        let ticket = match service::reserve_ollama_with_route(&mut harness.store, &harness.intent, parent.as_ref()) {
            Ok((ticket, ..)) => ticket,
            Err(error) => { ended.push(format!("refused: {error:?}")); break; }
        };
        harness.store.generation_bind_reroll(&ticket, "live").unwrap();
        let records: Value = serde_json::from_str(&journal(&harness.store)).unwrap();
        assert_eq!(records["journal"]["records"][ticket.sequence.0.to_string()]["preparation"]["luaHistory"] == true, paged, "the way the chat is read");
        let mut ready = match prepared(harness.preparing(&ticket)).await {
            Ok(ReadyPreparation::Ready(ready)) => ready,
            Ok(ReadyPreparation::Failed { error, status }) => { ended.push(format!("{:?}: {error:?}", status.phase)); break; }
            other => { ended.push(format!("not prepared: {other:?}")); break; }
        };
        if harness.store.read_root(None).unwrap().value["genTime"] == 2 {
            ready.set_openai_direct_test_url(format!("{}/v1/chat/completions", server.origin));
        }
        let execution = finish(harness.execute(ready)).await;
        let evidence = harness.evidence(&ticket);
        ended.push(format!("{:?} {:?} {:?} {:?} {:?}", evidence.status.phase, evidence.output, evidence.status.follow_up, evidence.failure,
            execution.diagnostic));
        if let Some(FollowUp::Continue { used_continue_tokens, .. }) = evidence.status.follow_up {
            harness.intent.mode = SendMode::Continue { used_continue_tokens };
            parent = Some(ticket);
        } else if resends(&harness, &ticket) { parent = None; } else { break; }
    }
    assert_eq!(harness.store.active_revision_readers(), readers, "a reader stays open after the send");
    let store = PersistentStore::open(harness.directory.path()).unwrap();
    let mut seen = json!({
        "ended":ended,
        "chat":store.read_conversation("character", "conversation", None).unwrap().unwrap().value,
        "character":store.read_character("character", None).unwrap().unwrap().value,
        "root":store.read_root(None).unwrap().value,
        "requests":server.requests().iter().map(|request| json!([request.path, String::from_utf8(request.body.clone()).unwrap()])).collect::<Vec<_>>(),
        "shown":*shown.lock().unwrap(),
    });
    // The library names the port of this run's provider.
    seen["root"].as_object_mut().unwrap().shift_remove("ollamaURL");
    settle(&mut seen, &mut Vec::new());
    seen
}

fn differences(path: &str, complete: &Value, paged: &Value, found: &mut Vec<String>) {
    match (complete, paged) {
        (Value::Object(one), Value::Object(other)) => for key in one.keys().chain(other.keys().filter(|key| !one.contains_key(*key))) {
            match (one.get(key), other.get(key)) {
                (Some(one), Some(other)) => differences(&format!("{path}/{key}"), one, other, found),
                (one, other) => found.push(format!("{path}/{key}: {one:?} / {other:?}")),
            }
        },
        (Value::Array(one), Value::Array(other)) => {
            if one.len() != other.len() { found.push(format!("{path}: {} / {} entries, {complete} / {paged}", one.len(), other.len())); return; }
            for (index, (one, other)) in one.iter().zip(other).enumerate() { differences(&format!("{path}/{index}"), one, other, found); }
        }
        (Value::String(one), Value::String(other)) if one != other => {
            let at = one.chars().zip(other.chars()).take_while(|(one, other)| one == other).count();
            let part = |text: &str| text.chars().skip(at.saturating_sub(40)).take(240).collect::<String>();
            found.push(format!("{path} at {at}: {:?} / {:?}", part(one), part(other)));
        }
        _ => if complete != paged { found.push(format!("{path}: {complete} / {paged}")); },
    }
}

/// Runs each case both ways and names every difference of the table at once, the complete read first.
async fn compare(cases: Vec<Value>) {
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let mut failed = Vec::new();
    for case in &cases {
        let id = case["id"].as_str().unwrap();
        let ran = AssertUnwindSafe(async {
            let complete = send(case, false).await;
            println!("{id}: {}", complete["ended"]);
            let ends = case["ends"].as_str().unwrap_or("Completed");
            assert!(complete["ended"].as_array().unwrap().last().is_some_and(|end| end.as_str().unwrap().starts_with(ends)), "the complete read does not end {ends}");
            let text = complete.to_string();
            for sees in case["sees"].as_array().unwrap() { assert!(text.contains(sees.as_str().unwrap()), "the complete read lacks {sees}: {complete:#}"); }
            let mut found = Vec::new();
            differences("", &complete, &send(case, true).await, &mut found);
            found
        }).catch_unwind().await;
        let found = ran.unwrap_or_else(|panic| vec![panic.downcast_ref::<String>().cloned()
            .or_else(|| panic.downcast_ref::<&str>().map(|text| (*text).to_owned())).unwrap_or_default()]);
        if !found.is_empty() { failed.push(format!("{id}:\n    {}", found.join("\n    "))); }
    }
    assert!(failed.is_empty(), "{} of {} cases differ\n{}", failed.len(), cases.len(), failed.join("\n"));
}

fn streamed(parts: &[&str]) -> Value { json!([{"stream":parts}]) }

#[tokio::test]
async fn each_way_to_send_is_the_same_from_pages() {
    let short = json!({"maxContext":400});
    let unfinished = json!([{"content":"Unfinished reply"},{"content":" and its end."}]);
    let unfinished_stream = json!([{"stream":["Unfinished"," reply"]},{"stream":[" and"," its end."]}]);
    let automatic = json!({"autoContinueChat":true});
    compare(vec![
        case("plain", chat(41, |_| {}), json!({}), &["Row 0.", "Row 40.", "Synthetic reply."]),
        case("one message", chat(1, |_| {}), json!({}), &["Row 0."]),
        case("no message", json!([]), json!({}), &["Synthetic greeting."]),
        case("streamed", chat(41, |_| {}), json!({"replies":streamed(&["Synthetic ", "reply."])}), &["Row 0.", "Synthetic reply."]),
        case("short context", chat(41, |_| {}), json!({"preset":short}), &["Row 40."]),
        case("no answer", chat(41, |_| {}), json!({"replies":[{"multiline":[]}],"ends":"Failed"}), &["Row 40."]),
        case("choices", chat(41, |_| {}), json!({"replies":[{"multiline":["First answer.","Second answer."]}]}), &["First answer.", "Second answer."]),
        case("continue", chat(40, |_| {}), json!({"continue":true}), &["Row 39.Synthetic reply."]),
        case("continue, streamed", chat(40, |_| {}), json!({"continue":true,"replies":streamed(&[" More", " text."])}), &["Row 39. More text."]),
        case("continue, short context", chat(40, |_| {}), json!({"continue":true,"preset":short}), &["Row 39.Synthetic reply."]),
        case("reroll", chat(42, |_| {}), json!({"reroll":true}), &["Row 41.", "Synthetic reply."]),
        case("reroll, streamed", chat(42, |_| {}), json!({"reroll":true,"replies":streamed(&["Synthetic ", "reply."])}), &["Row 41.", "Synthetic reply."]),
        case("reroll with choices", chat(42, |_| {}), json!({"reroll":true,"replies":[{"multiline":["First answer.","Second answer."]}]}), &["Second answer."]),
        case("automatic continue", chat(41, |_| {}), json!({"root":automatic,"replies":unfinished}), &["Unfinished reply and its end."]),
        case("automatic continue, streamed", chat(41, |_| {}), json!({"root":automatic,"replies":unfinished_stream}), &["Unfinished reply and its end."]),
        case("reroll with automatic continue", chat(42, |_| {}), json!({"reroll":true,"root":automatic,"replies":unfinished}), &["Unfinished reply and its end."]),
        case("continue with automatic continue", chat(40, |rows| rows[39]["data"] = json!("Begun")), json!({"continue":true,"root":automatic,
            "replies":[{"content":" and not ended"},{"content":" and ended."}]}), &["Begun and not ended and ended."]),
    ]).await;
}

/// Texts of the preset, the card, the chat and its messages that read or write by CBS.
#[tokio::test]
async fn macros_over_old_messages_are_the_same_from_pages() {
    let main = |text: &str| json!({"preset":{"mainPrompt":text}});
    let rule = |from: &str, to: &str| json!([{"comment":"","type":"editprocess","in":from,"out":to}]);
    let says = |index: usize, text: &'static str| move |rows: &mut Vec<Value>| rows[index]["data"] = json!(text);
    let both = |old: (usize, &'static str), new: (usize, &'static str)| move |rows: &mut Vec<Value>| for (index, text) in [old, new] { rows[index]["data"] = json!(text); };
    let short = json!({"maxContext":400});
    let calm = "{{setvar::mood::calm}}Row old.";
    let asks = "The mood is {{getvar::mood}}.";
    compare(vec![
        case("first message", chat(41, |_| {}), main("Main {{previous_chat_log::0}}"), &["Main Row 0."]),
        case("first message in the card and the chat", chat(41, |_| {}), json!({"character":{"desc":"Card {{previous_chat_log::1}}","firstMessage":"Greets {{previous_chat_log::2}}"},
            "conversation":{"note":"Notes {{previous_chat_log::3}}"}}), &["Card Row 1.", "Greets Row 2.", "Notes Row 3."]),
        case("outside the chat", chat(41, |_| {}), main("Main {{previous_chat_log::41}}|{{previous_chat_log::-1}}|{{previous_chat_log::x}}"), &["Out of range"]),
        case("positions", chat(41, |_| {}), main("Main {{lastmessageid}}|{{lastmessage}}|{{chat_index}}|{{isfirstmsg}}|{{firstmsgindex}}|{{role}}"), &["Main 40|Row 40."]),
        case("positions of messages", chat(41, |rows| for index in [0, 1, 2, 20, 39, 40] { rows[index]["data"] = json!("At {{chat_index}} {{role}} {{isfirstmsg}} {{lastmessageid}}"); }),
            json!({}), &["At 20 user 0 40"]),
        case("lists", chat(13, |_| {}), json!({"preset":{"mainPrompt":"Main {{history}}","globalNote":"Roles {{history::role}}"},"character":{"desc":"Card {{userhistory}}"},
            "conversation":{"note":"Notes {{charhistory}}"}}), &["Row 0."]),
        case("lists of more messages than calls", chat(41, |_| {}), main("Main {{userhistory}}"), &["Main"]),
        case("last message of a role far back", chat(41, |rows| for row in &mut rows[2..] { row["role"] = json!("user"); }),
            main("Main {{previouscharchat}}|{{lastcharmessage}}|{{previoususerchat}}|{{lastusermessage}}"), &["Main Row 1."]),
        case("no message of a role", chat(41, |rows| for row in rows { row["role"] = json!("user"); }),
            main("Main {{previouscharchat}}|{{lastcharmessage}}"), &["Main Synthetic greeting."]),
        case("last messages of a role inside messages", chat(41, both((5, "Before me {{previouscharchat}}|{{previoususerchat}}"), (40, "Before me {{previouscharchat}}|{{previoususerchat}}"))),
            json!({}), &["Before me"]),
        case("times", chat(41, both((3, "Then {{message_time}} {{message_date}}"), (40, "Now {{message_idle_duration}}"))), main("Main {{message_unixtime_array}}"), &["1600000000000"]),
        case("variable of an old message", chat(41, both((1, calm), (38, asks))), json!({}), &["The mood is calm."]),
        case("variable of an old message out of the context", chat(41, both((1, calm), (38, asks))), json!({"preset":short}), &["The mood is calm."]),
        case("variable of a disabled message", chat(41, |rows| { both((1, calm), (38, asks))(rows); rows[1]["disabled"] = json!(true); }), json!({}), &["The mood is"]),
        case("variable of a message before a reset", chat(41, |rows| { both((1, calm), (38, asks))(rows); rows[10]["disabled"] = json!("allBefore"); }), json!({}), &["The mood is"]),
        case("variable of the greeting", chat(41, says(0, asks)), json!({"character":{"firstMessage":"{{setvar::mood::calm}}Greets."}}), &["The mood is calm."]),
        case("every message counts", chat(41, |rows| {
            for row in &mut *rows { row["data"] = json!("{{addvar::count::1}}Row."); }
            rows[40]["data"] = json!("Count {{getvar::count}}.");
        }), json!({"preset":short}), &["Count 40."]),
        case("variable of an old message, continued", chat(40, both((1, calm), (38, asks))), json!({"continue":true,"preset":short}), &["The mood is calm."]),
        case("variable of an old message, rerolled", chat(42, both((1, calm), (38, asks))), json!({"reroll":true,"preset":short}), &["The mood is calm."]),
        case("variable of an old message, streamed", chat(41, both((1, calm), (38, asks))), json!({"preset":short,"replies":streamed(&["Synthetic ", "reply."])}), &["The mood is calm."]),
        case("old message that reads an older one", chat(41, both((5, "Reads {{previous_chat_log::0}}"), (39, "Reads {{previous_chat_log::5}}"))), json!({"preset":short}), &["Reads "]),
        case("identity", chat(41, |rows| for index in [0, 7, 39] { rows[index]["data"] = json!("<char> and {{user}}, <bot> and <user>."); }), json!({}), &["Synthetic character and Synthetic user"]),
        case("draws by place", chat(41, |rows| for index in [0, 7, 39] { rows[index]["data"] = json!("{{pick::a::b::c::d}} {{rollp::3d6}}"); }), json!({}), &[]),
        case("condition over the first message", chat(41, says(40, "{{#if {{equal::{{previous_chat_log::0}}::Row 0.}}}}It began.{{/if}}")), json!({}), &["It began."]),
        case("rule with places", chat(41, |_| {}), json!({"character":{"customscript":rule("Row (\\d+)", "Row $1 at {{chat_index}} by {{role}}")}}), &["Row 0 at 0 by user"]),
        case("rule that writes", chat(41, says(40, "Count {{getvar::seen}}.")), json!({"preset":short,"character":{"customscript":rule("Row", "{{addvar::seen::1}}Row")}}), &["$seen"]),
        case("rule that reads an old message", chat(41, |_| {}), json!({"character":{"customscript":rule("Row 40", "After {{previous_chat_log::0}}")}}), &["After Row 0."]),
    ]).await;
}

/// Messages that are left out, that lack an ID or share one, or that hold more than text.
#[tokio::test]
async fn unusual_old_messages_are_the_same_from_pages() {
    let set = |field: &'static str, places: &'static [usize], value: Value| move |rows: &mut Vec<Value>| for index in places { rows[*index][field] = value.clone(); };
    let lacks = |places: &'static [usize]| move |rows: &mut Vec<Value>| for index in places { rows[*index].as_object_mut().unwrap().shift_remove("chatId"); };
    let marker = json!("{{lastmessageid}}|{{previous_chat_log::0}}");
    let main = json!({"preset":{"mainPrompt":"Main {{lastmessageid}}|{{previous_chat_log::0}}"}});
    let keeps = |depth: i64| json!({"preset":{"promptSettings":{"maxThoughtTagDepth":depth}}});
    let thinks = |rows: &mut Vec<Value>| for index in [1, 3, 37, 39] { rows[index]["data"] = json!(format!("<Thoughts>Hidden {index}.</Thoughts>Said {index}.")); };
    compare(vec![
        case("disabled", chat(41, set("disabled", &[0, 5, 38], json!(true))), main.clone(), &["Main 40|Row 0.", "Row 39."]),
        case("disabled before the last", chat(41, set("disabled", &[37, 38, 39], json!(true))), main.clone(), &["Row 36."]),
        case("last disabled", chat(41, set("disabled", &[40], json!(true))), main.clone(), &["Row 39."]),
        case("all disabled", chat(41, |rows| for row in rows { row["disabled"] = json!(true); }), main.clone(), &["Main 40|Row 0."]),
        case("other values of disabled", chat(41, |rows| for (index, value) in [json!(false), json!(null), json!(""), json!("yes"), json!(1)].into_iter().enumerate() {
            rows[index]["disabled"] = value; }), json!({}), &["Row 40."]),
        case("reset", chat(41, set("disabled", &[10], json!("allBefore"))), main.clone(), &["Main 40|Row 0.", "Row 11."]),
        case("two resets", chat(41, set("disabled", &[10, 30], json!("allBefore"))), main.clone(), &["Row 31."]),
        case("reset at the start", chat(41, set("disabled", &[0], json!("allBefore"))), main.clone(), &["Row 1."]),
        case("reset before the last", chat(41, set("disabled", &[39], json!("allBefore"))), main.clone(), &["Row 40."]),
        case("reset at the last", chat(41, set("disabled", &[40], json!("allBefore"))), main.clone(), &["Main 40|Row 0."]),
        case("without IDs", chat(41, lacks(&[0, 5, 39])), main.clone(), &["made-2"]),
        case("last without an ID", chat(41, lacks(&[40])), main.clone(), &["made-0"]),
        case("none has an ID", chat(13, lacks(&[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12])), main.clone(), &["made-12"]),
        case("empty and null IDs", chat(41, |rows| { set("chatId", &[0, 7], json!(null))(rows); set("chatId", &[5, 40], json!(""))(rows); }), main.clone(), &["Row 40."]),
        case("without IDs, disabled and before a reset", chat(41, |rows| { lacks(&[0, 5, 39])(rows); set("disabled", &[5], json!(true))(rows); set("disabled", &[20], json!("allBefore"))(rows); }),
            main.clone(), &["Row 40."]),
        case("without IDs, continued", chat(40, lacks(&[0, 5, 39])), json!({"continue":true}), &["Row 39.Synthetic reply."]),
        case("without IDs, rerolled", chat(42, lacks(&[0, 5, 39])), json!({"reroll":true}), &["Synthetic reply."]),
        case("a list of messages without IDs", chat(13, lacks(&[0, 5])), json!({"preset":{"mainPrompt":"Main {{history}}"}}), &["Row 0."]),
        case("doubled IDs", chat(41, set("chatId", &[3, 4, 30], json!("twice"))), main.clone(), &["Row 30."]),
        case("the last shares its ID", chat(41, set("chatId", &[3, 40], json!("twice"))), main.clone(), &["Row 40."]),
        case("the last shares its ID, continued", chat(40, set("chatId", &[3, 39], json!("twice"))), json!({"continue":true}), &["Row 39.Synthetic reply."]),
        case("IDs that are no text", chat(41, |rows| for (index, id) in [json!(7), json!(true), json!({"a":1}), json!([1])].into_iter().enumerate() { rows[index]["chatId"] = id; }),
            main.clone(), &["Row 40."]),
        case("the last ID is no text", chat(41, set("chatId", &[40], json!(7))), main.clone(), &["Row 40."]),
        case("texts that are no text", chat(41, |rows| for (index, text) in [json!(7), json!(null), json!({"a":1}), json!([1])].into_iter().enumerate() { rows[index]["data"] = text; }),
            json!({"preset":{"mainPrompt":"Main {{previous_chat_log::0}}"}}), &["Row 40."]),
        case("roles that are none", chat(41, |rows| { set("role", &[2], json!("system"))(rows); set("role", &[4], json!(null))(rows); }), json!({}), &["Row 40."]),
        case("inlays", chat(41, set("data", &[1, 2, 39], json!("Look {{inlay::photo}} and {{inlayed::other}}."))), json!({}), &["Look"]),
        case("thoughts", chat(41, thinks), json!({}), &["Said 1.", "Hidden 1."]),
        case("thoughts near the end", chat(41, thinks), keeps(5), &["Said 1."]),
        case("no thoughts", chat(41, thinks), keeps(0), &["Said 1."]),
        case("names and comments", chat(41, |rows| { set("name", &[2, 38], json!("Guest"))(rows); set("isComment", &[5, 39], json!(true))(rows); set("saying", &[7], json!("somebody"))(rows); }),
            json!({"preset":{"promptSettings":{"sendName":true}}}), &["Row 40."]),
        case("a macro in each unusual message", chat(41, |rows| {
            set("data", &[0, 5, 9, 10, 40], marker.clone())(rows);
            lacks(&[0])(rows);
            set("disabled", &[5], json!(true))(rows);
            set("disabled", &[9], json!("allBefore"))(rows);
        }), json!({}), &["40|"]),
    ]).await;
}
