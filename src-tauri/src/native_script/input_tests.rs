use super::*;
use crate::native_generation::prepare::cbs_stored_rows;
use crate::native_generation::operation::{Start, Target as GenerationTarget};
use crate::persistent_store::{generation::{test_rows::{add_unread, take_unread}, RowReads, ROW_READS}, lww, WorkingSetCommit};
use risunest_ir::clock::Fixed;
use risunest_ir::rng::Tape;

const NOW: f64 = 1_765_000_000_123.0;

fn fixture_with(edit: impl FnOnce(&mut Value)) -> (tempfile::TempDir, PersistentStore) {
    let mut database: Value = serde_json::from_str(include_str!("../../fixtures/persistent-fixture.json")).unwrap();
    edit(&mut database);
    stored(database)
}

fn stored(mut database: Value) -> (tempfile::TempDir, PersistentStore) {
    let directory = tempfile::tempdir().unwrap();
    let mut store = PersistentStore::open(directory.path()).unwrap();
    let characters = database.as_object_mut().unwrap().remove("characters").unwrap();
    let presets = database.as_object_mut().unwrap().remove("botPresets").unwrap();
    let stage = store.replace_begin().unwrap();
    store.replace_put_root(&stage.staging_id, &database).unwrap();
    store.replace_put_presets(&stage.staging_id, presets.as_array().unwrap()).unwrap();
    store.replace_add_characters(&stage.staging_id, characters.as_array().unwrap()).unwrap();
    store.replace_commit(&stage.staging_id, Some(store.revision().unwrap())).unwrap();
    (directory, store)
}

fn fixture() -> (tempfile::TempDir, PersistentStore) { fixture_with(|_| {}) }

fn host() -> InputHost {
    InputHost { time_zone: Zone { transitions: vec![(-8_640_000_000_000_000, 0)], end: 8_640_000_000_000_000 },
        cbs: None, regex_excluded: false, plugins: InputPlugins { settled: true, edit_input: 0, provider: None } }
}

fn request(store: &PersistentStore, text: &str) -> InputRequest {
    InputRequest { request_id: uuid::Uuid::new_v4().to_string(), character_id: "char-b".into(), conversation_id: "conv-beta".into(),
        expected_revision: store.revision().unwrap(), library_identity: store.library_identity().unwrap(),
        binding_authority: store.lww_binding_authority().unwrap(), effective_preset_id: "preset-beta".into(), text: text.into(),
        history_window: None, host: host(), phase: InputPhase::Whole, resolve_only: false }
}

fn run(store: &mut PersistentStore, request: &InputRequest) -> StoreResult<InputReply> {
    let mut next = 0;
    let prefix = if request.phase == InputPhase::Trigger { "trigger" } else { "id" };
    input_in(store, request, Tape::new(vec![0.25; 64]), Arc::new(Fixed(NOW)), &mut || { next += 1; format!("{prefix}-{next}") },
        Arc::new(AtomicBool::new(false)))
}

fn rows(store: &PersistentStore) -> Vec<Value> {
    store.read_conversation("char-b", "conv-beta", None).unwrap().unwrap().value["message"].as_array().unwrap().clone()
}

fn messages_key() -> String {
    risunest_sync_wire::unit::UnitKey::new(&["messages", "char-b", "conv-beta"]).unwrap().as_str().to_owned()
}

fn editinput(pattern: &str, out: &str) -> Value {
    json!({"comment": "", "in": pattern, "out": out, "type": "editinput", "flag": "g", "ableFlag": true})
}

#[test]
fn reads_the_request_the_webview_sends() {
    // `runNativeInput`'s request as `nativeInput.test.ts` pins it, with a stored authority.
    let sent = |history_window: Value| json!({ "requestId": "request", "characterId": "char-b", "conversationId": "b-chat",
        "expectedRevision": 3, "libraryIdentity": "synthetic-library", "bindingAuthority": "1", "effectivePresetId": "preset",
        "text": "hello {{user}}", "historyWindow": history_window, "host": { "timeZone": { "transitions": [[0, 0]], "end": 1 },
            "regexExcluded": false, "plugins": { "settled": true, "editInput": 0 } } });
    let request: InputRequest = serde_json::from_value(sent(json!({ "multiplier": 2 }))).unwrap();
    assert_eq!((request.request_id.as_str(), request.character_id.as_str(), request.conversation_id.as_str(), request.expected_revision,
        request.library_identity.as_str(), request.binding_authority.0, request.effective_preset_id.as_str(), request.text.as_str()),
        ("request", "char-b", "b-chat", 3, "synthetic-library", 1, "preset", "hello {{user}}"));
    assert_eq!(request.history_window.map(|window| window.multiplier), Some(2.0));
    assert_eq!(request.host, InputHost { time_zone: Zone { transitions: vec![(0, 0)], end: 1 }, regex_excluded: false,
        cbs: None, plugins: InputPlugins { settled: true, edit_input: 0, provider: None } });
    let request: InputRequest = serde_json::from_value(sent(Value::Null)).unwrap();
    assert!(request.history_window.is_none());
}

#[test]
fn appends_the_processed_row_with_its_id_and_native_time_in_one_revision() {
    let (_directory, mut store) = fixture_with(|database| {
        database["characters"][0]["customscript"] = json!([editinput("hello", "hi")]);
    });
    let request = request(&store, "hello {{user}}");
    let reply = run(&mut store, &request).unwrap();
    let rows = rows(&store);
    assert_eq!(reply, InputReply::Committed { revision: request.expected_revision + 1, affected_unit_keys: vec![messages_key()],
        emotions: Vec::new(), regex_timeout_notice: false, appended: Some(AppendedInput { index: 3, message: rows[3].clone() }), lua: InputLua::default() });
    assert_eq!(store.revision().unwrap(), request.expected_revision + 1);
    assert_eq!(rows.len(), 4);
    assert_eq!(serde_json::to_value(&reply).unwrap()["appended"], json!({ "index": 3, "message": rows[3] }));
    assert_eq!(serde_json::to_string(&rows[3]).unwrap(),
        r#"{"role":"user","data":"hi Fixture User","time":1765000000123,"name":null,"chatId":"id-1"}"#);
}

#[test]
fn input_lists_are_pinned_until_the_prepared_call_finishes() {
    let assets = |prefix: &str| (0..512).map(|i| json!([format!("{prefix}-{i}"), "assets/mountain.png", "png"])).collect::<Vec<_>>();
    let (_directory, mut store) = fixture_with(|db| {
        db["characters"][0]["additionalAssets"] = json!(assets("card"));
        db["modules"] = json!([{"id":"gallery","namespace":"photos","assets":assets("old")}]);
        db["enabledModules"] = json!(["gallery"]);
    });
    let text = "{{assetlist}}|{{moduleassetlist::photos}}";
    let read = |store: &mut PersistentStore, budget: &Budget| {
        let req = request(store, text);
        let lease = store.acquire_revision(req.expected_revision).unwrap().lease;
        let records = read_records(store, &req, &lease, HISTORY_BYTES, budget).ok().unwrap();
        store.release_revision(&lease).unwrap();
        records.input
    };
    let b = budget(Arc::new(AtomicBool::new(false)));
    let before = read(&mut store, &b);
    store.commit(&WorkingSetCommit {
        expected_revision: store.revision().unwrap(),
        root_mutations: Some(vec![crate::persistent_store::RootMutation::Set {
            key: "modules".into(), value: json!([{"id":"gallery","namespace":"photos","assets":assets("new")}]),
        }]), ..Default::default()
    }).unwrap();
    let after = read(&mut store.open_native_job_store().unwrap(), &b);
    let names = |prefix: &str| Value::Array(assets(prefix).into_iter().map(|row| row[0].clone()).collect());
    for (input, prefix) in [(after, "new"), (before, "old")] {
        let (data, _, _) = process(&input, &host(), text, Tape::new(vec![]), Arc::new(Fixed(NOW)), &b).unwrap();
        assert_eq!(data, format!("{}|{}", names("card"), names(prefix)));
    }
}

#[test]
fn a_plain_append_replays_the_same_row_without_opening_the_history_window() {
    let (_directory, mut store) = fixture_with(|database| {
        database["characters"][0]["chats"][0]["message"][1].as_object_mut().unwrap().remove("chatId");
    });
    let mut plain = request(&store, "one line");
    plain.phase = serde_json::from_value(json!("append")).unwrap();
    plain.history_window = Some(HistoryWindowRequest { multiplier: 1.0 });
    let first = run(&mut store, &plain).unwrap();
    assert_eq!(run(&mut store, &plain).unwrap(), first);
    let saved = rows(&store);
    assert_eq!(saved.len(), 4);
    assert!(saved[1].get("chatId").is_none());
    assert_eq!(saved[3], json!({ "role": "user", "data": "one line", "time": NOW as i64, "name": null, "chatId": "id-1" }));
    assert_eq!(serde_json::to_value(first).unwrap()["appended"], json!({ "index": 3, "message": saved[3] }));
}

#[test]
fn input_resolves_selected_module_namespaces_and_asset_lists() {
    let (_directory, mut store) = fixture_with(|database| {
        database["modules"] = json!([
            {"id":"gallery","namespace":"photos","assets":[["sky","sky.png","png"],["sea","sea.png","png"]]},
            {"id":"empty","namespace":"empty","assets":[]},
            {"id":"plain"},
            {"id":"off","namespace":"hidden","assets":[]}
        ]);
        database["enabledModules"] = json!(["plain"]);
        database["characters"][0]["modules"] = json!(["empty"]);
        database["characters"][0]["triggerscript"] = json!([stored_trigger(json!([
            {"type":"setvar","operator":"=","var":"hasPhotos","value":"{{moduleenabled::photos}}"}
        ]))]);
        database["characters"][0]["chats"][0]["modules"] = json!(["gallery"]);
        database["personas"] = json!([{"id":"bound","name":"User","personaPrompt":"","note":"","icon":"",
            "embeddedModule":{"id":"extra","namespace":"avatar","assets":[["face","face.png","png"]]}}]);
        database["characters"][0]["chats"][0]["bindedPersona"] = json!("bound");
    });
    let request = request(&store, concat!(
        "{{getvar::hasPhotos}}/{{module_enabled::photos}} {{module_assetlist::photos}} {{moduleassetlist::avatar}} ",
        "{{moduleenabled::gallery}} {{moduleenabled::Photos}} {{moduleenabled::hidden}} [{{moduleassetlist::hidden}}] ",
        "{{moduleassetlist::empty}} {{moduleenabled}} {{moduleassetlist}}"
    ));
    let reply = run(&mut store, &request).unwrap();
    assert!(matches!(reply, InputReply::Committed { .. }), "input module CBS: {reply:?}");
    assert_eq!(rows(&store).last().unwrap()["data"],
        r#"1/1 ["sky","sea"] ["face"] 0 0 0 [] [] 1 {{moduleassetlist}}"#, "input module CBS");
}

#[test]
fn a_rule_past_a_limit_is_left_out_of_the_row_and_reported() {
    let nested = format!("{}a{}", "(?:".repeat(300), ")".repeat(300));
    let stuck = crate::native_generation::stuck_pattern();
    let text = "a".repeat(3000);
    for (pattern, notice) in [(nested.as_str(), json!(true)), (stuck.as_str(), json!(true)), ("(", Value::Null)] {
        let (_directory, mut store) = fixture_with(|database| {
            database["characters"][0]["customscript"] = json!([editinput(pattern, "X"), editinput("!", "?")]);
        });
        let request = request(&store, &format!("{text}!"));
        let reply = serde_json::to_value(run(&mut store, &request).unwrap()).unwrap();
        assert_eq!((&reply["kind"], &reply["regexTimeoutNotice"]), (&json!("committed"), &notice), "{pattern}");
        assert_eq!(rows(&store).last().unwrap()["data"], format!("{text}?"), "{pattern}");
    }
    let (_directory, mut store) = fixture_with(|database| {
        database["characters"][0]["triggerscript"] = json!([stored_trigger(json!([
            {"type":"v2RegexTest","valueType":"value","value":format!("{text}!"),"regexType":"value","regex":stuck,"flagsType":"value","flags":"",
                "outputVar":"found","indent":0},
        ]))]);
    });
    let request = request(&store, "Hello");
    let reply = serde_json::to_value(run(&mut store, &request).unwrap()).unwrap();
    assert_eq!((&reply["kind"], &reply["regexTimeoutNotice"]), (&json!("committed"), &json!(true)));
    let state = store.read_conversation("char-b", "conv-beta", None).unwrap().unwrap().value["scriptstate"].clone();
    assert_eq!(state["$found"], "0");
}

/// The person is told of it once, also when the run that waited could not.
#[test]
fn a_search_that_ran_out_of_time_before_is_left_out_of_the_same_text() {
    use crate::native_generation::stopped_search;
    use crate::render_display_regex::{display_limits, run_limits};
    let left_out = |attempt: usize, stopped: bool| {
        let rule = editinput("(?=a)a", &format!("X{attempt}"));
        let [tested, other, begun, named] = ["(?=ab!)a", "(?=ab!|ab\\?)a", "(?=.)[ab]", "(?=lore)l"].map(|pattern| format!("{pattern}|#{attempt}"));
        let effects = json!([
            {"type":"v2RegexTest","valueType":"value","value":"ab!","regexType":"value","regex":tested,"flagsType":"value","flags":"","outputVar":"tested","indent":0},
            {"type":"v2RegexTest","valueType":"value","value":"ab?","regexType":"value","regex":other,"flagsType":"value","flags":"","outputVar":"other","indent":0},
            {"type":"v2RegexTest","valueType":"value","value":"ab","regexType":"value","regex":begun,"flagsType":"value","flags":"g","outputVar":"begun","indent":0},
            {"type":"v2ReplaceString","sourceType":"value","source":"ab","regexType":"value","regex":begun,"flagsType":"value","flags":"g",
                "resultType":"value","result":"$0","replacementType":"value","replacement":"x","outputVar":"replaced","indent":0},
            {"type":"v2GetLorebookByName","nameType":"value","name":named,"outputVar":"named","indent":0},
        ]);
        let (_directory, mut store) = fixture_with(|database| {
            let character = &mut database["characters"][0];
            character["customscript"] = json!([rule, editinput("!", "?")]);
            character["triggerscript"] = json!([stored_trigger(effects.clone())]);
            character["globalLore"] = json!(["lore 1", "lore 2", "lore 3"].map(|comment| json!({"key":"","content":"","comment":comment})));
        });
        let request = request(&store, "ab!");
        if stopped {
            stopped_search::rule(run_limits(None), &rule, "ab!");
            stopped_search::pattern(display_limits(), &tested, "", "ab!", 0);
            stopped_search::pattern(run_limits(None), &other, "", "ab!", 0);
            stopped_search::pattern(run_limits(None), &begun, "g", "ab", 1);
            stopped_search::pattern(run_limits(None), &named, "i", "lore 2", 0);
        }
        let reply = serde_json::to_value(run(&mut store, &request).unwrap()).unwrap();
        assert_eq!(reply["kind"], "committed");
        let state = store.read_conversation("char-b", "conv-beta", None).unwrap().unwrap().value["scriptstate"].clone();
        let state = ["$tested", "$other", "$begun", "$replaced", "$named"].map(|name| state[name].as_str().unwrap_or_default().to_owned());
        (rows(&store).last().unwrap()["data"].as_str().unwrap().to_owned(), state, reply["regexTimeoutNotice"] == true)
    };
    let expected = [true, false].map(|told| ("ab?".to_owned(), ["0", "1", "1", "ab", "[0,2]"].map(str::to_owned), told));
    // A page that another test loads in between empties the memory.
    let mut seen = Vec::new();
    assert!((0..3).any(|attempt| { seen.push([true, false].map(|stopped| left_out(attempt, stopped))); seen.last() == Some(&expected) }), "{seen:?}");
}

#[test]
fn reports_the_emotions_of_matched_rules_without_storing_them() {
    let (_directory, mut store) = fixture_with(|database| {
        database["characters"][0]["emotionImages"] = json!([["calm", "calm.png"], ["happy", "happy.png"]]);
        database["characters"][0]["customscript"] = json!([editinput("smile", "@@emo happy")]);
    });
    let request = request(&store, "smile");
    let InputReply::Committed { emotions, .. } = run(&mut store, &request).unwrap() else { panic!("not committed") };
    assert_eq!(emotions, vec![("happy".to_owned(), "happy.png".to_owned())]);
    let character = store.read_character("char-b", None).unwrap().unwrap().value;
    assert_eq!(character.get("emotionImages"), Some(&json!([["calm", "calm.png"], ["happy", "happy.png"]])));
    assert!(store.read_conversation("char-b", "conv-beta", None).unwrap().unwrap().value.get("emotion").is_none());
}

#[test]
fn blank_input_appends_says_nothing_only_after_a_row_that_is_not_the_users() {
    // The fixture conversation ends with a user row.
    let (_directory, mut store) = fixture();
    let request_after_user = request(&store, "");
    assert_eq!(run(&mut store, &request_after_user).unwrap(), InputReply::Unchanged { revision: request_after_user.expected_revision, lua: InputLua::default() });
    assert_eq!(rows(&store).len(), 3);

    let after_char = |use_say_nothing: Option<bool>| fixture_with(move |database| {
        database["characters"][0]["chats"][0]["message"].as_array_mut().unwrap().pop();
        if let Some(value) = use_say_nothing { database["useSayNothing"] = json!(value); }
    });
    for setting in [None, Some(true)] {
        let (_directory, mut store) = after_char(setting);
        let request = request(&store, "");
        assert_eq!(run(&mut store, &request).unwrap(), InputReply::Committed { revision: request.expected_revision + 1,
            affected_unit_keys: vec![messages_key()], emotions: Vec::new(), regex_timeout_notice: false,
            appended: Some(AppendedInput { index: 2, message: json!({ "role": "user", "data": "*says nothing*", "name": null, "chatId": "id-1" }) }), lua: InputLua::default() });
        let rows = rows(&store);
        assert_eq!(rows.len(), 3);
        assert_eq!(serde_json::to_string(&rows[2]).unwrap(), r#"{"role":"user","data":"*says nothing*","name":null,"chatId":"id-1"}"#);
    }
    let (_directory, mut store) = after_char(Some(false));
    let request = request(&store, "");
    assert_eq!(run(&mut store, &request).unwrap(), InputReply::Unchanged { revision: request.expected_revision, lua: InputLua::default() });
    assert_eq!(rows(&store).len(), 2);
}

#[test]
fn a_blank_continue_assigns_only_the_last_missing_id_before_appending() {
    let (_directory, mut store) = fixture_with(|database| {
        let rows = database["characters"][0]["chats"][0]["message"].as_array_mut().unwrap();
        rows.pop();
        for row in rows { row.as_object_mut().unwrap().remove("chatId"); }
    });
    let mut blank = request(&store, "");
    blank.phase = InputPhase::Tail;
    blank.history_window = Some(HistoryWindowRequest { multiplier: 1.0 });
    let reply = run(&mut store, &blank).unwrap();
    assert!(matches!(reply, InputReply::Committed { appended: None, .. }));
    let saved = rows(&store);
    assert!(saved[0].get("chatId").is_none());
    assert_eq!(saved[1]["chatId"], "id-1");
    assert_eq!(saved[2]["data"], "*says nothing*");
    assert_eq!(saved[2]["chatId"], "id-2");
}

#[test]
fn a_window_gives_its_rows_without_an_id_one_in_the_same_commit() {
    let (_directory, mut store) = fixture_with(|database| {
        database["googleClaudeTokenizing"] = json!(true);
        let row = database["characters"][0]["chats"][0]["message"][1].as_object_mut().unwrap();
        row.remove("chatId");
    });
    let mut request = request(&store, "{{charhistory}}|{{userhistory}}");
    request.history_window = Some(HistoryWindowRequest { multiplier: 1.0 });
    let reply = run(&mut store, &request).unwrap();
    assert_eq!(reply, InputReply::Committed { revision: request.expected_revision + 1, affected_unit_keys: vec![messages_key()],
        emotions: Vec::new(), regex_timeout_notice: false, appended: None, lua: InputLua::default() });
    let rows = rows(&store);
    assert_eq!(serde_json::to_string(&rows[1]).unwrap(),
        r#"{"role":"char","data":"message-001","time":1700000000001,"chatId":"id-1"}"#);
    assert_eq!(rows[3]["chatId"], json!("id-2"));
    assert_eq!(rows[0]["chatId"], json!("msg-000"));
    let characters = json!([rows[1].to_string()]);
    let users = json!([rows[0].to_string(), rows[2].to_string()]);
    assert_eq!(rows[3]["data"], format!("{characters}|{users}"));
}

/// A chat of `count` short messages without IDs, and a context that holds only the last few.
fn long_chat(count: usize, change: impl FnOnce(&mut Value)) -> (tempfile::TempDir, PersistentStore) {
    fixture_with(|database| {
        database["googleClaudeTokenizing"] = json!(true);
        database["botPresets"][0]["maxContext"] = json!(30);
        let rows: Vec<Value> = (0..count).map(|index| json!({ "role": if index % 2 == 0 { "user" } else { "char" },
            "data": format!("message-{index:03}") })).collect();
        database["characters"][0]["chats"][0]["message"] = json!(rows);
        change(database);
    })
}

fn read_with(store: &mut PersistentStore, request: &InputRequest, bounds: (usize, usize)) -> Result<Records, InputReply> {
    let lease = store.acquire_revision(request.expected_revision).unwrap().lease;
    let records = read_records(store, request, &lease, bounds, &budget(Arc::new(AtomicBool::new(false))));
    store.release_revision(&lease).unwrap();
    records.map_err(|error| match error { ReadError::Reply(reply) => reply, ReadError::Store(error) => panic!("{error:?}") })
}

#[test]
fn a_chat_of_any_number_of_messages_takes_the_input() {
    let (_directory, mut store) = long_chat(5000, |_| {});
    let request = request(&store, "{{lastmessageid}}");
    assert!(matches!(run(&mut store, &request).unwrap(), InputReply::Committed { .. }));
    let rows = rows(&store);
    assert_eq!((rows.len(), &rows[5000]["data"], rows[0].get("chatId")), (5001, &json!("4999"), None));
}

#[test]
fn typed_cbs_and_triggers_share_the_full_history_unless_the_window_is_explicit() {
    const BOUND: usize = 4096;
    let first = |value: Value| stored_trigger(json!([value]));
    let by_index = first(json!({ "type": "v2GetMessageAtIndex", "index": "0", "indexType": "value", "outputVar": "first", "indent": 0 }));
    let count = first(json!({ "type": "v2GetMessageCount", "outputVar": "count", "indent": 0 }));
    let (_directory, mut store) = long_chat(200, |database| {
        database["characters"][0]["triggerscript"] = json!([by_index, count]);
        database["characters"][0]["chats"][0]["message"][0]["extra"] = json!({"preserved":true});
    });
    let mut asked = request(&store, "{{lastmessageid}} {{lastmessage}} {{getvar::count}} {{getvar::first}} {{previous_chat_log::0}}");
    let records = read_with(&mut store, &asked, (BOUND, BOUND)).unwrap();
    assert!(records.snapshot.history.messages.len() < records.total);
    assert_eq!(records.snapshot.history.total(), 200);
    drop(records);
    assert!(matches!(run(&mut store, &asked).unwrap(), InputReply::Committed { .. }));
    let saved = rows(&store);
    assert_eq!(saved[200]["data"], "199 message-199 200 message-000 message-000");
    assert!(saved[..200].iter().all(|row| row.get("chatId").is_none()));

    asked = request(&store, "{{userhistory}}");
    let mut records = read_with(&mut store, &asked, (BOUND, BOUND)).unwrap();
    let prepared = prepare(&mut records, &asked, Tape::new(vec![0.25; 64]), Arc::new(Fixed(NOW)), &mut || "new".into(), None,
        &mut InputLua::default(), &budget(Arc::new(AtomicBool::new(false)))).unwrap();
    // The list renders every row with the same call counter, which allows 20 calls.
    let expected: Vec<_> = saved.iter().filter(|row| row["role"] == "user").enumerate().map(|(at, row)| {
        let mut row = row.clone();
        if at >= 19 { row["data"] = json!("ERROR: Call stack limit reached"); }
        row.to_string()
    }).collect();
    assert_eq!(prepared.row.unwrap()["data"], json!(expected).to_string());
    drop(records);
    let mut limited = request(&store, "{{previouschatlog::0}}");
    limited.history_window = Some(HistoryWindowRequest { multiplier: 1.0 });
    assert!(matches!(run(&mut store, &limited).unwrap(), InputReply::Committed { .. }));
    assert_eq!(rows(&store)[201]["data"], "Out of range");
}

#[test]
fn the_typed_row_follows_distant_lua_edits_and_uses_them_for_cbs() {
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let code = "
        function onInput(id)
            setChat(id, 0, 'edited first')
            setChat(id, 198, 'edited near the end')
        end
        listenEdit('editInput', function(id, text)
            return getChatData(id, 0) .. '|' .. getChatData(id, 199) .. '|' .. text
        end)";
    let (_directory, mut store) = long_chat(200, |database| {
        database["characters"][0]["triggerscript"] = json!([stored_trigger(json!([{"type":"triggerlua","code":code}]))]);
        let rows = &mut database["characters"][0]["chats"][0]["message"];
        for i in [0usize, 87, 198] { rows[i]["extra"] = json!({"position":i, "number":9007199254740993u64}); }
    });
    let before = rows(&store);
    let asked = request(&store, "{{previouschatlog::0}}|{{previouschatlog::198}}");
    let reply = run(&mut store, &asked).unwrap();
    assert!(matches!(reply, InputReply::Committed { appended: None, .. }), "{reply:?}");
    let mut expected = before;
    expected[0]["data"] = json!("edited first");
    expected[198]["data"] = json!("edited near the end");
    let saved = rows(&store);
    assert_eq!(saved[..200], expected);
    assert_eq!(saved[200]["data"], "edited first|message-199|edited first|edited near the end");
    assert_eq!(run(&mut store, &asked).unwrap(), reply);
    assert_eq!(rows(&store), saved);
}

/// Text that needs a message that cannot be read is not stored. A script that asks for it ends alone, with what it wrote
/// before and a notice.
#[test]
fn a_message_that_cannot_be_read_ends_the_input_or_the_script_that_reads_it() {
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let lua = |code: &str| json!({ "type": "triggerlua", "code": code });
    let count = json!({ "type": "v2GetMessageCount", "outputVar": "count", "indent": 0 });
    let cases = [
        (lua("function onInput(id) setChatVar(id, 'before', 'kept') pcall(function() getChatData(id, 0) end) setChatVar(id, 'after', 'lost') end"), "go"),
        (lua("listenEdit('editInput', function(id, text) pcall(function() getChatData(id, 0) end) return 'lost' end)"), "go"),
        (json!({ "type": "v2GetMessageAtIndex", "index": "0", "indexType": "value", "outputVar": "first", "indent": 0 }), "go"),
        (count.clone(), "{{previous_chat_log::0}}"),
        (count, "{{userhistory}}"),
    ];
    let ends: Vec<_> = cases.into_iter().map(|(effect, text)| {
        let (_directory, mut store) = fixture_with(|database| database["characters"][0]["triggerscript"] = json!([stored_trigger(json!([effect]))]));
        let asked = request(&store, text);
        let database = store.repository_root().join("persistent").join(crate::persistent_store::DATABASE_FILE);
        ROW_READS.lock().unwrap().insert(database.clone(), RowReads { refused: Some(0), ..Default::default() });
        let reply = json!(run(&mut store, &asked).unwrap());
        ROW_READS.lock().unwrap().remove(&database);
        let notice = |name: &str| reply[name]["errors"][0]["message"].clone();
        let state = store.read_conversation_metadata(&asked.character_id, &asked.conversation_id, None).unwrap().unwrap().value.conversation["scriptstate"].clone();
        json!([reply["kind"], reply["name"], notice("luaInputTriggerNotice"), notice("luaInputNotice"), state["$before"], state["$after"],
            rows(&store)[3..].iter().map(|row| row["data"].clone()).collect::<Vec<_>>()])
    }).collect();
    let (unread, failed) = ("a message of the chat cannot be read", json!(["failed", "invalid.history-gap", null, null, null, null, []]));
    assert_eq!(ends, [json!(["committed", null, unread, null, "kept", null, ["go"]]), json!(["committed", null, null, unread, null, null, ["go"]]),
        failed.clone(), failed.clone(), failed]);
}

#[test]
fn a_model_without_a_native_token_count_takes_a_general_count_for_the_window() {
    let window = |change: &dyn Fn(&mut Value)| {
        let (_directory, mut store) = long_chat(200, |database| change(database));
        let mut request = request(&store, "hello");
        request.history_window = Some(HistoryWindowRequest { multiplier: 2.0 });
        read_with(&mut store, &request, HISTORY_BYTES).unwrap().snapshot.history.window.unwrap().start
    };
    let general = window(&|_| {});
    assert!(general > 0);
    // A plugin model counts in the page.
    assert_eq!(window(&|database| {
        database["googleClaudeTokenizing"] = json!(false);
        database["botPresets"][0]["aiModel"] = json!("custom");
        database["botPresets"][0]["currentPluginProvider"] = json!("fixture");
    }), general);
    // The model's own count refuses this message.
    assert!(window(&|database| {
        database["googleClaudeTokenizing"] = json!(false);
        database["botPresets"][0]["aiModel"] = json!("synthetic-cl100k");
        database["characters"][0]["chats"][0]["message"][199]["data"] = json!("<|fim_prefix|>");
    }) > 0);
}

#[test]
fn a_replayed_request_returns_its_first_reply_and_commits_once() {
    let (_directory, mut store) = fixture();
    let request = request(&store, "once");
    let first = run(&mut store, &request).unwrap();
    assert!(matches!(first, InputReply::Committed { .. }));
    assert_eq!(run(&mut store, &request).unwrap(), first);
    assert_eq!(store.revision().unwrap(), request.expected_revision + 1);
    assert_eq!(rows(&store).len(), 4);
    let mut changed = request.clone();
    changed.phase = InputPhase::Chained;
    changed.host.plugins.edit_input = 1;
    assert_eq!(run(&mut store, &changed).unwrap_err(), crate::persistent_store::script_access::error("request-id-integrity"));
    let mut changed = request.clone();
    changed.text = "other".into();
    assert_eq!(run(&mut store, &changed).unwrap_err(), crate::persistent_store::script_access::error("request-id-integrity"));
    assert_eq!(rows(&store).len(), 4);
    // A manual retry may arrive after other conversations have evicted this receipt.
    registry().0.lock().unwrap().entries.remove(&request.request_id);
    let mut retry = request.clone();
    retry.resolve_only = true;
    assert_eq!(run(&mut store, &retry).unwrap(), InputReply::Recovered { revision: request.expected_revision + 1 });
    let mut missing = retry.clone();
    missing.request_id = uuid::Uuid::new_v4().to_string();
    missing.expected_revision += 1;
    assert_eq!(run(&mut store, &missing).unwrap(), failed("input-interrupted"));
    assert_eq!(rows(&store).len(), 4);

    let mut newer = request.clone();
    newer.request_id = uuid::Uuid::new_v4().to_string();
    newer.expected_revision += 1;
    newer.text = "later".into();
    assert!(matches!(run(&mut store, &newer).unwrap(), InputReply::Committed { .. }));
    assert_eq!(run(&mut store, &retry).unwrap(), stale("stale-messages"));
}

/// Another connection keeps the library before the commit begins, or after it reserved its write.
#[test]
fn a_question_that_meets_another_writer_is_stored_by_a_later_call_and_never_twice() {
    for reserved in [false, true] {
        let (directory, mut store) = fixture();
        store.set_writer_wait(std::time::Duration::from_millis(20));
        let path = directory.path().join("persistent").join(crate::persistent_store::DATABASE_FILE);
        let writer = Arc::new(Mutex::new(None));
        let hold = { let writer = Arc::clone(&writer); move || {
            let other = rusqlite::Connection::open(path).unwrap();
            other.execute_batch("BEGIN IMMEDIATE").unwrap();
            *writer.lock().unwrap() = Some(other);
        } };
        if reserved { lww::AFTER_INTENT_RESERVED.with(|hook| *hook.borrow_mut() = Some(Box::new(hold))); } else { hold(); }
        let mut question = request(&store, "beside a writer");
        assert!(run(&mut store, &question).unwrap_err().is_busy(), "reserved={reserved}");
        assert_eq!(rows(&store).len(), 3, "reserved={reserved}");
        question.resolve_only = true;
        if reserved {
            // The replay would store it, so only this request may go on.
            assert!(run(&mut store, &question).unwrap_err().is_busy());
            drop(writer.lock().unwrap().take());
        } else {
            assert_eq!(run(&mut store, &question).unwrap(), stale("revision"));
            drop(writer.lock().unwrap().take());
            assert_eq!(rows(&store).len(), 3);
        }
        let next = if reserved { question } else { request(&store, "beside a writer") };
        assert!(matches!(run(&mut store, &next).unwrap(), InputReply::Committed { .. }), "reserved={reserved}");
        assert_eq!(rows(&store)[3..].iter().map(|row| &row["data"]).collect::<Vec<_>>(), ["beside a writer"], "reserved={reserved}");
    }
}

fn lua_card(code: &str) -> (tempfile::TempDir, PersistentStore) {
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    fixture_with(|database| {
        database["characters"][0]["triggerscript"] = json!([stored_trigger(json!([{"type": "triggerlua", "code": code}]))]);
    })
}

#[test]
fn input_lua_recovers_the_original_text_notice_and_record_keys_after_losing_the_commit_reply() {
    let (_directory, mut store) = lua_card(r#"
        function onInput(id)
            setDescription(id, 'updated')
            error('input error')
        end
        listenEdit('editInput', function(id, text) return text .. ':' .. getDescription(id) end)
    "#);
    let first = with_handlers(&store, "draft", InputPhase::Trigger);
    lww::BEFORE_HELD_COMMIT.with(|hook| *hook.borrow_mut() = Some(Box::new(|| panic!("lost reply"))));
    let lost = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&mut store, &first)));
    assert!(lost.is_err());
    let reply = run(&mut store, &first).unwrap();
    let key = risunest_sync_wire::unit::UnitKey::new(&["character", "char-b", "desc"]).unwrap();
    let name = store.read_character("char-b", None).unwrap().unwrap().value["name"].clone();
    assert_eq!(json!(reply), json!({ "kind": "committed", "revision": first.expected_revision + 1,
        "affectedUnitKeys": [key.as_str()], "emotions": [], "text": "draft:updated",
        "luaInputTriggerNotice": { "errors": [{ "script": name, "message": "[string \"...\"]:4: input error" }] } }));
    assert_eq!(run(&mut store, &first).unwrap(), reply);
    assert_eq!(store.read_character("char-b", None).unwrap().unwrap().value["desc"], "updated");
    assert_eq!(store.revision().unwrap(), first.expected_revision + 1);
    assert_eq!(rows(&store).len(), 3);
}

#[test]
fn input_lua_text_only_empty_result_survives_replay_and_plugin_admission() {
    let (_directory, mut store) = lua_card("listenEdit('editInput', function(id, text) return '' end)");
    let first = with_handlers(&store, "draft", InputPhase::Trigger);
    let reply = run(&mut store, &first).unwrap();
    assert_eq!(json!(reply), json!({ "kind": "unchanged", "revision": first.expected_revision, "text": "" }));
    assert_eq!(run(&mut store, &first).unwrap(), reply);
    let handlers = with_handlers(&store, "", InputPhase::Handlers);
    assert_eq!(run(&mut store, &handlers).unwrap(), InputReply::Chained { text: String::new() });
    let whole = request(&store, "draft");
    assert!(matches!(run(&mut store, &whole).unwrap(), InputReply::Committed { .. }));
    assert_eq!(rows(&store)[3]["data"], "");
}

#[test]
fn input_lua_invalid_final_result_and_initialization_failure_end_without_an_append() {
    for code in ["listenEdit('editInput', function(id, text) return false end)", "listenEdit('editInput', function(id, text) return #text end)", "error('initialization failed')"] {
        let (_directory, mut store) = lua_card(code);
        let first = request(&store, "draft");
        let reply = run(&mut store, &first).unwrap();
        assert!(matches!(reply, InputReply::Failed { .. }), "{code}: {reply:?}");
        assert_eq!(run(&mut store, &first).unwrap(), reply);
        assert_eq!(store.revision().unwrap(), first.expected_revision);
        assert_eq!(rows(&store).len(), 3);
    }
}

/// A random source whose first draw lets another writer commit while the script runs.
struct Interrupted(Option<Box<dyn FnOnce() + Send>>);

impl Rng for Interrupted {
    fn random(&mut self) -> Result<f64, risunest_ir::Error> {
        if let Some(write) = self.0.take() { write(); }
        Ok(0.25)
    }
}

/// An input whose listener is running while `write` commits.
fn run_during(store: &mut PersistentStore, request: &InputRequest, write: impl FnOnce() + Send + 'static) -> InputReply {
    input_in(store, request, Interrupted(Some(Box::new(write))), Arc::new(Fixed(NOW)), &mut || "said".into(), Arc::new(AtomicBool::new(false))).unwrap()
}

/// A card whose input scripts write a field of each kind and draw a random number.
fn writing_card() -> (tempfile::TempDir, PersistentStore) {
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    fixture_with(|database| {
        let chat = &mut database["characters"][0]["chats"][0];
        chat["note"] = json!("Old note.");
        chat["scriptstate"] = json!({ "$mine": "1", "$same": "old", "$theirs": "old" });
        database["characters"][0]["triggerscript"] = json!([stored_trigger(json!([
            {"type": "v2SetAuthorNote", "value": "Script note.", "valueType": "value", "indent": 0},
            {"type": "v2SetVar", "operator": "=", "var": "same", "value": "aside", "valueType": "value", "indent": 0},
            {"type": "v2SetVar", "operator": "=", "var": "same", "value": "old", "valueType": "value", "indent": 0},
        ])), stored_trigger(json!([
            {"type": "triggerlua", "code": r#"
                function onInput(id)
                    setChatVar(id, 'mine', getChatVar(id, 'mine') .. '+')
                    setDescription(id, 'Script description')
                    upsertLocalLoreBook(id, 'script', 'Script lore.', {})
                end
                listenEdit('editInput', function(id, text) return text .. cbs('{{random::!::!}}') end)
            "#},
        ]))]);
    })
}

fn set(key: &[&str], value: Value) -> lww::UnitMutation {
    lww::UnitMutation::Set { key: risunest_sync_wire::unit::UnitKey::new(key).unwrap(), value }
}

fn added_message(character: &str, conversation: &str, start: i64) -> WorkingSetCommit {
    WorkingSetCommit { conversations: Some(vec![crate::persistent_store::ConversationMutation::ReplaceRange {
        character_id: character.into(), conversation_id: conversation.into(), start, delete_count: 0,
        messages: vec![json!({ "role": "char", "data": "elsewhere", "chatId": "elsewhere" })], conversation: None, configured_index: None, patch: None,
    }]), ..Default::default() }
}

fn written(mutations: Vec<lww::UnitMutation>) -> WorkingSetCommit { WorkingSetCommit { unit_mutations: Some(mutations), ..Default::default() } }

/// Commits `commit` as another writer of the library.
fn elsewhere(directory: &tempfile::TempDir, commit: WorkingSetCommit) -> impl FnOnce() + Send + 'static {
    let mut other = PersistentStore::open(directory.path()).unwrap();
    move || {
        let commit = WorkingSetCommit { expected_revision: other.revision().unwrap(), ..commit };
        other.commit(&commit).unwrap();
    }
}

#[test]
fn what_an_input_script_made_is_stored_beside_a_commit_that_came_first() {
    let chat = |field: &'static str| ["conversation", "char-b", "conv-beta", field];
    for during in [true, false] {
        for case in ["chat", "setting", "fields"] {
            let (directory, mut store) = writing_card();
            let said = request(&store, "draft");
            let other = elsewhere(&directory, match case {
                "chat" => added_message("char-a", "conv-short", 2),
                "setting" => written(vec![set(&["root", "language"], json!("ko"))]),
                _ => written(vec![
                    set(&chat("scriptstate"), json!({ "$mine": "7", "$same": "new", "$theirs": "new", "$added": "new" })),
                    set(&chat("note"), json!("Typed note.")), set(&["character", "char-b", "desc"], json!("Typed description")),
                    set(&chat("localLore"), json!([{ "key": "typed", "comment": "typed", "content": "Typed lore." }])),
                ]),
            });
            let reply = if during { run_during(&mut store, &said, other) } else {
                lww::BEFORE_COMMIT_ADMISSION.with(|hook| *hook.borrow_mut() = Some(Box::new(move |_| other())));
                run(&mut store, &said).unwrap()
            };
            let name = format!("{case}, during={during}");
            let revision = said.expected_revision + 2;
            assert_eq!((&json!(reply)["kind"], &json!(reply)["revision"]), (&json!("committed"), &json!(revision)), "{name}: {reply:?}");
            let saved = store.read_conversation("char-b", "conv-beta", None).unwrap().unwrap().value;
            let said_rows: Vec<_> = saved["message"].as_array().unwrap()[3..].iter().map(|row| &row["data"]).collect();
            let lore: Vec<_> = saved["localLore"].as_array().unwrap().iter().map(|entry| &entry["content"]).collect();
            let desc = store.read_character("char-b", None).unwrap().unwrap().value["desc"].clone();
            let language = store.read_root(None).unwrap().value["language"].clone();
            let other_rows = store.read_conversation("char-a", "conv-short", None).unwrap().unwrap().value["message"].as_array().unwrap().len();
            assert_eq!(json!([said_rows, saved["scriptstate"], saved["note"], desc, lore, language, other_rows]), if case == "fields" {
                json!([["draft!"], { "$mine": "1+", "$same": "new", "$theirs": "new", "$added": "new" }, "Typed note.", "Typed description",
                    ["Typed lore.", "Script lore."], null, 2])
            } else {
                json!([["draft!"], { "$mine": "1+", "$same": "old", "$theirs": "old" }, "Script note.", "Script description", ["Script lore."],
                    if case == "setting" { json!("ko") } else { Value::Null }, if case == "chat" { 3 } else { 2 }])
            }, "{name}");
            // A replay stores nothing again, also once only the receipt is left.
            assert_eq!(run(&mut store, &said).unwrap(), reply, "{name}");
            registry().0.lock().unwrap().entries.remove(&said.request_id);
            let asked = InputRequest { resolve_only: true, ..said };
            assert_eq!(run(&mut store, &asked).unwrap(), InputReply::Recovered { revision }, "{name}");
            assert_eq!(store.revision().unwrap(), revision, "{name}");
        }
    }
}

/// Another writer commits before each of the next `times` commits.
fn come_first(directory: std::path::PathBuf, times: u32) {
    if times == 0 { return; }
    lww::BEFORE_COMMIT_ADMISSION.with(|hook| *hook.borrow_mut() = Some(Box::new(move |_| {
        let mut other = PersistentStore::open(&directory).unwrap();
        let commit = WorkingSetCommit { expected_revision: other.revision().unwrap(), ..written(vec![set(&["root", "language"], json!(times.to_string()))]) };
        other.commit(&commit).unwrap();
        come_first(directory, times - 1);
    })));
}

#[test]
fn what_an_input_script_made_is_refused_when_other_writers_keep_coming_first() {
    for times in [COMMITS - 1, COMMITS] {
        let (directory, mut store) = writing_card();
        let said = request(&store, "draft");
        come_first(directory.path().to_owned(), times);
        let reply = run(&mut store, &said).unwrap();
        let state = store.read_conversation("char-b", "conv-beta", None).unwrap().unwrap().value["scriptstate"]["$mine"].clone();
        let revision = said.expected_revision + i64::from(times);
        if times < COMMITS {
            assert!(matches!(reply, InputReply::Committed { .. }), "{reply:?}");
            assert_eq!((state, rows(&store).len(), store.revision().unwrap()), (json!("1+"), 4, revision + 1));
        } else {
            assert_eq!(json!(reply), json!({ "kind": "stale", "reason": "revision-after-lua", "text": "draft!" }));
            assert_eq!(run(&mut store, &said).unwrap(), reply);
            assert_eq!((state, rows(&store).len(), store.revision().unwrap()), (json!("1"), 3, revision));
        }
    }
}

#[test]
fn what_an_input_script_made_outlives_a_busy_store_and_the_commit_it_waited_for() {
    for resolve_only in [false, true] {
        let (directory, mut store) = writing_card();
        store.set_writer_wait(std::time::Duration::from_millis(20));
        let mut said = request(&store, "draft");
        let writer = rusqlite::Connection::open(directory.path().join("persistent").join(crate::persistent_store::DATABASE_FILE)).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        for _ in 0..2 { assert!(run(&mut store, &said).unwrap_err().is_busy()); }
        drop(writer);
        elsewhere(&directory, written(vec![set(&["root", "language"], json!("ko"))]))();
        said.resolve_only = resolve_only;
        let reply = json!(run(&mut store, &said).unwrap());
        assert_eq!(json!([reply["kind"], reply["revision"], reply["text"]]), json!(["committed", said.expected_revision + 2, "draft!"]));
        let saved = store.read_conversation("char-b", "conv-beta", None).unwrap().unwrap().value;
        assert_eq!((saved["message"].as_array().unwrap().len(), &saved["scriptstate"]["$mine"]), (4, &json!("1+")));
    }
}

#[test]
fn what_an_input_script_made_is_refused_once_its_chat_is_another() {
    for reason in ["stale-messages", "stale-owner", "missing-conversation", "stale-authority"] {
        let (directory, mut store) = writing_card();
        let said = request(&store, "draft");
        let chat = |store: &PersistentStore| store.read_conversation("char-b", "conv-beta", None).unwrap().map(|chat| chat.value);
        let before = chat(&store).unwrap();
        let added = elsewhere(&directory, added_message("char-b", "conv-beta", 3));
        let gone = elsewhere(&directory, WorkingSetCommit { conversations: Some(vec![crate::persistent_store::ConversationMutation::Delete {
            character_id: "char-b".into(), conversation_id: "conv-beta".into(),
        }]), ..Default::default() });
        let mut other = PersistentStore::open(directory.path()).unwrap();
        let units = rusqlite::Connection::open(directory.path().join("persistent").join(crate::persistent_store::DATABASE_FILE)).unwrap();
        let reply = run_during(&mut store, &said, move || match reason {
            "stale-messages" => added(),
            // A received unit that names the same chat again.
            "stale-owner" => { units.execute("INSERT OR REPLACE INTO lww_units VALUES(?1,'received','{}','received','received')",
                [r#"["exists","conversation","char-b","conv-beta"]"#]).unwrap(); }
            "missing-conversation" => gone(),
            _ => { bind(&mut other); }
        });
        assert_eq!(json!(reply), json!({ "kind": "stale", "reason": reason, "text": "draft!" }));
        assert_eq!(run(&mut store, &said).unwrap(), reply);
        let count = |chat: &Value| chat["message"].as_array().unwrap().len();
        assert_eq!(chat(&store).map(|after| (after["scriptstate"].clone(), after["note"].clone(), count(&after))),
            (reason != "missing-conversation").then(|| (before["scriptstate"].clone(), before["note"].clone(),
                count(&before) + usize::from(reason == "stale-messages"))), "{reason}");
    }
}

#[test]
fn a_text_an_input_script_changed_goes_on_beside_another_commit() {
    let (directory, mut store) = lua_card("listenEdit('editInput', function(id, text) return text .. cbs('{{random::!::!}}') end)");
    let first = with_handlers(&store, "draft", InputPhase::Trigger);
    let reply = run_during(&mut store, &first, elsewhere(&directory, written(vec![set(&["root", "language"], json!("ko"))])));
    assert_eq!(json!(reply), json!({ "kind": "unchanged", "revision": first.expected_revision + 1, "text": "draft!" }));
}

#[test]
fn a_moved_target_ends_stale_and_a_send_in_it_stops_nothing() {
    let (directory, mut store) = fixture();
    let moved = request(&store, "late");
    store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(),
        unit_mutations: Some(vec![lww::UnitMutation::Set {
            key: risunest_sync_wire::unit::UnitKey::new(&["root", "language"]).unwrap(), value: json!("ko"),
        }]), ..Default::default() }).unwrap();
    assert_eq!(run(&mut store, &moved).unwrap(), InputReply::Stale { reason: "revision".into(), lua: Default::default() });
    // Without a script, a stage that another commit overtook can simply run again.
    let overtaken = request(&store, "late{{random::!::!}}");
    let reply = run_during(&mut store, &overtaken, elsewhere(&directory, written(vec![set(&["root", "language"], json!("en"))])));
    assert_eq!(reply, InputReply::Stale { reason: "revision".into(), lua: Default::default() });
    let revision = store.revision().unwrap();

    let mut replaced = request(&store, "late");
    replaced.library_identity = "another-library".into();
    assert_eq!(run(&mut store, &replaced).unwrap(), InputReply::Stale { reason: "stale-authority".into(), lua: Default::default() });
    assert_eq!((store.revision().unwrap(), rows(&store).len()), (revision, 3));

    let ticket = store.generation_reserve(GenerationTarget { character_id: "char-b".into(), conversation_id: "conv-beta".into(),
        expected_revision: revision, library_identity: store.library_identity().unwrap(),
        binding_authority: store.lww_binding_authority().unwrap() }).unwrap();
    assert!(matches!(store.generation_start(&ticket).unwrap(), Start::Started { .. }));
    let owned = request(&store, "during generation");
    let reply = run(&mut store, &owned).unwrap();
    assert!(!matches!(reply, InputReply::Stale { .. }), "{reply:?}");
    assert_eq!((store.revision().unwrap(), rows(&store).len()), (revision + 1, 4));
}

/// Binds the library to a synthetic sync target.
fn bind(store: &mut PersistentStore) -> risunest_sync_wire::stamp::DecimalU64 {
    use crate::persistent_store::sync_selection::{SwitchBindingRequest, SyncTarget};
    let target = SyncTarget::External("synthetic-repository".into());
    let before = store.lww_binding_state().unwrap();
    let inspection_id = store.register_lww_binding_inspection(before.target_authority, &target, "synthetic-account/repository",
        "synthetic-library").unwrap();
    store.switch_lww_binding(&SwitchBindingRequest {
        initial_publication: false,
        header: lww::Header { binding_authority: before.target_authority, request_id: uuid::Uuid::new_v4().to_string() },
        expected_selection_epoch: before.selection_epoch, target, inspection_id: Some(inspection_id),
    }).unwrap().target_authority
}

#[test]
fn a_bound_store_queues_the_appended_rows_for_publication() {
    let (_directory, mut store) = fixture();
    let authority = bind(&mut store);
    let queued = |store: &PersistentStore| store.lww_read_outbox(authority, 1000).unwrap().entries.into_iter()
        .find(|entry| entry.key.as_str() == messages_key()).map(|entry| (entry.version, entry.target_authority));
    let earlier = queued(&store);
    let request = request(&store, "published");
    assert_eq!(request.binding_authority, authority);
    assert!(matches!(run(&mut store, &request).unwrap(), InputReply::Committed { .. }));
    let (version, queued_authority) = queued(&store).expect("the messages unit is queued");
    assert_eq!(queued_authority, authority);
    assert_ne!(Some(version), earlier.map(|(version, _)| version));
}

#[test]
fn a_failed_run_names_its_cause_and_writes_nothing() {
    let (_directory, mut store) = fixture();
    let revision = store.revision().unwrap();
    let plain = request(&store, "{{screenwidth}}");
    assert_eq!(run(&mut store, &plain).unwrap(), InputReply::Failed { name: "cbs.screenwidth".into(), message: None, lua: Default::default() });
    assert_eq!((store.revision().unwrap(), rows(&store).len()), (revision, 3));

    // The input trigger's writes go with the user row or not at all.
    let (_directory, mut store) = fixture_with(|database| {
        database["characters"][0]["triggerscript"] = json!([stored_trigger(json!([
            {"type": "setvar", "operator": "=", "var": "a", "value": "1"}, {"type": "cutchat", "start": "1", "end": "3"},
            {"type": "v2SetAuthorNote", "value": "Trigger note.", "valueType": "value", "indent": 0},
        ]))]);
    });
    let revision = store.revision().unwrap();
    let triggered = request(&store, "{{screenwidth}}");
    assert_eq!(run(&mut store, &triggered).unwrap(), InputReply::Failed { name: "cbs.screenwidth".into(), message: None, lua: Default::default() });
    let conversation = store.read_conversation("char-b", "conv-beta", None).unwrap().unwrap().value;
    assert_eq!((store.revision().unwrap(), conversation["message"].as_array().unwrap().len()), (revision, 3));
    assert_eq!((conversation.get("scriptstate"), &conversation["note"]), (None, &json!("")));
}

fn stored_trigger(effects: Value) -> Value { json!({"comment": "", "type": "input", "conditions": [], "effect": effects}) }

fn conversation_key(field: &str) -> String {
    risunest_sync_wire::unit::UnitKey::new(&["conversation", "char-b", "conv-beta", field]).unwrap().as_str().to_owned()
}

#[test]
fn input_trigger_and_user_row_read_the_captured_environment() {
    let (_directory, mut store) = fixture_with(|database| {
        database["botPresets"][0]["aiModel"] = json!("uncaptured");
        database["characters"][0]["triggerscript"] = json!([stored_trigger(json!([
            {"type":"v2SetVar","operator":"=","var":"viewport","valueType":"value","indent":0,
                "value":"{{screen_width}}x{{screen_height}} {{metadata::majorver}} {{trigger_id}}"}
        ]))]);
    });
    let sample = json!({"screenWidth":360,"screenHeight":640,"appVersion":"21.2.0","language":"ko","browserLanguage":"en-US","triggerId":"input-click"});
    let mut said = request(&store, "{{getvar::viewport}} {{metadata::locale}} {{metadata::browserlang}} {{screenheight}} {{triggerid}} {{metadata::modelname}}");
    said.host.cbs = Some(serde_json::from_value(sample).unwrap());
    assert!(matches!(run(&mut store, &said).unwrap(), InputReply::Committed { .. }));
    assert_eq!(rows(&store)[3]["data"], "360x640 21 null ko en-US 640 input-click uncaptured");
}

#[test]
fn the_input_trigger_commits_its_writes_with_the_user_row_in_one_revision() {
    let (_directory, mut store) = fixture_with(|database| {
        database["globalChatVariables"] = json!({"rate":"8", "bonus":"4"});
        database["characters"][0]["chats"][0]["useLocallySetGlobalVariables"] = json!(true);
        database["characters"][0]["chats"][0]["GLGlobalVariables"] = json!({"rate":"2"});
        database["characters"][0]["triggerscript"] = json!([
            stored_trigger(json!([
                {"type": "setvar", "operator": "=", "var": "a", "value": "1"},
                {"type": "v2Calculate", "expression": "$a+@rate+@bonus", "expressionType": "value", "outputVar": "total", "indent": 0},
                {"type": "v2SetCharacterDesc", "value": "Updated", "valueType": "value", "indent": 0},
                {"type": "impersonate", "role": "char", "value": "{{description}}."},
                {"type": "cutchat", "start": "1", "end": "4"},
                {"type": "v2SetAuthorNote", "value": "Trigger note.", "valueType": "value", "indent": 0},
            ])),
            // A `start` trigger does not run for input, so its dialog neither runs nor declines.
            json!({"comment": "", "type": "start", "conditions": [], "effect": [
                {"type": "setvar", "operator": "=", "var": "s", "value": "start"},
                {"type": "v2ShowAlert", "value": "Shown.", "valueType": "value", "indent": 0},
            ]}),
        ]);
    });
    let said = request(&store, "said [{{getvar::a}}] {{description}}");
    let desc = risunest_sync_wire::unit::UnitKey::new(&["character", "char-b", "desc"]).unwrap();
    assert_eq!(run(&mut store, &said).unwrap(), InputReply::Committed { revision: said.expected_revision + 1,
        affected_unit_keys: vec![messages_key(), conversation_key("scriptstate"), conversation_key("note"), desc.as_str().to_owned()],
        emotions: Vec::new(), regex_timeout_notice: false, appended: None, lua: InputLua::default() });
    assert_eq!(store.revision().unwrap(), said.expected_revision + 1);
    let conversation = store.read_conversation("char-b", "conv-beta", None).unwrap().unwrap().value;
    let rows: Vec<_> = conversation["message"].as_array().unwrap().iter()
        .map(|row| (row["role"].clone(), row["data"].clone(), row["chatId"].clone())).collect();
    assert_eq!(rows, [(json!("char"), json!("message-001"), json!("msg-001")), (json!("user"), json!("message-002"), json!("msg-002")),
        (json!("char"), json!("Updated."), json!("id-1")), (json!("user"), json!("said [1] Updated"), json!("id-2"))]);
    assert_eq!(store.read_character("char-b", None).unwrap().unwrap().value["desc"], "Updated");
    assert_eq!(conversation["scriptstate"], json!({"$a": "1", "$total": "7"}));
    assert_eq!(conversation["note"], json!("Trigger note."));

    // A blank input runs no trigger.
    let (_directory, mut store) = fixture_with(|database| {
        database["characters"][0]["chats"][0]["message"].as_array_mut().unwrap().pop();
        database["characters"][0]["triggerscript"] = json!([stored_trigger(json!([
            {"type": "setvar", "operator": "=", "var": "a", "value": "1"},
            {"type": "v2ShowAlert", "value": "Shown.", "valueType": "value", "indent": 0},
        ]))]);
    });
    let blank = request(&store, "");
    assert_eq!(run(&mut store, &blank).unwrap(), InputReply::Committed { revision: blank.expected_revision + 1,
        affected_unit_keys: vec![messages_key()], emotions: Vec::new(), regex_timeout_notice: false,
            appended: Some(AppendedInput { index: 2, message: json!({ "role": "user", "data": "*says nothing*", "name": null, "chatId": "id-1" }) }), lua: InputLua::default() });
    let conversation = store.read_conversation("char-b", "conv-beta", None).unwrap().unwrap().value;
    assert_eq!(conversation["message"][2]["data"], json!("*says nothing*"));
    assert!(conversation.get("scriptstate").is_none());
}

#[test]
fn a_script_that_needs_the_page_or_the_network_is_named_before_any_effect() {
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let value = |kind: &str| json!({"type": kind, "value": "x", "valueType": "value", "outputVar": "out", "indent": 0});
    let cases: Vec<(&str, bool, Value)> = vec![
        ("trigger-effect-v2ShowAlert", false, stored_trigger(json!([value("v2ShowAlert")]))),
        ("trigger-effect-v2GetAlertInput", false, stored_trigger(json!([value("v2GetAlertInput")]))),
        ("trigger-effect-v2GetAlertSelect", false, stored_trigger(json!([value("v2GetAlertSelect")]))),
        ("trigger-effect-showAlert", true, stored_trigger(json!([{"type": "showAlert", "value": "x", "alertType": "normal"}]))),
        ("trigger-effect-runLLM", true, stored_trigger(json!([{"type": "runLLM", "value": "x", "inputVar": "out"}]))),
        ("trigger-effect-v2RunLLM", true, stored_trigger(json!([value("v2RunLLM")]))),
        ("trigger-effect-checkSimilarity", true, stored_trigger(json!([{"type": "checkSimilarity", "source": "a", "value": "b", "inputVar": "out"}]))),
        ("trigger-effect-v2CheckSimilarity", true, stored_trigger(json!([value("v2CheckSimilarity")]))),
        ("lua-host:alertNormal", false, stored_trigger(json!([value("v2SetVar"), {"type": "triggerlua", "code": "alertNormal('x')"}]))),
        ("trigger-effect-v2Tokenize", false, stored_trigger(json!([value("v2Tokenize")]))),
        // Stop ends a wait, and the page saves meanwhile.
        ("trigger-effect-v2Wait", false, stored_trigger(json!([{"type": "v2Wait", "value": "0", "valueType": "value", "indent": 0}]))),
        // So does the pause between the rounds of a loop.
        ("trigger-effect-v2Loop", false, stored_trigger(json!([{"type": "v2Loop", "indent": 0}, {"type": "v2EndIndent", "indent": 1, "endOfLoop": true}]))),
        ("trigger-effect-v2Loop", false, stored_trigger(json!([{"type": "v2LoopNTimes", "value": "2", "valueType": "value", "indent": 0},
            {"type": "v2EndIndent", "indent": 1, "endOfLoop": true}]))),
        ("lua-host:sleep", false, stored_trigger(json!([value("v2SetVar"), {"type": "triggerlua", "code": "function onInput(id) sleep(id, 1):await() end"}]))),
        // The page sends these messages after an interaction, before the text of the submit.
        ("trigger-sends", false, stored_trigger(json!([{"type": "command", "value": "/multisend a|||b"}]))),
        // A `triggercode`-first trigger runs for input whatever its type.
        ("trigger-effect-v2ShowAlert", false, json!({"comment": "", "type": "start", "conditions": [],
            "effect": [{"type": "triggercode", "code": ""}, value("v2ShowAlert")]})),
    ];
    for (name, low_level, trigger) in cases {
        let (_directory, mut store) = fixture_with(|database| {
            database["characters"][0]["lowLevelAccess"] = json!(low_level);
            database["characters"][0]["triggerscript"] = json!([stored_trigger(json!([
                {"type": "setvar", "operator": "=", "var": "first", "value": "1"},
            ])), trigger]);
        });
        let revision = store.revision().unwrap();
        for request in [request(&store, "hello"), with_handlers(&store, "hello", InputPhase::Trigger)] {
            assert_eq!(run(&mut store, &request).unwrap(), InputReply::Interactive { name: Cow::Borrowed(name) }, "{name}");
        }
        let conversation = store.read_conversation("char-b", "conv-beta", None).unwrap().unwrap().value;
        assert_eq!((store.revision().unwrap(), conversation["message"].as_array().unwrap().len()), (revision, 3), "{name}");
        assert!(conversation.get("scriptstate").is_none(), "{name}");
    }
}

fn with_handlers(store: &PersistentStore, text: &str, phase: InputPhase) -> InputRequest {
    let mut request = request(store, text);
    request.host.plugins.edit_input = 1;
    request.phase = phase;
    request
}

#[test]
fn only_the_initial_call_needs_every_plugin_and_handlers_check_their_own_authority() {
    let (_directory, mut store) = fixture();
    let revision = store.revision().unwrap();
    let trigger = with_handlers(&store, "hello {{user}}", InputPhase::Trigger);
    assert_eq!(run(&mut store, &trigger).unwrap(), InputReply::Unchanged { revision, lua: InputLua::default() });
    let handlers = with_handlers(&store, "hello {{user}}", InputPhase::Handlers);
    assert_eq!(run(&mut store, &handlers).unwrap(), InputReply::Chained { text: "hello {{user}}".into() });
    assert_eq!(run(&mut store, &handlers).unwrap_err(), crate::persistent_store::script_access::error("request-id-integrity"));
    let mut replaced = with_handlers(&store, "hello", InputPhase::Handlers);
    replaced.library_identity = "another-library".into();
    assert_eq!(run(&mut store, &replaced).unwrap(), stale("stale-authority"));
    let mut starting = with_handlers(&store, "hello", InputPhase::Trigger);
    starting.host.plugins.settled = false;
    assert_eq!(run(&mut store, &starting).unwrap(), failed("plugins-starting"));
    for (text, phase, reply) in [("hello", InputPhase::Whole, failed("invalid.phase")), ("", InputPhase::Handlers, InputReply::Chained { text: String::new() }),
        ("", InputPhase::Trigger, failed("invalid.phase")), ("", InputPhase::Whole, InputReply::Unchanged { revision, lua: InputLua::default() })] {
        let request = with_handlers(&store, text, phase);
        assert_eq!(run(&mut store, &request).unwrap(), reply, "{text:?} {phase:?}");
    }
    for phase in [InputPhase::Chained, InputPhase::Stopped] {
        let mut request = with_handlers(&store, "hello", phase);
        request.effective_preset_id = "removed".into();
        assert_eq!(run(&mut store, &request).unwrap(), failed("preset"));
    }
    assert_eq!((store.revision().unwrap(), rows(&store).len()), (revision, 3));
}

#[test]
fn a_committed_input_answers_without_the_reads_that_failed() {
    let (directory, mut store) = fixture();
    let state = PersistentStoreState::with_test_store(PersistentStore::open(directory.path()).unwrap());
    let request = request(&store, "hello");
    let reply = run(&mut store, &request).unwrap();
    let revision = store.revision().unwrap();
    let answer = |lease: &str, reply: InputReply| {
        let takeover = serde_json::from_value(json!({ "lease": lease, "document": "page", "reads": [
            { "read": "conversationMetadata", "characterId": "char-b", "conversationId": "conv-beta" }] })).unwrap();
        json!(WithTakeover::new(&state, &state.admit_renderer_operation().unwrap(), Some(takeover), reply, InputReply::committed))
    };
    let lease = format!("snapshot-{}", uuid::Uuid::new_v4());
    let mut taken = answer(&lease, reply.clone());
    let takeover = taken.as_object_mut().unwrap().remove("takeover").unwrap();
    assert_eq!((taken, &takeover["revision"], &takeover["reads"][0]["value"]["value"]["totalMessages"]), (json!(reply), &json!(revision), &json!(4)));
    assert_eq!(answer("no lease name", reply.clone()), json!(reply));
    // Nothing was committed, so there is nothing to take over.
    assert_eq!(answer(&lease, stale("revision")), json!(stale("revision")));
}

#[test]
fn device_maintenance_cancels_before_the_commit() {
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let state = PersistentStoreState::default();
    let (_directory, mut store) = fixture_with(|database| {
        database["characters"][0]["triggerscript"] = json!([stored_trigger(json!([
            {"type": "setvar", "operator": "=", "var": "a", "value": "1"},
            {"type": "triggerlua", "code": "function onInput(id) setDescription(id, 'discard') end"},
        ]))]);
    });
    let request = request(&store, "hello");
    let cancel = Arc::new(AtomicBool::new(false));
    state.cancel_on_device_maintenance(&cancel).unwrap();
    // Start maintenance after preparation as the writer waits for admission.
    lww::BEFORE_COMMIT_ADMISSION.with(|hook| *hook.borrow_mut() = Some(Box::new(move |_| {
        drop(state.acquire_raw_capture().unwrap());
    })));
    let reply = input_in(&mut store, &request, OsEntropy, Arc::new(Fixed(NOW)), &mut || "last".into(), cancel).unwrap();
    assert_eq!(reply, InputReply::Cancelled { emotions: Vec::new() });
    assert_eq!(run(&mut store, &request).unwrap(), reply);
    assert_eq!(store.read_character("char-b", None).unwrap().unwrap().value["desc"], "Beta description");
    assert_eq!(store.revision().unwrap(), request.expected_revision);
    let conversation = store.read_conversation("char-b", "conv-beta", None).unwrap().unwrap().value;
    assert_eq!(conversation["message"].as_array().unwrap().len(), 3);
    assert!(conversation.get("scriptstate").is_none());
}

#[test]
fn the_call_after_the_handlers_runs_the_stage_over_their_text() {
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let (_directory, mut store) = fixture_with(|database| {
        database["characters"][0]["customscript"] = json!([editinput("plugin", "regex")]);
    });
    // Neither a returned `/` nor an empty text is a command or a blank input, and the starting state was already decided.
    for (text, data) in [("/hello [plugin]", "/hello [regex]"), ("", "")] {
        let mut request = with_handlers(&store, text, InputPhase::Chained);
        request.host.plugins.settled = false;
        let InputReply::Committed { revision, .. } = run(&mut store, &request).unwrap() else { panic!("{text:?} not committed") };
        assert_eq!(revision, request.expected_revision + 1);
        let row = rows(&store).pop().unwrap();
        assert_eq!((row["role"].as_str(), row["data"].as_str(), row["time"].as_f64()), (Some("user"), Some(data), Some(NOW)), "{text:?}");
    }

    // A new input trigger in the handler's saved state belongs to the next submit.
    let (_directory, mut store) = fixture_with(|database| {
        database["characters"][0]["triggerscript"] = json!([stored_trigger(json!([
            {"type": "impersonate", "role": "char", "value": "Impersonated."},
        ]))]);
    });
    let request = with_handlers(&store, "hello", InputPhase::Chained);
    assert!(matches!(run(&mut store, &request).unwrap(), InputReply::Committed { .. }));
    assert_eq!(rows(&store).len(), 4);
    assert_eq!(rows(&store)[3]["data"], "hello");
    let next = with_handlers(&store, "again", InputPhase::Trigger);
    assert!(matches!(run(&mut store, &next).unwrap(), InputReply::Committed { .. }));
    assert_eq!(rows(&store)[4]["data"], "Impersonated.");

    // Lua precedes the handlers too. Even an unsupported listener installed by a handler belongs to the next submit.
    let (_directory, mut store) = fixture_with(|database| {
        database["characters"][0]["triggerscript"] = json!([stored_trigger(json!([{"type": "triggerlua", "code": "alertNormal('x')"}]))]);
    });
    let request = with_handlers(&store, "hello", InputPhase::Chained);
    assert!(matches!(run(&mut store, &request).unwrap(), InputReply::Committed { .. }));
    assert_eq!(rows(&store)[3]["data"], "hello");
    let next = with_handlers(&store, "again", InputPhase::Trigger);
    assert_eq!(run(&mut store, &next).unwrap(), InputReply::Interactive { name: "lua-host:alertNormal".into() });
}

#[test]
fn a_stopped_send_keeps_the_module_trigger_and_only_reports_emotions_after_the_handlers() {
    let text = "smile {{getvar::a}}";
    let (_directory, mut store) = fixture_with(|database| {
        database["characters"][0]["emotionImages"] = json!([["calm", "calm.png"], ["happy", "happy.png"]]);
        database["characters"][0]["customscript"] = json!([editinput("^smile x1$", "@@emo happy")]);
        database["characters"][0]["chats"][0]["scriptstate"] = json!({"$a": "x"});
        database["modules"] = json!([{"id": "module-b", "name": "Synthetic", "regex": [], "lorebook": [], "trigger": [
            stored_trigger(json!([
                {"type": "setvar", "operator": "=", "var": "a", "value": "{{getvar::a}}1"},
                {"type": "v2SetReplaceGlobalNote", "value": "Module note.", "valueType": "value", "indent": 0},
                {"type": "impersonate", "role": "char", "value": "Impersonated."},
                {"type": "v2SetAuthorNote", "value": "Trigger note.", "valueType": "value", "indent": 0},
            ])),
        ]}]);
        database["enabledModules"] = json!(["module-b"]);
    });
    let trigger = with_handlers(&store, text, InputPhase::Trigger);
    let revision = trigger.expected_revision + 1;
    let note = risunest_sync_wire::unit::UnitKey::new(&["character", "char-b", "replaceGlobalNote"]).unwrap();
    let committed = InputReply::Committed { revision, affected_unit_keys: vec![messages_key(), conversation_key("scriptstate"),
        conversation_key("note"), note.as_str().to_owned()], emotions: Vec::new(), regex_timeout_notice: false, appended: None, lua: InputLua::default() };
    assert_eq!(run(&mut store, &trigger).unwrap(), committed);
    assert_eq!(run(&mut store, &trigger).unwrap(), committed);
    assert_eq!(store.read_character("char-b", None).unwrap().unwrap().value["replaceGlobalNote"], "Module note.");
    let handlers = with_handlers(&store, text, InputPhase::Handlers);
    assert_eq!(run(&mut store, &handlers).unwrap(), InputReply::Chained { text: text.into() });
    let request = with_handlers(&store, text, InputPhase::Stopped);
    assert_eq!(run(&mut store, &request).unwrap(), InputReply::Cancelled { emotions: vec![("happy".into(), "happy.png".into())] });
    let conversation = store.read_conversation("char-b", "conv-beta", None).unwrap().unwrap().value;
    assert_eq!((store.revision().unwrap(), conversation["message"].as_array().unwrap().len()), (revision, 4));
    assert_eq!(conversation["message"][3]["data"], "Impersonated.");
    assert_eq!(conversation["note"], "Trigger note.");
    assert_eq!(conversation["scriptstate"], json!({"$a": "x1"}));
}

// What the WebView answers for an oracle case's `editinput` handlers (`runScripts`): their text in registration order,
// keeping it for a nullish result, or the first throw's message.
fn page_answer(store: &mut PersistentStore, handlers: &[Value], text: &str, handler_read: &Value) -> String {
    let mut data = text.to_owned();
    for handler in handlers {
        if let Some(message) = handler["throws"].as_str() { return json!({ "ok": false, "message": message }).to_string(); }
        if handler["readDescription"] == true {
            let character = store.read_character("character", None).unwrap().unwrap().value;
            assert_eq!(&json!({"desc": character["desc"]}), handler_read);
        }
        if let Some(value) = handler.get("replaceA") {
            let chat = store.read_conversation("character", "conversation", None).unwrap().unwrap().value;
            let mut state = chat["scriptstate"].clone();
            assert_eq!(&json!({"value": state["$a"], "last": chat["message"].as_array().unwrap().last().unwrap()["data"]}), handler_read);
            state["$a"] = value.clone();
            store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(),
                unit_mutations: Some(vec![lww::UnitMutation::Set {
                    key: risunest_sync_wire::unit::UnitKey::new(&["conversation", "character", "conversation", "scriptstate"]).unwrap(),
                    value: state,
                }]), ..Default::default() }).unwrap();
        }
        if let Some(append) = handler["append"].as_str() { data.push_str(append); }
    }
    if data == text { r#"{"ok":true}"#.into() } else { json!({ "ok": true, "value": data }).to_string() }
}

// The trigger commit, the page serving its handlers over that state, and the rest of the stage over their edits.
fn submit_with_handlers(store: &mut PersistentStore, request: &InputRequest, handlers: &[Value], result: &Value) -> InputReply {
    use super::super::input_host::{exchange, Operations};
    use crate::native_generation::host_port::HostExchange;
    const DOCUMENT: &str = "00000000-0000-0000-0000-000000000001";
    let mut first = request.clone();
    (first.phase, first.host.plugins.edit_input) = (InputPhase::Trigger, handlers.len() as u32);
    let initial = run(store, &first).unwrap();
    let lua = match &initial {
        InputReply::Committed { emotions, lua, .. } => { assert!(emotions.is_empty()); lua }
        InputReply::Unchanged { lua, .. } => lua,
        _ => return initial,
    };
    check_lua(store, &initial, result);
    if let Some(text) = &lua.text { first.text = text.clone(); }
    first.phase = InputPhase::Handlers;
    first.request_id = uuid::Uuid::new_v4().to_string();
    first.expected_revision = store.revision().unwrap();
    let admitted = run(store, &first);
    let operations = Mutex::new(Operations::default());
    let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    let reply = runtime.block_on(async {
        let id = first.request_id.clone();
        let page = async {
            loop {
                match exchange(&operations, &id, DOCUMENT, true, None, None, Some(1000), None).await.unwrap() {
                    HostExchange::Call { id: call, call: payload } => {
                        let sent = json!(payload.as_ref());
                        assert_eq!(sent, json!({ "kind": "script", "mode": "editinput", "text": first.text }));
                        let answer = page_answer(store, handlers, sent["text"].as_str().unwrap(), &result["handlerRead"]);
                        let part = serde_json::from_value(json!({ "id": call, "index": 0, "last": true, "text": answer })).unwrap();
                        exchange(&operations, &id, DOCUMENT, true, Some(call), Some(part), Some(0), None).await.unwrap();
                    }
                    HostExchange::Closed => return,
                    _ => {}
                }
            }
        };
        let admit = || std::future::ready(admitted);
        tokio::join!(super::super::input_host::handlers(&operations, &id, admit), page).0.unwrap()
    });
    let InputReply::Chained { text } = reply else { return reply };
    let mut rest = first;
    rest.expected_revision = store.revision().unwrap();
    (rest.request_id, rest.phase, rest.text) = (uuid::Uuid::new_v4().to_string(), InputPhase::Chained, text);
    run(store, &rest).unwrap()
}

fn check_lua(store: &PersistentStore, reply: &InputReply, result: &Value) {
    let Some(expected) = result.get("lua") else { return };
    let sent = json!(reply);
    assert_eq!(sent.get("text"), expected.get("text"), "{reply:?}");
    // TypeScript shows the message of each error.
    for field in ["luaInputTriggerNotice", "luaInputNotice"] {
        let shown = sent[field]["errors"].as_array().map(|errors| errors.iter().map(|error| &error["message"]).collect::<Vec<_>>());
        assert_eq!(shown, expected.get(field).map(|notice| vec![&notice["message"]]), "{field}: {reply:?}");
    }
    let character = store.read_character("character", None).unwrap().unwrap().value;
    let conversation = store.read_conversation("character", "conversation", None).unwrap().unwrap().value;
    let root = store.read_root(None).unwrap().value;
    assert_eq!(character["desc"], expected["desc"]);
    assert_eq!(conversation["localLore"], expected["localLore"]);
    assert_eq!(root["personas"][0]["personaPrompt"], expected["personaPrompt"]);
}

// The committed input stage oracle (`benchmarks/rust-core-oracles/input-stage.oracle.test.ts`): over the records TS stored for
// each case, the command stores the rows, chat variables and records TypeScript stored and reports the emotions it recorded,
// or fails as the case names.
#[test]
fn every_oracle_case_stores_what_the_typescript_stage_stored() {
    use sha2::{Digest, Sha256};
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let cases = include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/../tests/fixtures/rust-core/input/stage.cases.json"));
    let expected: Value = serde_json::from_slice(include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"),
        "/../tests/fixtures/rust-core/input/stage.expected.json"))).unwrap();
    let digest: String = Sha256::digest(cases).iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(expected["fixtureSha256"].as_str(), Some(digest.as_str()), "the expected file is stale");
    let cases: Value = serde_json::from_slice(cases).unwrap();
    let (cases, recorded) = (cases["cases"].as_array().unwrap(), expected["cases"].as_array().unwrap());
    assert_eq!(cases.len(), recorded.len());
    let base = &recorded[0]["result"]["database"]["root"];
    let mut refused = 0;
    for (case, recorded) in cases.iter().zip(recorded) {
        let id = case["id"].as_str().unwrap();
        assert_eq!(recorded["id"], case["id"]);
        let (result, view) = (&recorded["result"], &recorded["result"]["database"]);
        let mut root = view.get("root").cloned().unwrap_or_else(|| {
            let mut root = base.clone();
            for (key, value) in view["rootChanges"]["set"].as_object().unwrap() { root[key] = value.clone(); }
            for key in view["rootChanges"]["removed"].as_array().unwrap() { root.as_object_mut().unwrap().remove(key.as_str().unwrap()); }
            root
        });
        let mut character = view["character"].clone();
        character["chats"] = json!([view["conversation"]]);
        root["characters"] = json!([character]);
        root["botPresets"] = json!([view["preset"]]);
        let lists = cbs_stored_rows(&root.to_string()) || cbs_stored_rows(&case.to_string());
        if !lists { add_unread(&mut root["characters"][0]["chats"][0]["message"]); }
        let given: std::collections::HashSet<&str> = view["conversation"]["message"].as_array().unwrap().iter()
            .filter_map(|row| row["chatId"].as_str()).collect();
        let (_directory, mut store) = stored(root);
        let mut request = request(&store, case["text"].as_str().unwrap());
        (request.character_id, request.conversation_id, request.effective_preset_id) = ("character".into(), "conversation".into(), "preset-a".into());
        request.history_window = case.get("window").map(|window| HistoryWindowRequest { multiplier: window["multiplier"].as_f64().unwrap() });
        request.host.regex_excluded = case["startupExclusions"].as_array().is_some_and(|list| list.contains(&json!("regex")));
        let mut expected_rows = result["rows"].clone();
        let handlers = case["plugins"].as_array().map_or(&[][..], Vec::as_slice);
        let late = case["latePlugins"].as_array().map_or(&[][..], Vec::as_slice);
        if !handlers.is_empty() || !late.is_empty() {
            // TypeScript called the handlers in registration order, up to the first that threw.
            let thrown = handlers.iter().position(|handler| handler.get("throws").is_some()).map_or(handlers.len(), |index| index + 1);
            let called: Vec<&Value> = handlers[..thrown].iter().chain(late).map(|handler| &handler["name"]).collect();
            assert_eq!(result["calls"], json!(called), "{id}");
        }
        if !late.is_empty() {
            // Accepted difference: a handler registered after the command started is not called.
            let suffix: String = late.iter().map(|handler| handler["append"].as_str().unwrap()).collect();
            let row = expected_rows.as_array_mut().unwrap().last_mut().unwrap();
            row["data"] = json!(row["data"].as_str().unwrap().strip_suffix(suffix.as_str()).expect("TypeScript called the late handler"));
        }
        let reply = if handlers.is_empty() {
            let reply = run(&mut store, &request).unwrap();
            check_lua(&store, &reply, result);
            reply
        } else {
            submit_with_handlers(&mut store, &request, handlers, result)
        };
        if let Some(name) = case["decline"].as_str() {
            assert_eq!(reply, failed(name), "{id}");
            refused += 1;
            continue;
        }
        let emotions = match (reply, result["rejected"].as_str()) {
            (InputReply::Committed { emotions, regex_timeout_notice, .. }, None) => {
                assert_eq!(regex_timeout_notice, id == "limit-skip", "{id}");
                emotions
            }
            // A throwing handler ends the submit with its text. The trigger commit stands.
            (InputReply::Failed { name, message: Some(message), .. }, Some(rejected)) if name == "plugin" && message == rejected => Vec::new(),
            (reply, rejected) => panic!("{id}: {reply:?}, TypeScript rejected {rejected:?}"),
        };
        let mut conversation = store.read_conversation("character", "conversation", None).unwrap().unwrap().value;
        if !lists { take_unread(&mut conversation["message"], &view["conversation"]["message"]); }
        let mut rows: Vec<Value> = conversation["message"].as_array().unwrap().iter().map(|row| {
            let mut row = row.clone();
            if let Some(chat_id) = row.get("chatId").and_then(Value::as_str) {
                if !given.contains(chat_id) { row["chatId"] = json!({"new": true}); }
            }
            row
        }).collect();
        if id == "plugin-after-trigger-window" {
            // TS resolves the text from its open window. Native reads the value the handler just saved.
            let mut native = rows.pop().unwrap();
            let mut window = expected_rows.as_array_mut().unwrap().pop().unwrap();
            assert_eq!(window.as_object_mut().unwrap().remove("data"), Some(json!("Hello [1]")));
            assert_eq!(native.as_object_mut().unwrap().remove("data"), Some(json!("Hello [h]")));
            assert_eq!(native, window, "{id}");
        }
        assert_eq!(Value::Array(rows), expected_rows, "{id}");
        if let Some(records) = result.get("records") {
            let character = store.read_character("character", None).unwrap().unwrap().value;
            for field in ["desc", "replaceGlobalNote", "globalLore"] {
                assert_eq!(character.get(field), records.get(field), "{id}: {field}");
            }
            let root = store.read_root(None).unwrap().value;
            assert_eq!(root["personas"][0]["personaPrompt"], records["personaPrompt"], "{id}");
        }
        assert_eq!(conversation.get("scriptstate").cloned().unwrap_or(Value::Null), result["scriptstate"], "{id}");
        assert_eq!(conversation.get("note").cloned().unwrap_or(Value::Null), result["note"], "{id}");
        assert_eq!(json!(emotions), result["emotions"], "{id}");
        let errors = if id == "lua-handler-errors" { json!(["input boom", "edit boom"]) } else { json!([]) };
        assert_eq!(result["errors"], errors, "{id}");
    }
    assert_eq!(refused, 1);
}

#[test]
fn an_input_that_cannot_run_is_refused_before_any_effect() {
    type Case = (&'static str, fn(&mut Value), fn(&mut InputRequest));
    let cases: [Case; 4] = [
        ("plugins-starting", |_| {}, |request| request.host.plugins.settled = false),
        ("character-type", |database| database["characters"][0]["type"] = json!("group"), |_| {}),
        ("preset", |_| {}, |request| request.effective_preset_id = "preset-missing".into()),
        ("history-window", |_| {}, |request| request.history_window = Some(HistoryWindowRequest { multiplier: 0.5 })),
    ];
    for (name, change, adjust) in cases {
        let (_directory, mut store) = fixture_with(|database| {
            database["characters"][0]["triggerscript"] = json!([stored_trigger(json!([
                {"type": "setvar", "operator": "=", "var": "first", "value": "1"},
            ]))]);
            change(database);
        });
        let revision = store.revision().unwrap();
        let mut request = request(&store, "hello");
        adjust(&mut request);
        assert_eq!(run(&mut store, &request).unwrap(), failed(name), "{name}");
        assert_eq!((store.revision().unwrap(), rows(&store).len()), (revision, 3), "{name}");
    }
}
