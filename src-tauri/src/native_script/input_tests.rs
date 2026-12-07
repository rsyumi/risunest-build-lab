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
        regex_excluded: false, plugins: InputPlugins { settled: true, edit_input: 0 } }
}

fn request(store: &PersistentStore, text: &str) -> InputRequest {
    InputRequest { request_id: uuid::Uuid::new_v4().to_string(), character_id: "char-b".into(), conversation_id: "conv-beta".into(),
        expected_revision: store.revision().unwrap(), library_identity: store.library_identity().unwrap(),
        binding_authority: store.lww_binding_authority().unwrap(), effective_preset_id: "preset-beta".into(), text: text.into(),
        history_window: None, host: host(), phase: InputPhase::Whole }
}

fn run(store: &mut PersistentStore, request: &InputRequest) -> StoreResult<InputReply> {
    let mut next = 0;
    input_in(store, request, Tape::new(vec![0.25; 64]), Arc::new(Fixed(NOW)), &mut || { next += 1; format!("id-{next}") })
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
        plugins: InputPlugins { settled: true, edit_input: 0 } });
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
        emotions: Vec::new() });
    assert_eq!(store.revision().unwrap(), request.expected_revision + 1);
    let rows = rows(&store);
    assert_eq!(rows.len(), 4);
    assert_eq!(serde_json::to_string(&rows[3]).unwrap(),
        r#"{"role":"user","data":"hi Fixture User","time":1765000000123,"name":null,"chatId":"id-1"}"#);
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
    assert_eq!(run(&mut store, &request_after_user).unwrap(), InputReply::Unchanged { revision: request_after_user.expected_revision });
    assert_eq!(rows(&store).len(), 3);

    let after_char = |use_say_nothing: Option<bool>| fixture_with(move |database| {
        database["characters"][0]["chats"][0]["message"].as_array_mut().unwrap().pop();
        if let Some(value) = use_say_nothing { database["useSayNothing"] = json!(value); }
    });
    for setting in [None, Some(true)] {
        let (_directory, mut store) = after_char(setting);
        let request = request(&store, "");
        assert_eq!(run(&mut store, &request).unwrap(), InputReply::Committed { revision: request.expected_revision + 1,
            affected_unit_keys: vec![messages_key()], emotions: Vec::new() });
        let rows = rows(&store);
        assert_eq!(rows.len(), 3);
        assert_eq!(serde_json::to_string(&rows[2]).unwrap(), r#"{"role":"user","data":"*says nothing*","name":null,"chatId":"id-1"}"#);
    }
    let (_directory, mut store) = after_char(Some(false));
    let request = request(&store, "");
    assert_eq!(run(&mut store, &request).unwrap(), InputReply::Unchanged { revision: request.expected_revision });
    assert_eq!(rows(&store).len(), 2);
}

#[test]
fn a_window_gives_its_rows_without_an_id_one_in_the_same_commit() {
    let (_directory, mut store) = fixture_with(|database| {
        database["googleClaudeTokenizing"] = json!(true);
        let row = database["characters"][0]["chats"][0]["message"][1].as_object_mut().unwrap();
        row.remove("chatId");
    });
    let mut request = request(&store, "next");
    request.history_window = Some(HistoryWindowRequest { multiplier: 1.0 });
    let reply = run(&mut store, &request).unwrap();
    assert_eq!(reply, InputReply::Committed { revision: request.expected_revision + 1, affected_unit_keys: vec![messages_key()],
        emotions: Vec::new() });
    let rows = rows(&store);
    assert_eq!(serde_json::to_string(&rows[1]).unwrap(),
        r#"{"role":"char","data":"message-001","time":1700000000001,"chatId":"id-1"}"#);
    assert_eq!(rows[3]["chatId"], json!("id-2"));
    assert_eq!(rows[0]["chatId"], json!("msg-000"));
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
    changed.text = "other".into();
    assert_eq!(run(&mut store, &changed).unwrap_err(), crate::persistent_store::script_access::error("request-id-integrity"));
    assert_eq!(rows(&store).len(), 4);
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
    assert_eq!(run(&mut store, &moved).unwrap(), InputReply::Stale { reason: "revision".into() });

    let mut replaced = request(&store, "late");
    replaced.library_identity = "another-library".into();
    assert_eq!(run(&mut store, &replaced).unwrap(), InputReply::Stale { reason: "stale-authority".into() });
    assert_eq!((store.revision().unwrap(), rows(&store).len()), (revision, 3));

    let ticket = store.generation_reserve(GenerationTarget { character_id: "char-b".into(), conversation_id: "conv-beta".into(),
        expected_revision: revision, library_identity: store.library_identity().unwrap(),
        binding_authority: store.lww_binding_authority().unwrap() }).unwrap();
    assert!(matches!(store.generation_start(&ticket).unwrap(), Start::Started { .. }));
    let owned = request(&store, "during generation");
    assert_eq!(run(&mut store, &owned).unwrap(), InputReply::Stale { reason: "protected-target".into() });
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
    assert_eq!(run(&mut store, &plain).unwrap(), InputReply::Failed { name: "cbs.lorebook".into(), message: None });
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
    assert_eq!(run(&mut store, &triggered).unwrap(), InputReply::Failed { name: "cbs.lorebook".into(), message: None });
    let conversation = store.read_conversation("char-b", "conv-beta", None).unwrap().unwrap().value;
    assert_eq!((store.revision().unwrap(), conversation["message"].as_array().unwrap().len()), (revision, 3));
    assert_eq!((conversation.get("scriptstate"), &conversation["note"]), (None, &json!("")));
}

fn stored_trigger(effects: Value) -> Value { json!({"comment": "", "type": "input", "conditions": [], "effect": effects}) }

fn conversation_key(field: &str) -> String {
    risunest_sync_wire::unit::UnitKey::new(&["conversation", "char-b", "conv-beta", field]).unwrap().as_str().to_owned()
}

#[test]
fn the_input_trigger_commits_its_writes_with_the_user_row_in_one_revision() {
    let (_directory, mut store) = fixture_with(|database| {
        database["characters"][0]["triggerscript"] = json!([
            stored_trigger(json!([
                {"type": "setvar", "operator": "=", "var": "a", "value": "1"},
                {"type": "impersonate", "role": "char", "value": "Impersonated."},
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
    let said = request(&store, "said [{{getvar::a}}]");
    assert_eq!(run(&mut store, &said).unwrap(), InputReply::Committed { revision: said.expected_revision + 1,
        affected_unit_keys: vec![messages_key(), conversation_key("scriptstate"), conversation_key("note")], emotions: Vec::new() });
    assert_eq!(store.revision().unwrap(), said.expected_revision + 1);
    let conversation = store.read_conversation("char-b", "conv-beta", None).unwrap().unwrap().value;
    let rows: Vec<_> = conversation["message"].as_array().unwrap().iter()
        .map(|row| (row["role"].clone(), row["data"].clone(), row["chatId"].clone())).collect();
    assert_eq!(rows, [(json!("char"), json!("message-001"), json!("msg-001")), (json!("user"), json!("message-002"), json!("msg-002")),
        (json!("char"), json!("Impersonated."), json!("id-1")), (json!("user"), json!("said [1]"), json!("id-2"))]);
    assert_eq!(conversation["scriptstate"], json!({"$a": "1"}));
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
        affected_unit_keys: vec![messages_key()], emotions: Vec::new() });
    let conversation = store.read_conversation("char-b", "conv-beta", None).unwrap().unwrap().value;
    assert_eq!(conversation["message"][2]["data"], json!("*says nothing*"));
    assert!(conversation.get("scriptstate").is_none());
}

#[test]
fn every_trigger_admission_decline_is_named_before_any_effect() {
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
        ("trigger-effect-v2SetCharacterDesc", false, stored_trigger(json!([value("v2SetCharacterDesc")]))),
        ("trigger-effect-triggerlua", false, stored_trigger(json!([value("v2SetVar"), {"type": "triggerlua", "code": ""}]))),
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
        let request = request(&store, "hello");
        assert_eq!(run(&mut store, &request).unwrap(), InputReply::Declined { name: Cow::Borrowed(name) }, "{name}");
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

// The `handlers` call's admission, which `input_host` runs before the handlers.
fn admit(store: &mut PersistentStore, request: &InputRequest) -> InputReply {
    match run_request(store, request, Tape::new(vec![0.25; 64]), Arc::new(Fixed(NOW)), &mut || "id".into()).unwrap() {
        Outcome::Reply(reply) => reply,
        Outcome::Unresolved { .. } => panic!("unresolved"),
    }
}

#[test]
fn the_handlers_call_decides_the_declines_and_writes_nothing() {
    let (_directory, mut store) = fixture();
    let revision = store.revision().unwrap();
    let request = with_handlers(&store, "hello {{user}}", InputPhase::Handlers);
    assert_eq!(admit(&mut store, &request), InputReply::Chained { text: "hello {{user}}".into() });
    assert_eq!((store.revision().unwrap(), rows(&store).len()), (revision, 3));
    let mut starting = with_handlers(&store, "hello", InputPhase::Handlers);
    starting.host.plugins.settled = false;
    assert_eq!(admit(&mut store, &starting), InputReply::Declined { name: Cow::Borrowed("plugins-starting") });
    // Handlers run only through the `handlers` call, and only for an input that is not blank.
    for (text, phase, reply) in [("hello", InputPhase::Whole, failed("invalid.phase")), ("", InputPhase::Handlers, failed("invalid.phase")),
        ("", InputPhase::Whole, InputReply::Unchanged { revision })] {
        let request = with_handlers(&store, text, phase);
        assert_eq!(admit(&mut store, &request), reply, "{text:?} {phase:?}");
    }

    // TypeScript runs a trigger that runs for input before the handlers, so the handlers call declines it; a trigger of
    // another type does not run for input and the handlers are served.
    let setvar = json!({"type": "setvar", "operator": "=", "var": "a", "value": "1"});
    let with_handlers_declined = InputReply::Declined { name: Cow::Borrowed("trigger-with-handlers") };
    for (trigger, reply) in [
        (stored_trigger(json!([setvar.clone()])), with_handlers_declined.clone()),
        (json!({"comment": "", "type": "start", "conditions": [], "effect": [{"type": "triggercode", "code": ""}, setvar.clone()]}),
            with_handlers_declined),
        (json!({"comment": "", "type": "output", "conditions": [], "effect": [setvar]}), InputReply::Chained { text: "hello".into() }),
    ] {
        let (_directory, mut store) = fixture_with(|database| {
            database["characters"][0]["triggerscript"] = json!([trigger]);
        });
        let revision = store.revision().unwrap();
        let request = with_handlers(&store, "hello", InputPhase::Handlers);
        assert_eq!(admit(&mut store, &request), reply);
        let conversation = store.read_conversation("char-b", "conv-beta", None).unwrap().unwrap().value;
        assert_eq!((store.revision().unwrap(), conversation.get("scriptstate")), (revision, None));
    }
}

#[test]
fn the_call_after_the_handlers_runs_the_stage_over_their_text() {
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

    // A trigger that runs for input and appeared between the two calls declines this one, and nothing is written.
    let (_directory, mut store) = fixture_with(|database| {
        database["characters"][0]["triggerscript"] = json!([stored_trigger(json!([
            {"type": "impersonate", "role": "char", "value": "Impersonated."},
        ]))]);
    });
    let revision = store.revision().unwrap();
    let request = with_handlers(&store, "hello", InputPhase::Chained);
    assert_eq!(run(&mut store, &request).unwrap(), InputReply::Declined { name: Cow::Borrowed("trigger-with-handlers") });
    assert_eq!((store.revision().unwrap(), rows(&store).len()), (revision, 3));
}

#[test]
fn a_stopped_send_returns_the_emotions_and_writes_nothing() {
    let (_directory, mut store) = fixture_with(|database| {
        database["characters"][0]["emotionImages"] = json!([["calm", "calm.png"], ["happy", "happy.png"]]);
        database["characters"][0]["customscript"] = json!([editinput("smile", "@@emo happy")]);
    });
    let revision = store.revision().unwrap();
    let request = with_handlers(&store, "smile", InputPhase::Stopped);
    assert_eq!(run(&mut store, &request).unwrap(), InputReply::Cancelled { emotions: vec![("happy".into(), "happy.png".into())] });
    assert_eq!((store.revision().unwrap(), rows(&store).len()), (revision, 3));
}

// What the WebView answers for an oracle case's `editinput` handlers (`runScripts`): their text in registration order,
// keeping it for a nullish result, or the first throw's message.
fn page_answer(handlers: &[Value], text: &str) -> String {
    let mut data = text.to_owned();
    for handler in handlers {
        if let Some(message) = handler["throws"].as_str() { return json!({ "ok": false, "message": message }).to_string(); }
        if let Some(append) = handler["append"].as_str() { data.push_str(append); }
    }
    if data == text { r#"{"ok":true}"#.into() } else { json!({ "ok": true, "value": data }).to_string() }
}

// A submit with `handlers`: the `handlers` call with a document serving `answer`, then the call over their text.
fn submit_with_handlers(store: &mut PersistentStore, request: &InputRequest, handlers: usize, answer: &str) -> InputReply {
    use super::super::input_host::{exchange, Operations};
    use crate::native_generation::host_port::HostExchange;
    const DOCUMENT: &str = "00000000-0000-0000-0000-000000000001";
    let mut first = request.clone();
    (first.phase, first.host.plugins.edit_input) = (InputPhase::Handlers, handlers as u32);
    let operations = Mutex::new(Operations::default());
    let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    let reply = runtime.block_on(async {
        let id = first.request_id.clone();
        let page = async {
            loop {
                match exchange(&operations, &id, DOCUMENT, true, None, None, Some(1000), None).await.unwrap() {
                    HostExchange::Call { id: call, .. } => {
                        let part = serde_json::from_value(json!({ "id": call, "index": 0, "last": true, "text": answer })).unwrap();
                        exchange(&operations, &id, DOCUMENT, true, Some(call), Some(part), Some(0), None).await.unwrap();
                    }
                    HostExchange::Closed => return,
                    _ => {}
                }
            }
        };
        let admit = || std::future::ready(run_request(store, &first, Tape::new(vec![0.25; 64]), Arc::new(Fixed(NOW)),
            &mut || String::from("id")));
        tokio::join!(super::super::input_host::handlers(&operations, &id, admit), page).0.unwrap()
    });
    let InputReply::Chained { text } = reply else { return reply };
    let mut rest = request.clone();
    (rest.request_id, rest.phase, rest.text) = (uuid::Uuid::new_v4().to_string(), InputPhase::Chained, text);
    run(store, &rest).unwrap()
}

// The committed input stage oracle (`benchmarks/rust-core-oracles/input-stage.oracle.test.ts`): over the records TS stored for
// each case, the command stores the rows and chat variables the TypeScript stage stored and reports the emotions it recorded,
// or declines as the case names.
#[test]
fn every_oracle_case_stores_what_the_typescript_stage_stored() {
    use sha2::{Digest, Sha256};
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
        let reply = if handlers.is_empty() { run(&mut store, &request).unwrap() } else {
            submit_with_handlers(&mut store, &request, handlers.len(), &page_answer(handlers, &request.text))
        };
        if let Some(name) = case["decline"].as_str() {
            assert_eq!(reply, InputReply::Declined { name: Cow::Owned(name.to_owned()) }, "{id}");
            declined += 1;
            continue;
        }
        let emotions = match (reply, result["rejected"].as_str()) {
            (InputReply::Committed { emotions, .. }, None) => emotions,
            // A throwing handler ends the submit with its text, and nothing is written.
            (InputReply::Failed { name, message: Some(message) }, Some(rejected)) if name == "plugin" && message == rejected => Vec::new(),
            (reply, rejected) => panic!("{id}: {reply:?}, TypeScript rejected {rejected:?}"),
        };
        let conversation = store.read_conversation("character", "conversation", None).unwrap().unwrap().value;
        let rows: Vec<Value> = conversation["message"].as_array().unwrap().iter().map(|row| {
            let mut row = row.clone();
            if let Some(chat_id) = row.get("chatId").and_then(Value::as_str) {
                if !given.contains(chat_id) { row["chatId"] = json!({"new": true}); }
            }
            row
        }).collect();
        assert_eq!(Value::Array(rows), expected_rows, "{id}");
        assert_eq!(conversation.get("scriptstate").cloned().unwrap_or(Value::Null), result["scriptstate"], "{id}");
        assert_eq!(conversation.get("note").cloned().unwrap_or(Value::Null), result["note"], "{id}");
        assert_eq!(json!(emotions), result["emotions"], "{id}");
        assert_eq!(result["errors"], json!([]), "{id}");
    }
    assert_eq!(declined, 3);
}

#[test]
fn every_decline_is_decided_before_any_effect() {
    fn nested(depth: usize) -> Value { (0..depth).fold(json!(0), |inner, _| json!([inner])) }
    type Case = (&'static str, Box<dyn Fn(&mut Value)>, Box<dyn Fn(&mut InputRequest)>);
    let none = || -> Box<dyn Fn(&mut Value)> { Box::new(|_| {}) };
    let keep = || -> Box<dyn Fn(&mut InputRequest)> { Box::new(|_| {}) };
    let trigger = |value: Value| -> Box<dyn Fn(&mut Value)> {
        Box::new(move |database| database["characters"][0]["triggerscript"] = json!([value.clone()]))
    };
    let cases: Vec<Case> = vec![
        ("command", none(), Box::new(|request| request.text = "/echo hi".into())),
        ("plugins-starting", none(), Box::new(|request| request.host.plugins.settled = false)),
        ("lua", trigger(json!({"comment": "", "type": "manual", "conditions": [], "effect": [{"type": "triggerlua", "code": ""}]})), keep()),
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
        ("trigger-with-handlers", trigger(stored_trigger(json!([]))),
            Box::new(|request| (request.host.plugins.edit_input, request.phase) = (1, InputPhase::Handlers))),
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
    assert!(records(&deep, &json!({}), &json!({}), &json!({}), Vec::new(), 0, None, &budget()).is_err());
    covered.push("records");
    covered.sort_unstable();
    covered.dedup();
    let mut names = DECLINES.to_vec();
    names.sort_unstable();
    assert_eq!(covered, names);
}
