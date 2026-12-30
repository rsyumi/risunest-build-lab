//! Throwaway review checks: a script that reads rows on demand against the same script over the whole conversation.

use super::*;

/// An unused writer keeps the script on the whole conversation, which is what every press read before.
const WHOLE: &str = "\nlocal function never(id) setChat(id, 0, 'never') end";

fn root(messages: Value, character: &Value, code: &str, kind: &str) -> Value {
    let oracle = Oracle::read();
    let mut root = oracle.database(&oracle.expected["cases"][0]["result"]);
    root["enabledModules"] = json!([]);
    root["characters"][0]["chats"][0]["message"] = messages;
    for (key, value) in character.as_object().into_iter().flatten() { root["characters"][0][key] = value.clone(); }
    root["characters"][0]["triggerscript"] = json!([{ "comment": "act", "type": kind, "conditions": [], "effect": [{ "type": "triggerlua", "code": code }] }]);
    root
}

struct Seen { outcome: Value, state: Value, rows: Value, events: Vec<Value>, readers: usize }

async fn run(messages: &Value, character: &Value, code: &str, action: &Action, set: impl FnOnce(&mut Page)) -> Seen {
    let kind = if matches!(action, Action::Input { .. }) { "input" } else if matches!(action, Action::Trigger { .. }) { "manual" } else { "start" };
    let (_directory, store) = stored_database(root(messages.clone(), character, code, kind));
    let mut page = Page::new(&store);
    set(&mut page);
    let reply = page.press(action, host()).await;
    for _ in 0..200 {
        if lock(&store).review_readers() == 0 { break; }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let store = lock(&store);
    let seen = seen(&store);
    let events = page.events.lock().unwrap().clone();
    let ending = match &reply {
        InteractionReply::Done { end } | InteractionReply::Committed { end: Some(end), .. } => outcome(end),
        reply => json!(format!("{reply:?}")),
    };
    Seen { outcome: ending, state: seen["scriptstate"].clone(), rows: conversation(&store)["message"].clone(), events, readers: store.review_readers() }
}

async fn both(messages: &Value, character: &Value, code: &str, action: &Action, set: impl Fn(&mut Page)) -> (Seen, Seen) {
    (run(messages, character, code, action, &set).await, run(messages, character, &format!("{code}{WHOLE}"), action, &set).await)
}

fn actions() -> [Action; 4] {
    [Action::Button { data: "go".into() }, Action::Form { data: "go".into(), meta: "{}".into() },
        Action::Trigger { name: "act".into(), id: None }, Action::Input { text: "go".into() }]
}

fn handler(body: &str) -> String {
    format!("act = async(function(id) {body} end) onButtonClick = act onFormSubmit = act onInput = act")
}

fn talk(count: usize) -> Value {
    json!((0..count).map(|at| json!({ "role": if at % 2 == 0 { "user" } else { "char" }, "chatId": format!("m{at}"), "data": format!("row {at}"),
        "time": 1_700_000_000_000_u64 + at as u64 * 60_000 })).collect::<Vec<_>>())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn review_a_lore_with_message_cbs() {
    let _documents = DOCUMENTS.read().await;
    let mut wrong = Vec::new();
    for cbs in ["{{lastcharmessage}}", "{{lastusermessage}}", "{{previous_char_chat}}", "{{previous_user_chat}}", "{{previous_chat_log::0}}", "{{previous_chat_log::2}}",
        "{{lastmessage}}", "{{lastmessageid}}", "{{chat_index}}", "{{user_history}}", "{{char_history}}", "{{history::char}}", "{{history::user}}",
        "{{messageunixtimearray}}", "{{message_idle_duration}}", "{{first_msg_index}}", "{{isfirstmsg}}", "{{message_time}}", "{{role}}"] {
        let character = json!({ "firstMessage": "Greeting", "globalLore": [{ "key": "", "secondkey": "", "comment": "memo", "content": cbs, "mode": "normal", "insertorder": 100, "alwaysActive": false, "selective": false }] });
        let code = handler("setChatVar(id, 'result', '[' .. getLoreBooks(id, 'memo')[1].content .. ']')");
        for action in actions() {
            let (part, whole) = both(&talk(5), &character, &code, &action, |_| {}).await;
            assert_eq!((&part.outcome, &whole.outcome), (&json!("ran"), &json!("ran")), "{cbs} {action:?}");
            if part.state["$result"] != whole.state["$result"] { wrong.push((cbs, format!("{action:?}"), part.state["$result"].clone(), whole.state["$result"].clone())); }
        }
    }
    for (cbs, action, part, whole) in &wrong { println!("REVIEW lore {cbs} {action}: in parts {part} whole {whole}"); }
    assert!(wrong.is_empty(), "{} answers differ", wrong.len());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn review_b_reads_match_the_whole_conversation() {
    let _documents = DOCUMENTS.read().await;
    let body = "local out = {}
        local function add(name, f, ...) local r = {pcall(f, ...)} if not r[1] then r[2] = 'error ' .. tostring(r[2]) end out[#out + 1] = name .. '=' .. json.encode({ value = r[2] }) end
        local n = getChatLength(id)
        add('length', getChatLength, id)
        for _, at in ipairs({-n-2, -n-1, -n, 1-n, -2, -1, 0, 1, 2, 30, 31, 32, 33, 63, 64, 65, n-3, n-2, n-1, n, n+1, 0.5, -0.5, 1e18, -1e18, 1/0, -1/0, 0/0}) do
            local tag = tostring(at)
            add('chat ' .. tag, getChat, id, at) add('data ' .. tag, getChatData, id, at) add('role ' .. tag, getChatRole, id, at)
            if at == at and at < 200 then add('recent ' .. tag, getRecentChats, id, at) end
        end
        for _, at in ipairs({'0', '-1', 'x', true}) do add('text ' .. tostring(at), getChatData, id, at) add('chat ' .. tostring(at), getChat, id, at) end
        add('nil', getChatData, id) add('nilchat', getChat, id) add('nilrecent', getRecentChats, id)
        add('full', getFullChat, id) add('char', getCharacterLastMessage, id) add('user', getUserLastMessage, id) add('first', getCharacterFirstMessage, id)
        setChatVar(id, 'result', table.concat(out, '\\n'))";
    let odd = |mut rows: Value| {
        let list = rows.as_array_mut().unwrap();
        let last = list.len();
        for (at, row) in list.iter_mut().enumerate() {
            match at % 7 {
                0 => { row["disabled"] = json!(true); }
                1 => { row["saying"] = json!("other"); row["name"] = json!("Speaker"); }
                2 => { row["generationInfo"] = json!({ "model": "m", "inputTokens": 3 }); row["swipes"] = json!(["a", "b"]); }
                3 => { row.as_object_mut().unwrap().remove("time"); }
                4 => { row["data"] = json!("{{char}} \u{1F600}\u{1}\"\\\n {{getvar::x}}"); }
                5 => { row["isComment"] = json!(true); row["disabled"] = json!("allBefore"); }
                _ => { row["extra"] = json!({ "nested": [1, null, 2.5] }); }
            }
            if at + 2 == last { row["role"] = json!("user"); }
        }
        rows
    };
    let only = |role: &str, count: usize| { let mut rows = talk(count); for row in rows.as_array_mut().unwrap() { row["role"] = json!(role); } rows };
    let mut wrong = 0;
    for (name, rows) in [2, 3, 31, 32, 33, 34, 64, 65, 66, 97].into_iter().flat_map(|count| [(format!("plain {count}"), talk(count)), (format!("odd {count}"), odd(talk(count)))])
        .chain([("users".to_owned(), only("user", 40)), ("chars".to_owned(), only("char", 40))]) {
        for action in if rows.as_array().unwrap().len() < 40 { actions().to_vec() } else { vec![actions()[0].clone()] } {
            let (part, whole) = both(&rows, &json!({ "firstMessage": "Greeting" }), &handler(body), &action, |_| {}).await;
            assert_eq!((&part.outcome, &whole.outcome), (&json!("ran"), &json!("ran")), "{name} {action:?}");
            let (Some(a), Some(b)) = (part.state["$result"].as_str(), whole.state["$result"].as_str()) else { panic!("{name}: no result") };
            assert!(a.len() > 1000);
            // `json.encode` writes the keys of a table in any order.
            let value = |line: &str| line.split_once('=').map(|(name, text)| (name.to_owned(), serde_json::from_str::<Value>(text).unwrap()));
            for (a, b) in a.lines().zip(b.lines()).filter(|(a, b)| a != b && value(a) != value(b)).take(4) {
                wrong += 1;
                println!("REVIEW read {name} {action:?}\n  parts {}\n  whole {}", a.chars().take(300).collect::<String>(), b.chars().take(300).collect::<String>());
            }
            if a.lines().count() != b.lines().count() { wrong += 1; println!("REVIEW read {name}: line counts differ"); }
            assert_eq!(part.rows, whole.rows, "{name}");
        }
    }
    assert_eq!(wrong, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn review_c_failures_store_the_same() {
    let _documents = DOCUMENTS.read().await;
    let mut wrong = 0;
    for (name, body, during) in [
        ("error", "setChatVar(id, 'a', getChatData(id, 0)) error('boom')", None),
        ("error after a dialog", "setChatVar(id, 'a', getChatData(id, 0)) alertInput(id, 'x'):await() setChatVar(id, 'b', '2') error('boom')", None),
        ("stop in a dialog", "setChatVar(id, 'a', getChatData(id, 0)) alertInput(id, 'x'):await() setChatVar(id, 'b', '2')", Some(json!("stop"))),
        ("append", "local first = getChatData(id, 0) alertInput(id, 'x'):await() setChatVar(id, 'a', first .. '|' .. getChatData(id, -1) .. '|' .. getChatData(id, 0) .. '|' .. tostring(#getFullChat(id)))", Some(json!("append"))),
        ("insert", "local first = getChatData(id, 0) alertInput(id, 'x'):await() setChatVar(id, 'a', first .. '|' .. getChatData(id, -1) .. '|' .. getChatData(id, 0) .. '|' .. tostring(#getFullChat(id)))", Some(json!("insert-before"))),
        ("edit older", "local first = getChatData(id, 0) alertInput(id, 'x'):await() setChatVar(id, 'a', first .. '|' .. getChatData(id, -1) .. '|' .. getChatData(id, 0))", Some(json!("edit-other"))),
        ("edit last", "local first = getChatData(id, 0) alertInput(id, 'x'):await() setChatVar(id, 'a', first .. '|' .. getChatData(id, -1) .. '|' .. getChatData(id, 1))", Some(json!("edit-same"))),
        ("remove last", "local first = getChatData(id, 0) alertInput(id, 'x'):await() setChatVar(id, 'a', first .. '|' .. getChatData(id, -1) .. '|' .. getChatData(id, 0) .. '|' .. tostring(getChatLength(id)))", Some(json!("remove-edited"))),
        ("variable", "local first = getChatVar(id, 'shared') alertInput(id, 'x'):await() setChatVar(id, 'a', tostring(first) .. '|' .. getChatVar(id, 'shared') .. '|' .. getChatData(id, 0))", Some(json!("variable"))),
        ("note and globals", "setChatVar(id, 'a', getAuthorsNote(id) .. '|' .. tostring(getGlobalVar(id, 'x')) .. getChatData(id, 0)) setState(id, 'st', { a = 1 })", None),
        ("stop", "setChatVar(id, 'a', getChatData(id, 0)) stopChat(id) setChatVar(id, 'b', '1')", None),
    ] {
        for action in actions() {
            for count in [2, 40] {
                let (part, whole) = both(&talk(count), &json!({}), &handler(body), &action, |page| {
                    *page.during.lock().unwrap() = during.clone();
                    page.answers.lock().unwrap().push_back("yes".to_owned());
                }).await;
                println!("REVIEW case {name} {action:?} {count}: {} {} readers {}", part.outcome, part.state, part.readers);
                if (&part.outcome, &part.state, &part.rows) != (&whole.outcome, &whole.state, &whole.rows) || part.readers != 0 {
                    wrong += 1;
                    println!("REVIEW differs, whole: {} {} rows equal {} readers {}", whole.outcome, whole.state, part.rows == whole.rows, whole.readers);
                }
            }
        }
    }
    assert_eq!(wrong, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn review_d_the_log_grows_while_a_dialog_is_open() {
    let _documents = DOCUMENTS.read().await;
    let code = handler("setChatVar(id, 'a', getChatData(id, 0)) alertInput(id, 'x'):await() setChatVar(id, 'b', getChatData(id, 0))");
    let (part, whole) = both(&talk(40), &json!({}), &code, &actions()[0], |page| {
        *page.during.lock().unwrap() = Some(json!("measure"));
        page.answers.lock().unwrap().push_back("yes".to_owned());
    }).await;
    println!("REVIEW log in parts {} {}", part.outcome, part.events.last().unwrap());
    println!("REVIEW log whole {} {}", whole.outcome, whole.events.last().unwrap());
    assert_eq!((part.readers, whole.readers), (0, 0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn review_k_changes_at_each_of_several_dialogs() {
    let _documents = DOCUMENTS.read().await;
    let read = "table.concat({ math.floor(getChatLength(id)), getChatData(id, 0), getChatData(id, 1), getChatData(id, -1), getChatData(id, -2), tostring(getCharacterLastMessage(id)), tostring(getUserLastMessage(id)), #getFullChat(id) }, '|')";
    let one = handler(&format!("local out = {{ {read} }} for at = 1, 4 do alertInput(id, 'x'):await() out[#out + 1] = {read} end setChatVar(id, 'one', table.concat(out, '\\n'))"));
    let two = handler(&format!("local out = {{ {read} }} alertInput(id, 'y'):await() out[#out + 1] = {read} setChatVar(id, 'two', table.concat(out, '\\n'))"));
    let mut wrong = 0;
    for changes in [json!(["append", "append", "insert-before", "edit-same", "append"]), json!(["insert-before", "edit-other", "remove-edited", "append", "insert-before"]),
        json!(["remove-edited", "remove-edited", "append", "insert-before", "edit-other"]), json!(["variable", "append", "variable-again", "edit-other", "remove-edited"])] {
        for count in [3, 34] {
            for action in actions() {
                let mut seen = Vec::new();
                for tail in ["", WHOLE] {
                    let kind = if matches!(action, Action::Input { .. }) { "input" } else if matches!(action, Action::Trigger { .. }) { "manual" } else { "start" };
                    let mut database = root(talk(count), &json!({}), &format!("{one}{tail}"), kind);
                    let second = json!({ "comment": "act", "type": kind, "conditions": [], "effect": [{ "type": "triggerlua", "code": format!("{two}{tail}") }] });
                    database["characters"][0]["triggerscript"].as_array_mut().unwrap().push(second);
                    let (_directory, store) = stored_database(database);
                    let page = Page::new(&store);
                    *page.during.lock().unwrap() = Some(changes.clone());
                    page.answers.lock().unwrap().extend((0..8).map(|_| "yes".to_owned()));
                    let reply = page.press(&action, host()).await;
                    let store = lock(&store);
                    let state = self::seen(&store);
                    seen.push((format!("{:?}", outcome(ended(&reply))), state["scriptstate"].clone(), state["rows"].clone()));
                }
                if seen[0] != seen[1] {
                    wrong += 1;
                    println!("REVIEW dialogs {changes} {count} {action:?}\n  parts {} {}\n  whole {} {}", seen[0].0, seen[0].1, seen[1].0, seen[1].1);
                } else if count == 3 { println!("REVIEW dialogs equal {} {}", seen[0].0, seen[0].1); }
            }
        }
    }
    assert_eq!(wrong, 0);
}

/// A chat above the limit: what a press reads, and what a row above the limit does.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn review_e_a_press_on_a_chat_above_the_limit() {
    let _documents = DOCUMENTS.read().await;
    let large = "z".repeat(1 << 20);
    let mut rows = talk(40);
    for row in rows.as_array_mut().unwrap().iter_mut().take(38) { row["data"] = json!(large); }
    let clock = std::time::Instant::now();
    for (name, body) in [
        ("one row", "setChatVar(id, 'a', #getChatData(id, 0) .. '|' .. getChatLength(id) .. '|' .. getChatData(id, -1))"),
        ("each row", "local sum = 0 for at = 0, getChatLength(id) - 1 do sum = sum + #getChatData(id, at) end setChatVar(id, 'a', tostring(sum))"),
        ("each row ten times", "local sum = 0 for _ = 1, 10 do for at = 0, getChatLength(id) - 1 do sum = sum + #getChatData(id, at) end end setChatVar(id, 'a', tostring(sum))"),
        ("each row object", "local sum = 0 for at = 0, getChatLength(id) - 1 do sum = sum + #getChat(id, at).data end setChatVar(id, 'a', tostring(sum))"),
        ("kept rows", "local keep = {} for at = 0, getChatLength(id) - 1 do keep[#keep + 1] = getChatData(id, at) end setChatVar(id, 'a', tostring(#keep))"),
        ("whole list", "setChatVar(id, 'a', tostring(#getFullChat(id)))"),
        ("last char", "setChatVar(id, 'a', tostring(#getCharacterLastMessage(id)))"),
        ("no read", "setChatVar(id, 'a', 'x')"),
        ("writer", "addChat(id, 'user', 'added')"),
    ] {
        let start = clock.elapsed();
        let seen = run(&rows, &json!({}), &handler(body), &actions()[0], |_| {}).await;
        println!("REVIEW large {name}: {} {} rows {} in {:?} readers {}", seen.outcome, seen.state, seen.rows.as_array().unwrap().len(), clock.elapsed() - start, seen.readers);
    }
}

/// How large a chat a press with a lore lookup can have, against the whole conversation.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn review_q_a_lore_press_on_a_large_chat() {
    let _documents = DOCUMENTS.read().await;
    let character = json!({ "firstMessage": "Greeting", "globalLore": [{ "key": "", "secondkey": "", "comment": "memo", "content": "Plain text.", "mode": "normal", "insertorder": 100, "alwaysActive": false, "selective": false }] });
    let lore = handler("setChatVar(id, 'result', getLoreBooks(id, 'memo')[1].content)");
    let plain = handler("setChatVar(id, 'result', #getChatData(id, 0))");
    for (kib, count) in [(4, 17 * 256), (4, 31 * 256), (4, 33 * 256), (1024, 31), (1024, 32), (1024, 33)] {
        let mut rows = talk(count);
        for row in rows.as_array_mut().unwrap() { row["data"] = json!("z".repeat(kib * 1024)); }
        for (name, code) in [("lore", lore.clone()), ("lore whole", format!("{lore}{WHOLE}")), ("read", plain.clone())] {
            let clock = std::time::Instant::now();
            let seen = run(&rows, &character, &code, &actions()[0], |_| {}).await;
            println!("REVIEW large press {name}, {count} rows of {kib} KiB: {} {} in {:?} with the setup, readers {}", seen.outcome, seen.state["$result"], clock.elapsed(), seen.readers);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn review_r_a_run_that_ends_at_its_dialog_closes_the_reader() {
    let _documents = DOCUMENTS.read().await;
    let code = handler("setChatVar(id, 'a', getChatData(id, 0)) alertInput(id, 'x'):await() setChatVar(id, 'b', getChatData(id, 0))");
    let failing = handler("setChatVar(id, 'a', getChatData(id, 0)) alertInput(id, 'x'):await() error('synthetic')");
    for (name, code, during) in [("nothing", &code, None), ("stop", &code, Some(json!("stop"))), ("reload", &code, Some(json!("reload"))), ("leave", &code, Some(json!("leave"))), ("error", &failing, None)] {
        for action in actions() {
            let started = std::time::Instant::now();
            let seen = run(&talk(40), &json!({}), code, &action, |page| {
                *page.during.lock().unwrap() = during.clone();
                page.answers.lock().unwrap().push_back("yes".to_owned());
            }).await;
            println!("REVIEW ended {name} {action:?}: {} {} readers {} rows {} after {:?}", seen.outcome, seen.state, seen.readers, seen.rows.as_array().unwrap().len(), started.elapsed());
        }
    }
}
