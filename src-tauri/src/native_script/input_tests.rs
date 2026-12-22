use super::*;
use crate::native_generation::operation::{Start, Target as GenerationTarget};
use crate::persistent_store::{lww, WorkingSetCommit};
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
        cbs: None, regex_excluded: false, plugins: InputPlugins { settled: true, edit_input: 0 } }
}

fn request(store: &PersistentStore, text: &str) -> InputRequest {
    InputRequest { request_id: uuid::Uuid::new_v4().to_string(), character_id: "char-b".into(), conversation_id: "conv-beta".into(),
        expected_revision: store.revision().unwrap(), library_identity: store.library_identity().unwrap(),
        binding_authority: store.lww_binding_authority().unwrap(), effective_preset_id: "preset-beta".into(), text: text.into(),
        history_window: None, host: host(), phase: InputPhase::Whole }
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
        cbs: None, plugins: InputPlugins { settled: true, edit_input: 0 } });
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
    assert_eq!(reply, InputReply::Committed { revision: request.expected_revision + 1, affected_unit_keys: vec![messages_key()],
        emotions: Vec::new(), lua: InputLua::default() });
    assert_eq!(store.revision().unwrap(), request.expected_revision + 1);
    let rows = rows(&store);
    assert_eq!(rows.len(), 4);
    assert_eq!(serde_json::to_string(&rows[3]).unwrap(),
        r#"{"role":"user","data":"hi Fixture User","time":1765000000123,"name":null,"chatId":"id-1"}"#);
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
            affected_unit_keys: vec![messages_key()], emotions: Vec::new(), lua: InputLua::default() });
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
        emotions: Vec::new(), lua: InputLua::default() });
    let rows = rows(&store);
    assert_eq!(serde_json::to_string(&rows[1]).unwrap(),
        r#"{"role":"char","data":"message-001","time":1700000000001,"chatId":"id-1"}"#);
    assert_eq!(rows[3]["chatId"], json!("id-2"));
    assert_eq!(rows[0]["chatId"], json!("msg-000"));
    let characters = json!([rows[1].to_string()]);
    let users = json!([rows[0].to_string(), rows[2].to_string()]);
    assert_eq!(rows[3]["data"], format!("{characters}|{users}"));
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
    assert_eq!(json!(reply), json!({ "kind": "committed", "revision": first.expected_revision + 1,
        "affectedUnitKeys": [key.as_str()], "emotions": [], "text": "draft:updated", "luaInputTriggerNotice": { "kind": "error" } }));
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
    for code in ["listenEdit('editInput', function(id, text) return false end)", "error('initialization failed')"] {
        let (_directory, mut store) = lua_card(code);
        let first = request(&store, "draft");
        let reply = run(&mut store, &first).unwrap();
        assert!(matches!(reply, InputReply::Failed { .. }), "{code}: {reply:?}");
        assert_eq!(run(&mut store, &first).unwrap(), reply);
        assert_eq!(store.revision().unwrap(), first.expected_revision);
        assert_eq!(rows(&store).len(), 3);
    }
}

#[test]
fn input_lua_revision_change_after_the_listener_is_terminal() {
    let (directory, mut store) = lua_card("listenEdit('editInput', function(id, text) return text .. '!' end)");
    let first = request(&store, "draft");
    let mut other = PersistentStore::open(directory.path()).unwrap();
    // The user row draws its ID after Lua and before the store validates the staged revision.
    let reply = input_in(&mut store, &first, OsEntropy, Arc::new(Fixed(NOW)), &mut || {
        other.commit(&WorkingSetCommit { expected_revision: first.expected_revision,
            unit_mutations: Some(vec![lww::UnitMutation::Set {
                key: risunest_sync_wire::unit::UnitKey::new(&["root", "language"]).unwrap(), value: json!("ko"),
            }]), ..Default::default() }).unwrap();
        "new-id".into()
    }, Arc::new(AtomicBool::new(false))).unwrap();
    assert_eq!(json!(reply), json!({"kind":"stale", "reason":"revision-after-lua", "text":"draft!"}));
    assert_eq!(run(&mut store, &first).unwrap(), reply);
    assert_eq!(rows(&store).len(), 3);
}

#[test]
fn a_moved_or_owned_target_ends_stale_without_writing() {
    let (_directory, mut store) = fixture();
    let moved = request(&store, "late");
    store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(),
        unit_mutations: Some(vec![lww::UnitMutation::Set {
            key: risunest_sync_wire::unit::UnitKey::new(&["root", "language"]).unwrap(), value: json!("ko"),
        }]), ..Default::default() }).unwrap();
    let revision = store.revision().unwrap();
    assert_eq!(run(&mut store, &moved).unwrap(), InputReply::Stale { reason: "revision".into(), lua: Default::default() });

    let mut replaced = request(&store, "late");
    replaced.library_identity = "another-library".into();
    assert_eq!(run(&mut store, &replaced).unwrap(), InputReply::Stale { reason: "stale-authority".into(), lua: Default::default() });
    assert_eq!((store.revision().unwrap(), rows(&store).len()), (revision, 3));

    let ticket = store.generation_reserve(GenerationTarget { character_id: "char-b".into(), conversation_id: "conv-beta".into(),
        expected_revision: revision, library_identity: store.library_identity().unwrap(),
        binding_authority: store.lww_binding_authority().unwrap() }).unwrap();
    assert!(matches!(store.generation_start(&ticket).unwrap(), Start::Started { .. }));
    let owned = request(&store, "during generation");
    assert_eq!(run(&mut store, &owned).unwrap(), InputReply::Stale { reason: "protected-target".into(), lua: Default::default() });
    assert_eq!((store.revision().unwrap(), rows(&store).len()), (revision, 3));
}

#[test]
fn a_bound_store_queues_the_appended_rows_for_publication() {
    use crate::persistent_store::sync_selection::{SwitchBindingRequest, SyncTarget};
    let (_directory, mut store) = fixture();
    let target = SyncTarget::External("synthetic-repository".into());
    let before = store.lww_binding_state().unwrap();
    let inspection_id = store.register_lww_binding_inspection(before.target_authority, &target, "synthetic-account/repository",
        "synthetic-library").unwrap();
    let authority = store.switch_lww_binding(&SwitchBindingRequest {
        initial_publication: false,
        header: lww::Header { binding_authority: before.target_authority, request_id: uuid::Uuid::new_v4().to_string() },
        expected_selection_epoch: before.selection_epoch, target, inspection_id: Some(inspection_id),
    }).unwrap().target_authority;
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
    let plain = request(&store, "{{lorebook}}");
    assert_eq!(run(&mut store, &plain).unwrap(), InputReply::Failed { name: "cbs.lorebook".into(), message: None, lua: Default::default() });
    assert_eq!((store.revision().unwrap(), rows(&store).len()), (revision, 3));

    // The input trigger's writes go with the user row or not at all.
    let (_directory, mut store) = fixture_with(|database| {
        database["characters"][0]["triggerscript"] = json!([stored_trigger(json!([
            {"type": "setvar", "operator": "=", "var": "a", "value": "1"}, {"type": "cutchat", "start": "1", "end": "3"},
            {"type": "v2SetAuthorNote", "value": "Trigger note.", "valueType": "value", "indent": 0},
        ]))]);
    });
    let revision = store.revision().unwrap();
    let triggered = request(&store, "{{lorebook}}");
    assert_eq!(run(&mut store, &triggered).unwrap(), InputReply::Failed { name: "cbs.lorebook".into(), message: None, lua: Default::default() });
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
    for key in ["modelname", "unknown"] {
        let mut invalid = request(&store, &format!("{{{{metadata::{key}}}}}"));
        invalid.host.cbs = Some(serde_json::from_value(sample.clone()).unwrap());
        assert_eq!(run(&mut store, &invalid).unwrap(), failed("cbs.metadata"));
        assert_eq!(store.revision().unwrap(), invalid.expected_revision);
    }
    let mut said = request(&store, "{{getvar::viewport}} {{metadata::locale}} {{metadata::browserlang}} {{screenheight}} {{triggerid}}");
    said.host.cbs = Some(serde_json::from_value(sample).unwrap());
    assert!(matches!(run(&mut store, &said).unwrap(), InputReply::Committed { .. }));
    assert_eq!(rows(&store)[3]["data"], "360x640 21 null ko en-US 640 input-click");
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
                {"type": "v2Wait", "value": "0", "valueType": "value", "indent": 0},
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
        emotions: Vec::new(), lua: InputLua::default() });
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
        affected_unit_keys: vec![messages_key()], emotions: Vec::new(), lua: InputLua::default() });
    let conversation = store.read_conversation("char-b", "conv-beta", None).unwrap().unwrap().value;
    assert_eq!(conversation["message"][2]["data"], json!("*says nothing*"));
    assert!(conversation.get("scriptstate").is_none());
}

#[test]
fn every_trigger_admission_decline_is_named_before_any_effect() {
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
        ("lua-std:collectgarbage", false, stored_trigger(json!([value("v2SetVar"), {"type": "triggerlua", "code": "collectgarbage('count')"}]))),
        ("trigger-effect-v2Tokenize", false, stored_trigger(json!([value("v2Tokenize")]))),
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
            assert_eq!(run(&mut store, &request).unwrap(), InputReply::Declined { name: Cow::Borrowed(name) }, "{name}");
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
fn only_the_initial_call_can_decline_and_handlers_check_their_own_authority() {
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
    assert_eq!(run(&mut store, &starting).unwrap(), declined("plugins-starting"));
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
fn device_maintenance_interrupts_the_wait() {
    let state = PersistentStoreState::default();
    let cancel = Arc::new(AtomicBool::new(false));
    state.cancel_on_device_maintenance(&cancel).unwrap();
    let waiting = budget(cancel);
    let result = wait(40_000, &waiting, |slice| {
        assert!(slice < Duration::from_secs(30), "a single sleep blocks the mobile cleanup deadline");
        assert!(waiting.check().is_ok(), "slept again after maintenance");
        drop(state.acquire_raw_capture().unwrap());
    });
    assert!(matches!(result, Err(StageError::Cancelled)));
}

#[test]
fn device_maintenance_cancels_before_the_commit() {
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let state = PersistentStoreState::default();
    let (_directory, mut store) = fixture_with(|database| {
        database["characters"][0]["triggerscript"] = json!([stored_trigger(json!([
            {"type": "setvar", "operator": "=", "var": "a", "value": "1"},
            {"type": "v2Wait", "value": "0", "valueType": "value", "indent": 0},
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
        database["characters"][0]["triggerscript"] = json!([stored_trigger(json!([{"type": "triggerlua", "code": "collectgarbage('count')"}]))]);
    });
    let request = with_handlers(&store, "hello", InputPhase::Chained);
    assert!(matches!(run(&mut store, &request).unwrap(), InputReply::Committed { .. }));
    assert_eq!(rows(&store)[3]["data"], "hello");
    let next = with_handlers(&store, "again", InputPhase::Trigger);
    assert_eq!(run(&mut store, &next).unwrap(), declined("lua-std:collectgarbage"));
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
        conversation_key("note"), note.as_str().to_owned()], emotions: Vec::new(), lua: InputLua::default() };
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
    for field in ["text", "luaInputTriggerNotice", "luaInputNotice"] {
        assert_eq!(sent.get(field), expected.get(field), "{field}: {reply:?}");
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
// or declines as the case names.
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
    let mut declined = 0;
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
            assert_eq!(reply, InputReply::Declined { name: Cow::Owned(name.to_owned()) }, "{id}");
            declined += 1;
            continue;
        }
        let emotions = match (reply, result["rejected"].as_str()) {
            (InputReply::Committed { emotions, .. }, None) => emotions,
            // A throwing handler ends the submit with its text. The trigger commit stands.
            (InputReply::Failed { name, message: Some(message), .. }, Some(rejected)) if name == "plugin" && message == rejected => Vec::new(),
            (reply, rejected) => panic!("{id}: {reply:?}, TypeScript rejected {rejected:?}"),
        };
        let conversation = store.read_conversation("character", "conversation", None).unwrap().unwrap().value;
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
    assert_eq!(declined, 1);
}

#[test]
fn every_decline_is_decided_before_any_effect() {
    fn nested(depth: usize) -> Value { (0..depth).fold(json!(0), |inner, _| json!([inner])) }
    type Case = (&'static str, Box<dyn Fn(&mut Value)>, Box<dyn Fn(&mut InputRequest)>);
    let none = || -> Box<dyn Fn(&mut Value)> { Box::new(|_| {}) };
    let keep = || -> Box<dyn Fn(&mut InputRequest)> { Box::new(|_| {}) };
    let cases: Vec<Case> = vec![
        ("command", none(), Box::new(|request| request.text = "/echo hi".into())),
        ("plugins-starting", none(), Box::new(|request| request.host.plugins.settled = false)),
        ("character-type", Box::new(|database| database["characters"][0]["type"] = json!("group")), keep()),
        ("preset", none(), Box::new(|request| request.effective_preset_id = "preset-missing".into())),
        ("history-limit", Box::new(|database| {
            let rows = database["characters"][0]["chats"][0]["message"].as_array_mut().unwrap();
            let template = rows[0].clone();
            for index in rows.len()..=MAX_HISTORY_ROWS {
                let mut row = template.clone();
                row["chatId"] = json!(format!("row-{index}"));
                rows.push(row);
            }
        }), keep()),
        ("history-window", none(), Box::new(|request| request.history_window = Some(HistoryWindowRequest { multiplier: 0.5 }))),
    ];
    let mut covered = Vec::new();
    for (name, edit, adjust) in cases {
        let (_directory, mut store) = fixture_with(|database| edit(database));
        let (revision, count) = (store.revision().unwrap(), store.read_conversation_metadata("char-b", "conv-beta", None)
            .unwrap().unwrap().value.total_messages);
        let mut request = request(&store, "hello");
        adjust(&mut request);
        assert_eq!(run(&mut store, &request).unwrap(), InputReply::Declined { name: Cow::Borrowed(name) }, "{name}");
        assert_eq!(store.revision().unwrap(), revision, "{name}");
        assert_eq!(store.read_conversation_metadata("char-b", "conv-beta", None).unwrap().unwrap().value.total_messages, count, "{name}");
        covered.push(name);
    }
    // The store already refuses a record deeper than the stage reads, so the read that declines as `records` is shown
    // on the reader itself.
    let deep = json!({ "deepSetting": nested(PREPARATION_LIMITS.max_depth + 8) });
    assert!(ir(&deep, &budget(Arc::new(AtomicBool::new(false)))).is_err());
    covered.push("records");
    covered.sort_unstable();
    covered.dedup();
    let mut names = DECLINES.to_vec();
    names.sort_unstable();
    assert_eq!(covered, names);
}

fn probe_assets(name: &str, count: usize) -> Value {
    (0..count).map(|index| json!([format!("{name}_{index:06}"), format!("assets/{index:064x}.png"), "png"])).collect()
}

// Throwaway probe. Never merged.
#[test]
fn bounds_probe_input_assets() {
    for (character, emotions, module) in [(5_000, 0, 0), (50_000, 0, 0), (100_000, 0, 0), (200_000, 0, 0), (400_000, 0, 0), (0, 100_000, 0), (0, 0, 100_000), (0, 0, 400_000)] {
        let (_directory, mut store) = fixture_with(|database| {
            database["characters"][0]["additionalAssets"] = probe_assets("asset", character);
            database["characters"][0]["emotionImages"] = probe_assets("emotion", emotions);
            database["modules"] = json!([{"id": "probe", "name": "Probe", "description": "", "namespace": "probe", "assets": probe_assets("module", module)}]);
            database["enabledModules"] = json!(["probe"]);
        });
        let request = request(&store, "a text {{char}}");
        let started = std::time::Instant::now();
        let result = run(&mut store, &request).map(|_| ()).map_err(|error| format!("{error:?}"));
        println!("BOUNDS input {character} {emotions} {module}: {result:?} {:?}", started.elapsed());
    }
}
