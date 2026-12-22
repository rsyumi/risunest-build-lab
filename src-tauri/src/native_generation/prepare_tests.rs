use crate::native_generation::{cbs::{Draws, Entropy, HostCapture}, inputs::{OllamaIntent, PreparationError, PreparationSnapshot},
    operation::Target, prepare::{prepare_ollama, prepare_ollama_with, PreparedOllamaTurn, PreparedSend}};
use crate::persistent_store::{PersistentStore, WorkingSetCommit, RootMutation, ConversationMutation};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub(crate) fn cases() -> Value {
    serde_json::from_str(include_str!("../../../tests/fixtures/native-generation/ollama-text.json")).unwrap()
}

/// Compare the persisted rows, allowing fresh UUIDs only where the oracle assigned new IDs.
pub(crate) fn assert_stored_rows(stored: &[Value], expected: &Value, original: &[Value], id: &str) {
    let known: std::collections::BTreeSet<_> = original.iter().filter_map(|row| row["chatId"].as_str()).collect();
    let expected = expected.as_array().unwrap_or_else(|| panic!("{id}: no stored rows"));
    assert_eq!(stored.len(), expected.len(), "{id}");
    let mut drawn = std::collections::BTreeSet::new();
    for (stored, expected) in stored.iter().zip(expected) {
        let (mut stored, mut expected) = (stored.clone(), expected.clone());
        if expected["chatId"].as_str().is_some_and(|chat| !known.contains(chat)) {
            let chat = stored["chatId"].as_str().unwrap_or_else(|| panic!("{id}: a message without its assigned ID: {stored}"));
            assert!(uuid::Uuid::parse_str(chat).is_ok_and(|uuid| uuid.get_version_num() == 4 && uuid.hyphenated().to_string() == chat), "{id}: {chat}");
            assert!(!known.contains(chat) && drawn.insert(chat.to_owned()), "{id}: {chat}");
            (stored["chatId"], expected["chatId"]) = (Value::Null, Value::Null);
        }
        assert_eq!(stored, expected, "{id}");
    }
}

// The history once the send stores `plan`'s message edits over the rows it read.
fn messages_after(rows: &[Value], plan: &crate::native_generation::preparation_effects::PreparedVariablePlan) -> Vec<Value> {
    let mut rows = rows.to_vec();
    if let Some(edits) = &plan.messages {
        assert_eq!(edits.base_count, rows.len());
        rows.splice(edits.start..edits.start + edits.delete_count, edits.rows.iter().cloned());
    }
    rows
}

// `plan` with the IDs of the messages it appends (rows whose ID the history it read lacks) masked, and those IDs.
fn without_appended_ids(plan: &crate::native_generation::preparation_effects::PreparedVariablePlan, original: &[Value])
    -> (crate::native_generation::preparation_effects::PreparedVariablePlan, Vec<String>)
{
    let known: std::collections::BTreeSet<_> = original.iter().filter_map(|row| row["chatId"].as_str()).collect();
    let (mut plan, mut drawn) = (plan.clone(), Vec::new());
    for row in plan.messages.iter_mut().flat_map(|edits| edits.rows.iter_mut()) {
        if let Some(chat) = row["chatId"].as_str().filter(|chat| !known.contains(chat)).map(str::to_owned) {
            drawn.push(chat);
            row["chatId"] = Value::Null;
        }
    }
    (plan, drawn)
}

// The refusal a trigger row meets before reservation, as its `decline` names it. The `decline` of another row names a
// decline of the prompt machine's literal replay (`crates/core/prompt/src/machine.rs`), and the route prepares that row.
// An `effect` decline names a write TS's next save normalizes, which the route stores as that save does.
pub(crate) fn route_decline(case: &Value) -> Option<&str> {
    case["decline"].as_str().filter(|name| case["observeTriggers"] == true && *name != "effect")
}

// The admission that reserves a send, without what it hands the owner.
fn admitted(snapshot: &PreparationSnapshot) -> Result<(), PreparationError> {
    crate::native_generation::prepare::admit_ollama(snapshot).map(|_| ())
}

// The failure the owned run of a reserved send ends with and the phase it leaves, or what happened instead.
fn owned_failure(store: &mut PersistentStore, intent: &OllamaIntent)
    -> Result<(PreparationError, crate::native_generation::operation::Phase), String> {
    use crate::native_generation::service::{self, PreparedGeneration};
    let ticket = service::reserve_ollama(store, intent).map_err(|error| format!("reservation: {error:?}"))?;
    match service::prepare_reserved_ollama(store, &ticket).unwrap() {
        PreparedGeneration::Failed { error, status } => Ok((error, status.phase)),
        PreparedGeneration::Ready { .. } => Err("ready".into()),
        PreparedGeneration::Existing(status) => Err(format!("existing: {:?}", status.phase)),
    }
}

fn merge(base: &Value, patch: &Value) -> Value {
    let mut result = base.clone();
    if let Some(patch) = patch.as_object() { for (key, value) in patch { result[key] = value.clone(); } }
    result
}

pub(super) fn unsupported_start_command() -> Value {
    json!([{"comment":"","type":"start","conditions":[],"effect":[{"type":"command","value":"/setvar key=ran yes | /trigger mark"}]}])
}

pub(crate) fn database(case: &Value) -> Value {
    let fixture = cases();
    let mut root = merge(&fixture["root"], &case["root"]);
    let mut character = merge(&fixture["character"], &case["character"]);
    let mut conversation = merge(&fixture["conversation"], &case["conversation"]);
    conversation["message"] = case.get("messages").unwrap_or(&fixture["messages"]).clone();
    character["chats"] = json!([conversation]);
    root["characters"] = json!([character]);
    root["botPresets"] = json!([merge(&fixture["preset"], &case["preset"])]);
    root
}

pub(crate) fn stored(database: &Value) -> (tempfile::TempDir, PersistentStore, OllamaIntent) {
    let directory = tempfile::tempdir().unwrap();
    let mut store = PersistentStore::open(directory.path()).unwrap();
    let mut root = database.clone();
    let characters = root.as_object_mut().unwrap().remove("characters").unwrap();
    let presets = root.as_object_mut().unwrap().remove("botPresets").unwrap();
    let stage = store.replace_begin().unwrap();
    store.replace_put_root(&stage.staging_id, &root).unwrap();
    store.replace_put_presets(&stage.staging_id, presets.as_array().unwrap()).unwrap();
    store.replace_add_characters(&stage.staging_id, characters.as_array().unwrap()).unwrap();
    store.replace_commit(&stage.staging_id, Some(0)).unwrap();
    let intent = OllamaIntent { effective_preset_id: "preset-a".into(), mode: Default::default(), host: None, history_window: None, target: Target {
        character_id: "character".into(), conversation_id: "conversation".into(),
        expected_revision: store.revision().unwrap(), library_identity: store.library_identity().unwrap(),
        binding_authority: store.lww_binding_authority().unwrap(),
    }};
    (directory, store, intent)
}

fn now() -> u64 {
    u64::try_from(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis()).unwrap()
}

fn unsupported_output_cut() -> Value {
    json!({"comment":"","type":"output","conditions":[],"effect":[
        {"type":"v2CutChat","start":"0","startType":"value","end":"1","endType":"value","indent":0}
    ]})
}

// Inputs the route refuses, with the refusal name.
fn route_refusals() -> Vec<(Value, &'static str)> {
    let cut = unsupported_output_cut();
    let request = json!({"comment":"","type":"request","conditions":[],"effect":[
        {"type":"v2SplitString","source":"one,two","sourceType":"value","delimiter":"/,/","delimiterType":"regex",
            "outputVar":"parts","indent":0}
    ]});
    vec![
        (json!({"preset":{"aiModel":"xcustom:::missing"}}), "model"),
        (json!({"preset":{"aiModel":"xcustom:::other"},"root":{"customModels":[{"id":"xcustom:::other","format":17}]}}), "model"),
        (json!({"preset":{"regex":[{"type":"editoutput","in":"x","out":"y"}]}}), "regex.host"),
        // The host records whether to include preset and module regex.
        (json!({"preset":{"regex":[{"type":"editprocess","in":"x","out":"y"}]}}), "regex.host"),
        (json!({"character":{"customscript":[{"type":"editprocess","in":"x","out":"y"}]}}), "regex.host"),
        // Regex splitting in a request trigger requires the TS route.
        (json!({"character":{"triggerscript":[request]}}), "triggers"),
        (json!({"root":{"useStreaming":true},"character":{"triggerscript":[cut]}}), "triggers"),
        (json!({"character":{"triggerscript":[cut]}}), "triggers"),
        // TS runs a trigger led by `triggercode` in every mode, with that effect doing nothing; the route leaves it to TS.
        (json!({"character":{"triggerscript":[{"comment":"","type":"manual","conditions":[],"effect":[{"type":"triggercode","code":"synthetic"}]}]}}), "triggers"),
        (json!({"root":{"plugins":[{"name":"synthetic-enabled-plugin","enabled":true,"version":"3.0"}]}}), "plugins"),
        (json!({"root":{"enabledModules":["active"],"modules":[{"id":"active","trigger":[request]}]}}), "triggers"),
        (json!({"root":{"useStreaming":true,"enabledModules":["active"],"modules":[{"id":"active","trigger":[cut]}]}}), "triggers"),
        (json!({"root":{"hypaV3":true},"character":{"supaMemory":true}}), "memory-local-embedding"),
        (json!({"character":{"additionalText":"embedding text"}}), "memory-local-embedding"),
        (json!({"preset":{"seperateModelsForAxModels":true,"seperateModels":{"model":"unwired-target"}}}), "model"),
        (json!({"preset":{"fallbackModels":{"model":["unwired-target"]}}}), "model"),
        (json!({"root":{"banCharacterset":["NotAScript"]}}), "banCharacterset"),

    ]
}

// A persona as the shared fixture stores it.
fn persona(id: &str, name: Value, prompt: Value) -> Value {
    json!({"id":id,"name":name,"personaPrompt":prompt,"note":"","icon":""})
}

// Refusals the admission makes from the stored records, with the refusal name.
fn machine_refusals() -> Vec<(Value, &'static str)> {
    vec![
        (json!({"preset":{"fallbackModels":{"model":["","unwired-target"]}}}), "model"),
        (json!({"character":{"additionalText":"embedding text"}}), "memory-local-embedding"),
    ]
}

// Declines only a run reaches, which end the owned send failed, with the decline name.
fn run_failures() -> Vec<(Value, &'static str)> {
    vec![
        // These runs have no page capture.
        (json!({"character":{"exampleMessage":"<START>\n{{char}}: {{screenwidth}}"}}), "cbs.screenwidth"),
        (json!({"preset":{"mainPrompt":"{{screenheight}}"}}), "cbs.screenheight"),
        (json!({"conversation":{"note":"{{metadata::version}}"}}), "cbs.metadata"),
        (json!({"preset":{"globalNote":"{{time}}"}}), "cbs.local-time"),
        (json!({"character":{"firstMessage":"{{date::YYYY}}"}}), "cbs.local-time"),
        (json!({"preset":{"bias":[["{{screenwidth}}",1]]}}), "cbs.screenwidth"),
        // A registered history lookup the Send route does not yet serve.
        (json!({"preset":{"mainPrompt":"{{previouschatlog::0}}"}}), "cbs"),
    ]
}

// Authored ChatML without a header fails the same parser validation as regular ChatML input.
fn machine_failures() -> Vec<(Value, &'static str)> {
    vec![(json!({"preset":{"promptTemplate":[{"type":"chatML","text":"No header."}]}}), "promptTemplate.chatML")]
}

// A stored conversation without `fmIndex`, which the shared fixture always has.
fn without_greeting_index(patch: &Value) -> Value {
    let mut database = database(patch);
    database["characters"][0]["chats"][0].as_object_mut().unwrap().remove("fmIndex").unwrap();
    database
}

// The snapshot with the host capture the Send oracle recorded for a case that pins a time zone, and the `Date.now()` and
// `Math.random()` values the case pins in the TS oracles.
fn pinned(case: &Value, mut snapshot: PreparationSnapshot) -> (PreparationSnapshot, Draws) {
    let draws = case["random"].as_array().map(|values| values.iter().map(|value| value.as_f64().unwrap()).collect());
    snapshot.host = recorded_host(case);
    (snapshot, Draws::Pinned(Entropy { now: case["now"].as_f64(), draws }))
}

fn prepare_pinned(snapshot: &PreparationSnapshot, draws: &Draws) -> Result<PreparedOllamaTurn, PreparationError> {
    prepare_ollama_with(snapshot, draws).result.map(PreparedSend::turn)
}

// `captureNativeHost()` as the Send oracle (`benchmarks/rust-core-oracles/prompt.oracle.test.ts`) recorded it in the
// time zone and at the clock the case pins.
pub(crate) fn recorded_host(case: &Value) -> Option<HostCapture> {
    let expected: Value = serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/prompt/ollama-text.expected.json")).unwrap();
    let recorded = expected["cases"].as_array().unwrap().iter().find(|entry| entry["id"] == case["id"]).unwrap();
    assert_eq!(case["timeZone"].is_string(), recorded["result"]["host"].is_object(), "{}", case["id"]);
    recorded["result"].get("host").map(|host| serde_json::from_value(host.clone()).unwrap())
}

fn prepare_case(case: &Value) -> Value {
    let (_directory, mut store, intent) = stored(&database(case));
    let (snapshot, draws) = pinned(case, store.generation_preparation_snapshot(&intent).unwrap());
    serde_json::to_value(prepare_pinned(&snapshot, &draws).unwrap()).unwrap()
}

#[test]
fn native_preparation_reads_the_selected_records_without_writes_or_loss() {
    let data = database(&json!({}));
    let (_directory, mut store, intent) = stored(&data);
    let root = store.read_root(None).unwrap().value;
    let preset = store.read_preset("preset-a", None).unwrap().unwrap().value;
    let character = store.read_character("character", None).unwrap().unwrap().value;
    let conversation = store.read_conversation("character", "conversation", None).unwrap().unwrap().value;
    let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
    assert_eq!(snapshot.history.revision, intent.target.expected_revision);
    assert_eq!(snapshot.root, root);
    assert_eq!(snapshot.preset, preset);
    assert_eq!(snapshot.history.character, character);
    assert_eq!(snapshot.history.messages, conversation["message"].as_array().unwrap().clone());
    let prepared = prepare_ollama(&snapshot).unwrap();
    assert_eq!(prepared.messages.first().unwrap().content, "Synthetic main.");
    assert_eq!(prepared.messages.last().unwrap().content, "Synthetic author note.");
    assert_eq!(prepared.last_memory, Some(Some(json!("NewChat"))));
    assert_eq!(store.revision().unwrap(), intent.target.expected_revision);
    assert_eq!(store.read_root(None).unwrap().value, root);
    assert_eq!(store.read_conversation("character", "conversation", None).unwrap().unwrap().value, conversation);
    let count: i64 = store.device_store().unwrap().connection().query_row(
        "SELECT count(*) FROM device_settings WHERE key='native-generation-journal-v1'", [], |row| row.get(0)).unwrap();
    assert_eq!(count, 0);
}

#[test]
fn inlay_emotion_supplies_default_instructions_when_missing_from_the_card() {
    let mut data = database(&json!({"character":{"viewScreen":"emotion","inlayViewScreen":true,
        "emotionImages":[["happy","assets/happy.png"],["sad","assets/sad.png"]]}}));
    data["characters"][0].as_object_mut().unwrap().remove("newGenData");
    let (_directory, mut store, intent) = stored(&data);
    let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
    let prepared = prepare_ollama(&snapshot).unwrap();
    assert!(prepared.messages.iter().any(|message| message.role == "system"
        && message.content.contains(r#"<Emotion="Agree"> List of commands: happy, sad"#)), "missing default emotion instructions");
    assert!(store.read_character("character", None).unwrap().unwrap().value.get("newGenData").is_none());
}

#[test]
fn preset_defaults_and_protected_values_override_stale_mirrors() {
    let (_directory, mut store, intent) = stored(&database(&json!({})));
    let mut snapshot = store.generation_preparation_snapshot(&intent).unwrap();
    snapshot.root["aiModel"] = json!("wrong-root-model");
    snapshot.root["mainPrompt"] = json!("{{inactive-root-mirror}}");
    snapshot.root["maxContext"] = json!(1);
    snapshot.preset.as_object_mut().unwrap().remove("maxContext");
    let prepared = prepare_ollama(&snapshot).unwrap();
    assert_eq!(prepared.max_context.as_u64(), Some(4000));
    assert_eq!(prepared.messages[0].content, "Synthetic main.");
    snapshot.root["doNotChangeFallbackModels"] = json!(true);
    snapshot.root["protectedPresetValues"] = json!({"fallbackModels":{"model":["active-protected-fallback"]}});
    assert_eq!(prepare_ollama(&snapshot).unwrap_err(), PreparationError::Unsupported("model".into()));
}

#[test]
fn the_selected_persona_is_the_one_a_load_selects() {
    let (_directory, mut store, intent) = stored(&database(&json!({})));
    let mut snapshot = store.generation_preparation_snapshot(&intent).unwrap();
    snapshot.root["username"] = json!("Root user");
    for (selected, user) in [(None, "Synthetic user"), (Some(json!("persona-missing")), "Synthetic user"), (Some(json!(1)), "Bound user"),
        (Some(json!(-1)), "Root user"), (Some(json!(0.5)), "Root user"), (Some(json!(true)), "Root user")] {
        match &selected {
            Some(value) => snapshot.root["selectedPersona"] = value.clone(),
            None => { snapshot.root.as_object_mut().unwrap().remove("selectedPersona"); }
        }
        assert_eq!(prepare_ollama(&snapshot).unwrap().user_name, user, "{selected:?}");
    }
    // `checkPersonaBinded()` binds the persona whose ID is strictly equal to `bindedPersona`; stored IDs are strings, so
    // another value binds none.
    snapshot.root["selectedPersona"] = json!(0);
    for (binded, user) in [(json!("persona-b"), "Bound user"), (json!(5), "Synthetic user"), (json!(true), "Synthetic user"),
        (json!(["persona-b"]), "Synthetic user"), (json!({"id":"persona-b"}), "Synthetic user")] {
        snapshot.history.conversation["bindedPersona"] = binded.clone();
        assert_eq!(prepare_ollama(&snapshot).unwrap().user_name, user, "{binded}");
    }
}

#[test]
fn special_tokens_text_limits_and_insufficient_context_are_observable_errors() {
    let tokenizer = |code: &str| PreparationError::Tokenizer(code.into());
    for (data, expected) in [
        ("<|endoftext|>".to_owned(), tokenizer("disallowed_special_token")),
        (format!("<|endoftext|>{}x", " ".repeat(900_001)), tokenizer("disallowed_special_token")),
        // Text at the counter's 1 MiB input and at the longest whitespace run its encoder takes is counted.
        ("x".repeat(1_048_576), PreparationError::ContextLimit),
        ("x".repeat(1_048_577), tokenizer("aggregate_input_limit_exceeded")),
        (format!("a{}x", " ".repeat(900_000)), PreparationError::ContextLimit),
        (format!("a{}x", " ".repeat(900_001)), tokenizer("tokenizer_regex_limit")),
    ] {
        let case = json!({"messages":[{"role":"user","data":data,"chatId":"bounded"}]});
        let (_directory, mut store, intent) = stored(&database(&case));
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        assert_eq!(prepare_ollama(&snapshot).unwrap_err(), expected);
        assert_eq!(store.revision().unwrap(), intent.target.expected_revision);
    }
    let (_directory, mut store, intent) = stored(&database(&json!({"preset":{"maxContext":1}})));
    let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
    assert_eq!(prepare_ollama(&snapshot).unwrap_err(), PreparationError::ContextLimit);
}

#[test]
fn preparation_requires_captured_revision_identity_and_existing_preset() {
    let (_directory, mut store, intent) = stored(&database(&json!({})));
    let mut missing = intent.clone(); missing.effective_preset_id = "missing".into();
    assert!(store.generation_preparation_snapshot(&missing).is_err());
    let mut stale = intent.clone(); stale.target.library_identity = "other".into();
    assert!(store.generation_preparation_snapshot(&stale).is_err());
    stale = intent.clone(); stale.target.binding_authority = (intent.target.binding_authority.0 + 1).into();
    assert!(store.generation_preparation_snapshot(&stale).is_err());
    store.commit(&WorkingSetCommit { expected_revision: intent.target.expected_revision,
        root: Some(json!({"unrelated": true})), ..Default::default() }).unwrap();
    assert!(store.generation_preparation_snapshot(&intent).is_err());
}

#[test]
fn preparation_lease_keeps_root_preset_character_and_history_from_one_revision() {
    let (directory, mut store, intent) = stored(&database(&json!({})));
    let mut writer = PersistentStore::open(directory.path()).unwrap();
    let lease = store.acquire_revision(intent.target.expected_revision).unwrap().lease;
    let before = store.generation_preparation_at_lease(&intent, &lease).unwrap();
    let mut preset = before.preset.clone(); preset["mainPrompt"] = json!("Changed main.");
    let mut character = before.history.character.clone(); character["desc"] = json!("Changed description.");
    writer.commit(&WorkingSetCommit { expected_revision: intent.target.expected_revision,
        root_mutations: Some(vec![RootMutation::Set { key: "additionalPrompt".into(), value: json!("Changed extra.") }]),
        replace_presets: Some(vec![preset]), character: Some(character),
        conversations: Some(vec![ConversationMutation::ReplaceRange {
            character_id: "character".into(), conversation_id: "conversation".into(), start: 0, delete_count: 1,
            messages: vec![json!({"role":"user","data":"Changed history.","chatId":"message-a"})],
            conversation: None, configured_index: None, patch: None,
        }]), ..Default::default() }).unwrap();
    let pinned = store.generation_preparation_at_lease(&intent, &lease).unwrap();
    assert_eq!(pinned.root, before.root); assert_eq!(pinned.preset, before.preset);
    assert_eq!(pinned.history.character, before.history.character);
    assert_eq!(pinned.history.messages, before.history.messages);
    store.release_revision(&lease).unwrap();
    let mut current = intent; current.target.expected_revision = store.revision().unwrap();
    let current = store.generation_preparation_snapshot(&current).unwrap();
    assert_eq!(current.root["additionalPrompt"], "Changed extra.");
    assert_eq!(current.preset["mainPrompt"], "Changed main.");
    assert_eq!(current.history.character["desc"], "Changed description.");
    assert_eq!(current.history.messages[0]["data"], "Changed history.");
}

#[test]
fn prepared_cases_cover_reset_trimming_defaults_and_inactive_settings() {
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    // `every_ollama_case_prepares_what_the_recorded_send_sent` pins the refusal of the rows the route refuses.
    for case in cases()["cases"].as_array().unwrap().iter().filter(|case| route_decline(case).is_none()) {
        let prepared = prepare_case(case);
        assert!(prepared["inputTokens"].as_u64().unwrap() <= prepared["maxContext"].as_u64().unwrap(), "{}", case["id"]);
        if case["id"] == "history-reset" {
            assert!(!prepared["messages"].to_string().contains("earlier"));
            assert!(!prepared["messages"].to_string().contains("greeting"));
        }
        if case["id"] == "history-reset" || case["id"] == "ignored-disabled-identities" {
            let messages = prepared["messages"].to_string();
            assert!(!messages.contains("Ignored"));
            assert!(messages.contains("Selected own answer."));
            assert!(messages.contains("Selected question."));
        }
        if case["id"] == "first-trim" { assert_ne!(prepared["lastMemory"], "NewChat"); }
        if case["id"] == "missing-preset-defaults" {
            assert_eq!(prepared["maxContext"], 4000); assert_eq!(prepared["outputTokens"], 500);
        }
        // The final trim keeps U+0085, and the CBS escapes are unescaped after the token recheck.
        if case["id"] == "alternate-unicode" {
            assert!(prepared["messages"].as_array().unwrap().iter().any(|message| message["role"] == "user"
                && message["content"] == "\u{d569}\u{c131} \u{1f98a} \u{85} {escaped}"), "{}", prepared["messages"]);
        }
    }
}

#[test]
fn effective_unsupported_options_are_rejected_before_any_reservation() {
    use crate::native_generation::service::{self, GenerationError};
    let patches = route_refusals();
    for (patch, expected) in patches {
        let (_directory, mut store, intent) = stored(&database(&patch));
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        assert_eq!(prepare_ollama(&snapshot).unwrap_err(), PreparationError::Unsupported(expected.into()), "{patch}");
        assert_eq!(store.revision().unwrap(), intent.target.expected_revision);
    }
    let (_directory, mut store, intent) = stored(&database(&json!({
        "root":{"ollamaURL":"https://stale@host.invalid"},
        "preset":{"fallbackModels":{"model":["gpt4o","ollama-hosted"]}}
    })));
    assert!(matches!(service::reserve_ollama(&mut store, &intent),
        Err(GenerationError::Preparation(PreparationError::Unsupported(name))) if name == "requestBuild"),
        "invalid hosted fallback must decline before reservation");
    assert!(service::active_generations(&store).unwrap().is_empty());
    assert_eq!(store.revision().unwrap(), intent.target.expected_revision);
    assert!(matches!(store.generation_preview_snapshot(&intent, true),
        Err(GenerationError::Preparation(PreparationError::Unsupported(name))) if name == "requestBuild"),
        "preview must also decline the invalid hosted fallback");
    let (_directory, mut store, intent) = stored(&database(&json!({"root":{"banCharacterset":["Hangul"]}})));
    assert!(matches!(store.generation_preview_snapshot(&intent, true),
        Err(GenerationError::Preparation(PreparationError::Unsupported(name))) if name == "banCharacterset"),
        "banned scripts must still decline preview");
    assert_eq!(store.revision().unwrap(), intent.target.expected_revision);
}

#[test]
fn response_features_decline_before_the_reservation() {
    use crate::native_generation::service::{self, GenerationError};
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    // A page that can serve in-script images may still lack the post-reply image adapter.
    let legacy = json!({"timeZone":{"transitions":[[0,0]],"end":8_640_000_000_000_000_i64},
        "regexExcluded":false,"pageCalls":true,"emotionMiniLM":true});
    let image_host = merge(&legacy, &json!({"imageView":true}));
    for (patch, name) in [
        (json!({"root":{"useStreaming":true},"character":{"triggerscript":[{"type":"manual","conditions":[],"effect":[
            {"type":"triggerlua","code":"listenEdit('editOutput', function(id, text) return text .. alertInput(id, 'suffix'):await() end)"}
        ]}]}}), "lua-host:alertInput"),
        (json!({"character":{"triggerscript":[{"comment":"","type":"output","conditions":[],"effect":[
            {"type":"v2SetVar","operator":"=","var":"width","valueType":"value","value":"{{screenwidth}}","indent":0}
        ]}]}}), "triggers"),
        (json!({"character":{"lowLevelAccess":true,"triggerscript":[{"comment":"","type":"output","conditions":[],"effect":[
            {"type":"extractRegex","value":"text","regex":"(","flags":"","result":"$0","inputVar":"out"}
        ]}]}}), "triggers"),
        (json!({"conversation":{"scriptstate":{"$gate":"{{screenwidth}}"}},"character":{"triggerscript":[
            {"comment":"","type":"output","conditions":[{"type":"var","var":"gate","operator":"=","value":"800"}],
             "effect":[{"type":"v2StopTrigger"}]}
        ]}}), "triggers"),
        (json!({"character":{"triggerscript":[{"comment":"","type":"output","conditions":[],"effect":[
            {"type":"v2DeclareLocalVar","var":"constructor","value":"x","valueType":"value","indent":0}
        ]}]}}), "triggers"),
        (json!({"preset":{"aiModel":"claude-sonnet-4-6"},"root":{"claudeBatching":true,"useStreaming":false,
            "modules":[{"id":"tool","mcp":{"url":"internal:dice"}}],"enabledModules":["tool"]}}), "tools.loop"),
        (json!({"root":{"autoContinueMinTokens":1,"useStreaming":true},"conversation":{"rerollRecovery":{
            "phase":"generating","attemptId":"synthetic-reroll","startIndex":2,"responseCount":1,
            "original":[{"role":"char","data":"Synthetic original reply.","chatId":"original"}],
            "firstOutput":{"id":"message-c","offset":0},
            "outputs":{"message-c":{"role":"char","data":"Synthetic generated reply.","chatId":"message-c"}}
        }}}), "autoContinue.reroll"),
        (json!({"root":{"igpPrompt":"<|im_start|>user {{screenwidth}}"}}), "cbs"),
        (json!({"root":{"openAIKey":"synthetic"},"preset":{"aiModel":"gpt4o","jsonSchemaEnabled":true,"extractJson":"{{axmodel}}"}}), "cbs"),
        (json!({"root":{"openAIKey":"synthetic"},"preset":{"aiModel":"gpt4o","jsonSchemaEnabled":true,
            "jsonSchema":"interface Reply {\n    {{previouschatlog::0}}: string;\n}"}}), "cbs"),
        (json!({"root":{"claudeAPIKey":"synthetic","useStreaming":false},"preset":{"aiModel":"claude-sonnet-4-6","jsonSchemaEnabled":true,
            "jsonSchema":"{{axmodel}}","extractJson":"answer"}}), "cbs"),
        (json!({"root":{"igpPrompt":"<|im_start|>user Mood","genTime":2},"preset":{"subModel":"gpt-5.5"}}), "multiGen"),
        (json!({"root":{"igpPrompt":"<|im_start|>user Mood","genTime":2,"openAIKey":"synthetic"},
            "preset":{"fallbackModels":{"emotion":["gpt4o-response-api","gpt4o"]}}}), "multiGen"),
        (json!({"root":{"subModel":"xcustom:::missing"},
            "character":{"viewScreen":"emotion","inlayViewScreen":false,"emotionImages":[["happy","assets/happy.png"]]}}), "model"),
        (json!({"host":legacy,"root":{"sdProvider":"webui","subModel":"ollama-hosted"},
            "character":{"viewScreen":"imggen","inlayViewScreen":false}}), "viewScreen"),
        (json!({"host":merge(&image_host, &json!({"pageCalls":false})),"character":{"viewScreen":"imggen","inlayViewScreen":true}}), "inlayViewScreen"),
        (json!({"host":image_host,"root":{"sdProvider":"webui","subModel":"xcustom:::missing"},
            "character":{"viewScreen":"imggen","inlayViewScreen":false}}), "model"),
    ] {
        let (_directory, mut store, mut intent) = stored(&database(&patch));
        intent.host = patch.get("host").map(|host| serde_json::from_value(host.clone()).unwrap());
        assert!(matches!(service::reserve_ollama(&mut store, &intent),
            Err(GenerationError::Preparation(PreparationError::Unsupported(refused))) if refused == name), "{patch}");
        assert_eq!(store.revision().unwrap(), intent.target.expected_revision);
        assert!(service::active_generations(&store).unwrap().is_empty(), "{patch}");
    }

    let patch = json!({"root":{"igpPrompt":"<|im_start|>user {{screenwidth}}x{{screenheight}}"},"preset":{"subModel":"ollama-hosted"}});
    let (_directory, mut store, mut intent) = stored(&database(&patch));
    let mut host = lore_host();
    host.cbs = Some(crate::cbs_records::CbsHost {
        screen_width: 800, screen_height: 600, app_version: "1".into(), language: "en".into(), browser_language: "en".into(),
        trigger_id: None,
    });
    intent.host = Some(host);
    service::reserve_ollama(&mut store, &intent).unwrap();

    for patch in [
        json!({"root":{"autoContinueMinTokens":0,"igpPrompt":""},"character":{"escapeOutput":false,"viewScreen":"none","inlayViewScreen":true}}),
        json!({"root":{"autoContinueMinTokens":-1,"igpPrompt":["ignored"]},"conversation":{"escapeOutput":true}}),
        json!({"root":{"igpPrompt":"<|im_start|>user Mood","genTime":2,"openAIKey":"synthetic"},
            "preset":{"fallbackModels":{"emotion":["gpt4o-response-api"]}}}),
        json!({"root":{"removeIncompleteResponse":true},"character":{"escapeOutput":true}}),
        json!({"root":{"removeIncompleteResponse":true,"useStreaming":true}}),
        json!({"root":{"useStreaming":true,"enabledModules":["active"],"modules":[{"id":"active","trigger":[
            {"type":"output","effect":[{"type":"triggerlua","code":"function onOutput(id) setChatVar(id, 'module', 'yes') end"}]}
        ]}]}}),
        // The WebView speaks and translates the adopted reply.
        json!({"root":{"ttsAutoSpeech":true,"autoTranslate":true}}),
        // A schema text that is off, literal or unused by the model is never rendered.
        json!({"root":{"openAIKey":"synthetic"},"preset":{"aiModel":"gpt4o","extractJson":"{{axmodel}}"}}),
        json!({"root":{"openAIKey":"synthetic"},"preset":{"aiModel":"gpt4o","jsonSchemaEnabled":true,"jsonSchema":"{\"description\":\"{{axmodel}}\"}"}}),
        json!({"preset":{"jsonSchemaEnabled":true,"extractJson":"{{axmodel}}"}}),
    ] {
        let (_directory, mut store, intent) = stored(&database(&patch));
        assert!(service::reserve_ollama(&mut store, &intent).is_ok(), "{patch}");
    }

    // A preview has no reply to extract, and only its body renders the schema.
    use crate::native_generation::prepare::admit_preview;
    let refused = Err(PreparationError::Unsupported("cbs".into()));
    for (schema, body, expected) in [
        (json!({"extractJson":"{{axmodel}}"}), true, Ok(())),
        (json!({"jsonSchema":"interface Reply {\n    {{axmodel}}: string;\n}"}), false, Ok(())),
        (json!({"jsonSchema":"interface Reply {\n    {{axmodel}}: string;\n}"}), true, refused),
    ] {
        let preset = merge(&json!({"aiModel":"gpt4o","jsonSchemaEnabled":true}), &schema);
        let (_directory, mut store, intent) = stored(&database(&json!({"root":{"openAIKey":"synthetic"},"preset":preset})));
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        assert_eq!(admit_preview(&snapshot, body).map(|_| ()), expected, "{schema} {body}");
    }
}

#[test]
fn inline_images_require_a_live_page_and_use_missing_card_defaults_without_writing_them() {
    use crate::native_generation::prepare::{admit_ollama, admit_output_hosts, admit_response};
    use risunest_ir::stage::StageError;

    let mut data = database(&json!({"character":{"viewScreen":"imggen","inlayViewScreen":true}}));
    data["characters"][0].as_object_mut().unwrap().remove("newGenData");
    let (_directory, mut store, mut intent) = stored(&data);
    let mut host = lore_host();
    host.page_calls = true;
    intent.host = Some(host);
    let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
    assert!(admit_ollama(&snapshot).unwrap().page_calls);
    let prepared = prepare_ollama(&snapshot).unwrap();
    assert!(prepared.messages.iter().any(|message| message.role == "system"
        && message.content.contains(r#"Form: <ImgGen="<keyword-formatted prompt>">"#)));
    assert!(store.read_character("character", None).unwrap().unwrap().value.get("newGenData").is_none());

    let (evaluation, trigger_page) = admit_response(&snapshot, &snapshot).unwrap();
    assert!(matches!(admit_output_hosts(&snapshot, &evaluation, trigger_page, false, false, false),
        Err(StageError::Unsupported(name)) if name == "inlayViewScreen"));
}

#[test]
fn output_reserves_and_rechecks_the_page_only_for_reachable_calls() {
    use crate::native_generation::prepare::{admit_ollama, admit_output_hosts, admit_response};
    use risunest_ir::stage::StageError;

    let wait = json!({"type":"v2Wait","valueType":"value","value":"0","indent":0});
    let image = json!({"type":"v2ImgGen","value":"sky","valueType":"value","negValue":"clouds","negValueType":"value",
        "outputVar":"pic","indent":0});
    let card = json!({"character":{"triggerscript":[{"comment":"","type":"output","conditions":[],"effect":[wait]}]}});
    let (_directory, mut store, mut intent) = stored(&database(&card));
    let mut current = store.generation_preparation_snapshot(&intent).unwrap();
    assert!(!admit_ollama(&current).unwrap().page_calls);
    let (evaluation, trigger_page) = admit_response(&current, &current).unwrap();
    admit_output_hosts(&current, &evaluation, trigger_page, false, false, false).unwrap();

    let mut host = lore_host();
    host.page_calls = true;
    intent.host = Some(host);
    let issued = store.generation_preparation_snapshot(&intent).unwrap();
    assert!(!admit_ollama(&issued).unwrap().page_calls);

    // Recheck the adopted script against both the captured permission and the surviving port.
    current.history.character["triggerscript"][0]["effect"] = json!([image]);
    current.history.character["lowLevelAccess"] = json!(false);
    assert!(!admit_ollama(&current).unwrap().page_calls);
    current.history.character["lowLevelAccess"] = json!(true);
    current.host = Some(lore_host());
    assert_eq!(admitted(&current), Err(PreparationError::Unsupported("triggers".into())));
    current.host = issued.host.clone();
    assert!(admit_ollama(&current).unwrap().page_calls);
    for streaming in [false, true] {
        current.streaming = Some(streaming);
        let (evaluation, trigger_page) = admit_response(&current, &issued).unwrap();
        assert!(matches!(admit_output_hosts(&current, &evaluation, trigger_page, false, false, false),
            Err(StageError::Unsupported(name)) if name == "triggers"));
        admit_output_hosts(&current, &evaluation, trigger_page, true, false, false).unwrap();
    }
}

#[test]
fn request_triggers_decline_unsupported_patterns_before_reservation_but_admit_caught_syntax_errors() {
    use crate::native_generation::service::{self, GenerationError};

    for op in ["v2RegexTest", "v2ExtractRegex"] {
        let card = |regex: &str, flags: &str| {
            let mut effect = json!({"type":op,"value":"x","valueType":"value","regex":regex,"regexType":"value",
                "flags":flags,"flagsType":"value","outputVar":"out","indent":0});
            if op == "v2ExtractRegex" {
                effect["result"] = json!("$&");
                effect["resultType"] = json!("value");
            }
            database(&json!({"character":{"triggerscript":[{"type":"request","comment":"","conditions":[],"effect":[effect]}]}}))
        };
        let (_directory, mut store, intent) = stored(&card("x", "v"));
        assert!(matches!(service::reserve_ollama(&mut store, &intent),
            Err(GenerationError::Preparation(PreparationError::Unsupported(reason))) if reason == "triggers"), "{op}");
        assert!(service::active_generations(&store).unwrap().is_empty(), "{op}");
        assert_eq!(store.revision().unwrap(), intent.target.expected_revision, "{op}");

        let (_directory, mut store, intent) = stored(&card("(", ""));
        service::reserve_ollama(&mut store, &intent).unwrap();
    }
}

#[test]
fn request_triggers_decline_unserved_auxiliary_calls_before_reservation() {
    use crate::native_generation::{inputs::SendMode, service::{self, GenerationError}};

    let request = json!({"type":"request","comment":"","conditions":[],"effect":[
        {"type":"v2SetRequestState","index":"0","indexType":"value","value":"Rewritten.","valueType":"value","indent":0}
    ]});
    let card = json!({"triggerscript":[request]});
    let module = json!({"enabledModules":["active"],"modules":[{"id":"active","trigger":[request]}]});
    let igp = json!({"igpPrompt":"<|im_start|>user Mood"});
    let memory: Value = serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/memory/send.cases.json")).unwrap();
    let mut summary = memory["base"].clone();
    summary["root"] = merge(&summary["root"], &module);
    for (patch, mode) in [
        (summary.clone(), SendMode::Ordinary),
        (json!({"root":merge(&module, &igp),"preset":{"subModel":"ollama-hosted"}}), SendMode::Continue { used_continue_tokens: 0 }),
        (json!({"root":igp,"preset":{"subModel":"ollama-hosted"},
            "character":card}), SendMode::Ordinary),
        (json!({"root":module,"preset":{"subModel":"ollama-hosted"},"character":{"lowLevelAccess":true,
            "triggerscript":[{"type":"start","comment":"","conditions":[],"effect":[
                {"type":"v2RunLLM","model":"submodel","value":"Hi","valueType":"value","outputVar":"result","indent":0}
            ]}]}}), SendMode::Ordinary),
    ] {
        let mut data = database(&patch);
        if mode.is_continue() {
            data["characters"][0]["chats"][0]["message"] = json!([{"role":"char","data":"Partial","chatId":"a"}]);
        }
        let (_directory, mut store, mut intent) = stored(&data);
        intent.mode = mode;
        assert!(matches!(service::reserve_ollama(&mut store, &intent),
            Err(GenerationError::Preparation(PreparationError::Unsupported(reason))) if reason == "triggers"), "{patch}");
        assert!(service::active_generations(&store).unwrap().is_empty(), "{patch}");
        assert_eq!(store.revision().unwrap(), intent.target.expected_revision, "{patch}");
    }

    // The owner must also catch a sub-model summary enabled after the reservation.
    summary["root"]["supaModelType"] = json!("none");
    let (_directory, mut store, intent) = stored(&database(&summary));
    let ticket = service::reserve_ollama(&mut store, &intent).unwrap();
    let crate::native_generation::operation::Start::Started { owner, .. } = store.generation_start(&ticket).unwrap()
        else { panic!("reserved send did not start") };
    store.generation_ensure_history_ids(&owner).unwrap();
    store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(),
        root_mutations: Some(vec![RootMutation::Set { key: "supaModelType".into(), value: json!("subModel") }]),
        ..Default::default() }).unwrap();
    let current = store.generation_owned_preparation_snapshot(&owner).unwrap().unwrap();
    assert_eq!(prepare_ollama(&current).unwrap_err(), PreparationError::Unsupported("triggers".into()));
}

#[test]
fn streamed_declarative_triggers_are_admitted_for_send_but_not_preview() {
    use crate::native_generation::service::GenerationError;
    let trigger = |phase: &str| json!({"comment":"","type":phase,"conditions":[],"effect":[
        {"type":"v2SetVar","var":"streamed","value":"yes","valueType":"value","operator":"=","indent":0}
    ]});
    let tokenize = json!({"type":"output","conditions":[],"effect":[
        {"type":"v2Tokenize","value":"text","valueType":"value","outputVar":"count","indent":0}
    ]});
    let module = |phase: &str| json!({"root":{"useStreaming":true,"enabledModules":["active"],
        "modules":[{"id":"active","trigger":[trigger(phase)]}]}});
    for (patch, refusal) in [
        (json!({"root":{"useStreaming":true},"character":{"triggerscript":[trigger("output")]}}), "triggers"),
        (module("start"), "modules"),
        (json!({"root":{"useStreaming":true},"character":{"triggerscript":[tokenize]}}), "triggers"),
        (json!({"root":{"useStreaming":true,"enabledModules":["active"],"modules":[{"id":"active","trigger":[tokenize]}]}}), "modules"),
        (module("output"), "modules"),
    ] {
        let (_directory, mut store, intent) = stored(&database(&patch));
        assert!(matches!(store.generation_preview_snapshot(&intent, true),
            Err(GenerationError::Preparation(PreparationError::Unsupported(reason))) if reason == refusal), "{patch}");
        let (_, streaming, ..) = store.generation_reserve_ollama(&intent, None).unwrap();
        assert!(streaming, "{patch}");
    }
}

// Escaping suppresses requested streaming. A successful Messages batch still returns a stream.
#[test]
fn escape_output_reserves_buffered_delivery_except_for_batches() {
    use crate::native_generation::{cbs::PluginCapture, inputs::SendMode, prepare::admit_ollama};
    let card = |patch: &Value, escape: bool| {
        let mut card = database(patch);
        card["useStreaming"] = json!(true);
        card["characters"][0]["escapeOutput"] = json!(escape);
        for (key, value) in [("openAIKey", json!("synthetic-escape-openai-key")), ("claudeAPIKey", json!("synthetic-escape-claude-key")),
            ("google", json!({"accessToken":"synthetic-escape-gemini-key","projectId":""})), ("mistralKey", json!("synthetic-escape-mistral-key")),
            ("ollamaApiKey", json!("synthetic-escape-ollama-key")), ("ollamaCloudModel", json!("synthetic-cloud-model"))] {
            card[key] = value;
        }
        card
    };
    for (model, streamed) in [("ollama-hosted", true), ("ollama-cloud", true), ("gpt-5.5", true), ("claude-sonnet-4-6", true),
        ("gemini-flash-latest", true), ("mistral-small-latest", false)] {
        for escape in [false, true] {
            let patch = json!({"preset":{"aiModel":model},"character":{"triggerscript":[
                {"comment":"","type":"output","conditions":[],"effect":[{"type":"v2StopTrigger"}]}
            ]}});
            let (_directory, mut store, intent) = stored(&card(&patch, escape));
            let mut snapshot = store.generation_preparation_snapshot(&intent).unwrap();
            assert_eq!(admit_ollama(&snapshot).map(|admission| admission.streaming), Ok(streamed && !escape), "{model} {escape}");
            snapshot.root["autoContinueMinTokens"] = json!(16);
            assert_eq!(admit_ollama(&snapshot).map(|admission| admission.streaming), Ok(streamed && !escape), "automatic {model} {escape}");
            let (_, reserved, ..) = store.generation_reserve_ollama(&intent, None).unwrap();
            assert_eq!(reserved, streamed && !escape, "{model} {escape}");
        }
    }

    let output_trigger = json!({"character":{"triggerscript":[{"comment":"","type":"output","conditions":[],"effect":[{"type":"v2StopTrigger"}]}]}});
    let continuing = SendMode::Continue { used_continue_tokens: 0 };
    for (patch, mode) in [
        (output_trigger, continuing),
        (json!({"root":{"autoContinueChat":true}}), SendMode::Ordinary),
        (json!({}), continuing),
    ] {
        for escape in [false, true] {
            let (_directory, mut store, mut intent) = stored(&card(&patch, escape));
            intent.mode = mode;
            let mut host = lore_host();
            host.plugins = Some(PluginCapture { settled: true, ..Default::default() });
            intent.host = Some(host);
            let reserved = store.generation_reserve_ollama(&intent, None).map(|(_, streaming, ..)| streaming);
            assert!(matches!(reserved, Ok(streaming) if streaming == !escape), "{patch}: {reserved:?}");
        }
    }

    let mut batch = card(&json!({"root":{"claudeBatching":true,"autoContinueChat":true},
        "preset":{"aiModel":"ollama-hosted","seperateModelsForAxModels":true,"seperateModels":{"model":"claude-sonnet-4-6"}}}), true);
    batch["useStreaming"] = json!(false);
    let (_directory, mut store, mut intent) = stored(&batch);
    intent.mode = continuing;
    let (_, streaming, ..) = store.generation_reserve_ollama(&intent, None).unwrap();
    assert!(streaming);
}

#[test]
fn continue_instruction_follows_the_base_model_across_request_overrides() {
    use crate::native_generation::{inputs::SendMode, send_mode};
    for (base, target, expected) in [("reverse_proxy", "ollama-hosted", true), ("ollama-hosted", "reverse_proxy", false)] {
        let card = database(&json!({
            "preset":{"aiModel":base,"seperateModelsForAxModels":true,"seperateModels":{"model":target},
                "forceReplaceUrl":"https://synthetic.invalid/v1/chat/completions","customProxyRequestModel":"synthetic"},
            "messages":[{"role":"user","chatId":"q","data":"Question."},{"role":"char","chatId":"a","data":"Partial"}]
        }));
        let (_directory, mut store, mut intent) = stored(&card);
        intent.mode = SendMode::Continue { used_continue_tokens: 0 };
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        assert_eq!(send_mode::admit(&snapshot, intent.mode, true), Ok(None), "{base} to {target}");
        let prompt = prepare_ollama(&snapshot).unwrap();
        let instruction = prompt.buffered_messages().unwrap().iter().any(|message|
            message.content.as_unicode().is_some_and(|text| text.contains("[Continue the last response]")));
        assert_eq!(instruction, expected, "{base} to {target}");
    }
}

#[test]
fn next_statics_counts_one_send_exactly_and_keeps_unknown_fields() {
    use crate::native_generation::prepare::next_statics;
    for empty in [json!({}), json!({"statics":null}), json!({"statics":["unusable"]})] {
        assert_eq!(next_statics(&empty).unwrap(), json!({"messages":1,"imports":0}));
    }
    assert_eq!(next_statics(&json!({"statics":{"messages":9007199254740990u64,"imports":3,"future":[1]}})).unwrap(),
        json!({"messages":9007199254740991u64,"imports":3,"future":[1]}));
    assert_eq!(next_statics(&json!({"statics":{"messages":"9.5","imports":3}})).unwrap(), json!({"messages":10.5,"imports":3}));
    assert_eq!(next_statics(&json!({"statics":{"messages":"many","future":[1]}})).unwrap(), json!({"messages":1,"future":[1]}));
}

// CBS reads stored arrays and objects as empty text. This row also pins the real TypeScript rendering and
// its cl100k input count: the first message uses 12 tokens in TypeScript and 4 with native text reads.
fn native_ollama_expectation(case: &Value, expected: &mut Value, body: Option<&mut String>) {
    if case["id"] != "cbs-stored-shapes" { return; }
    const TYPESCRIPT: &str = "Shapes [object Object]|x,2,|false.";
    const NATIVE: &str = "Shapes ||false.";
    assert_eq!(expected["messages"][0], json!({"role":"system","content":TYPESCRIPT}));
    assert_eq!(expected["inputTokens"], 79);
    expected["messages"][0]["content"] = json!(NATIVE);
    expected["inputTokens"] = json!(71);
    if let Some(body) = body {
        let before = format!(r#""content":"{TYPESCRIPT}""#);
        assert_eq!(body.matches(before.as_str()).count(), 1);
        *body = body.replacen(&before, &format!(r#""content":"{NATIVE}""#), 1);
    }
}

fn compare_history_ids(expected: &Value) {
    use crate::native_generation::{operation::Start, prepare::prepare_ollama_owned, service};
    let (directory, mut store, intent) = stored(&expected["database"]);
    let original = &expected["database"]["characters"][0]["chats"][0]["message"];
    let ticket = service::reserve_ollama(&mut store, &intent).unwrap();
    let Start::Started { owner, .. } = store.generation_resume_preparation(&ticket).unwrap() else { panic!("not started") };
    store.generation_ensure_history_ids(&owner).unwrap();
    let snapshot = store.generation_owned_preparation_snapshot(&owner).unwrap().unwrap();
    let changed: Vec<_> = snapshot.history.messages.iter().enumerate()
        .filter_map(|(index, row)| (row != &original[index]).then_some(index)).collect();
    assert_eq!(json!(changed), expected["nullishIndices"]);
    let attempt = prepare_ollama_owned(&snapshot);
    let turn = attempt.result.unwrap().turn();
    assert_eq!(service::wire_body(&snapshot, &turn), expected["body"].as_str().unwrap().as_bytes());
    let mut prepared = serde_json::to_value(&turn).unwrap();
    for message in prepared["messages"].as_array_mut().unwrap() { message.as_object_mut().unwrap().remove("name"); }
    assert_eq!(prepared, expected["prepared"]);

    let lifecycle = uuid::Uuid::new_v4().to_string();
    store.generation_mark_ready_owned(&owner, &lifecycle).unwrap();
    store.generation_send_variables(&owner, &lifecycle, &attempt.variables).unwrap();
    drop(store);
    let reopened = PersistentStore::open(directory.path()).unwrap();
    let saved = reopened.read_conversation("character", "conversation", None).unwrap().unwrap().value;
    let mut rows = original.clone();
    for assignment in expected["effects"]["assignedMessageIds"].as_array().unwrap() {
        rows[assignment["index"].as_u64().unwrap() as usize]["chatId"] = assignment["id"].clone();
    }
    assert_stored_rows(saved["message"].as_array().unwrap(), &rows, original.as_array().unwrap(), expected["id"].as_str().unwrap());
}

#[test]
#[ignore = "requires the real TypeScript Ollama preparation oracle output"]
fn matches_real_typescript_ollama_oracle() {
    // The app's setup, which starts the Lua thread the admission requires of a send with Lua and the owner's start trigger
    // Lua runs on. The process keeps the first navigator value, so this is the one the command tests send.
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let path = std::env::var_os("RISUNEST_OLLAMA_PREPARATION_ORACLE").expect("synthetic TS oracle path");
    let oracle: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(oracle["schema"], 1);
    assert_eq!(oracle["fixtureSha256"], hex::encode(Sha256::digest(include_bytes!("../../../tests/fixtures/native-generation/ollama-text.json"))));
    let fixture = cases();
    assert_eq!(oracle["cases"].as_array().unwrap().len(), fixture["cases"].as_array().unwrap().len());
    for case in fixture["cases"].as_array().unwrap() {
        let expected = oracle["cases"].as_array().unwrap().iter().find(|entry| entry["id"] == case["id"]).unwrap();
        let (_directory, mut store, intent) = stored(&expected["database"]);
        let (snapshot, draws) = pinned(case, store.generation_preparation_snapshot(&intent).unwrap());
        let attempt = prepare_ollama_with(&snapshot, &draws);
        if case["observeLore"] == true {
            let observation = &expected["loreObservation"];
            let assignments: Vec<_> = attempt.variables.assignments.iter().map(|(name, value)| json!({"name":name,"value":value})).collect();
            assert_eq!(json!(assignments), observation["assignments"], "{}", case["id"]);
            assert!(observation["requestScriptstate"].is_object() && observation["storedScriptstate"].is_object());
        } else { assert!(expected.get("loreObservation").is_none(), "{}", case["id"]); }
        if case["observeTriggers"] != true { assert!(expected.get("triggerObservation").is_none(), "{}", case["id"]); }
        else if route_decline(case).is_none() {
            // The variables and author note the owner stores with the request are the ones TS held when it sent. TS held
            // the infinities and -0 of `trigger-setvar-values`, which the oracle records as JSON writes them: the form
            // TS's next save stores and the route stores.
            let observation = &expected["triggerObservation"];
            let unsafe_values = match case["id"].as_str() {
                Some("trigger-setvar-values") => json!([{"at":"requestScriptstate.$inf","value":"Infinity"},
                    {"at":"requestScriptstate.$ninf","value":"-Infinity"}, {"at":"requestScriptstate.$negz","value":"-0"}]),
                _ => Value::Null,
            };
            assert_eq!(observation.get("jsonUnsafe").cloned().unwrap_or(Value::Null), unsafe_values, "{}", case["id"]);
            let (scriptstate, note) = stored_after(&snapshot.history.conversation, &attempt.variables);
            assert_eq!(scriptstate, observation["requestScriptstate"], "{}", case["id"]);
            assert_eq!(note, observation["storedNote"], "{}", case["id"]);
            // The history the start trigger left, which TS sent from and stored.
            assert_eq!(case["triggerEditsMessages"] == true, attempt.variables.messages.is_some(), "{}", case["id"]);
            match observation.get("storedMessages") {
                Some(expected) => assert_stored_rows(&messages_after(&snapshot.history.messages, &attempt.variables), expected,
                    &snapshot.history.messages, case["id"].as_str().unwrap()),
                None => assert!(case["triggerEditsMessages"] != true, "{}", case["id"]),
            }
        }
        if let Some(name) = route_decline(case) {
            // The admission that reserves the send declines it, and so does the run.
            let refusal = PreparationError::Unsupported(name.into());
            assert_eq!(admitted(&snapshot), Err(refusal.clone()), "{}", case["id"]);
            assert_eq!(attempt.result.map(|_| ()), Err(refusal), "{}", case["id"]);
            continue;
        }
        let turn = attempt.result.unwrap().turn();
        let mut expected_body = expected["body"].as_str().unwrap().to_owned();
        let mut expected_turn = expected["prepared"].clone();
        native_ollama_expectation(case, &mut expected_turn, Some(&mut expected_body));
        let body = String::from_utf8(crate::native_generation::service::wire_body(&snapshot, &turn)).unwrap();
        if case["id"] == "lua-edit-request-listener" {
            // Lua's table member order can differ. Compare every request value, including message array order.
            assert_eq!(serde_json::from_str::<Value>(&body).unwrap(), serde_json::from_str::<Value>(&expected_body).unwrap(),
                "{}", case["id"]);
        } else {
            assert_eq!(body, expected_body, "{}", case["id"]);
        }
        let mut prepared = serde_json::to_value(&turn).unwrap();
        // The recorded request body carries each message's role and content; the example name only marks the response.
        for message in prepared["messages"].as_array_mut().unwrap() { message.as_object_mut().unwrap().remove("name"); }
        assert_eq!(prepared, expected_turn, "{}", case["id"]);
    }
    use crate::native_generation::{owner::OwnerHost, service::{self, PreparedGeneration, ReadyPreparation}};
    compare_history_ids(&oracle["historyIds"]);
    let owner_host = OwnerHost::new("RisuNest preparation test").unwrap();
    assert_eq!(oracle["effects"].as_array().unwrap().len(), fixture["effects"].as_array().unwrap().len());
    for case in fixture["effects"].as_array().unwrap() {
        let expected = oracle["effects"].as_array().unwrap().iter().find(|entry| entry["id"] == case["id"]).unwrap();
        assert_eq!(expected["outcome"], case["outcome"]);
        let (_directory, mut store, mut intent) = stored(&expected["database"]);
        if case["observeLore"] == true {
            intent.host = Some(lore_host());
            let (_observation_directory, mut observation_store, mut observation_intent) = stored(&expected["database"]);
            observation_intent.host = intent.host.clone();
            let observation_ticket = service::reserve_ollama(&mut observation_store, &observation_intent).unwrap();
            let crate::native_generation::operation::Start::Started { owner, .. } =
                observation_store.generation_resume_preparation(&observation_ticket).unwrap() else { panic!("{}: observation did not start", case["id"]) };
            assert_eq!(observation_store.generation_ensure_history_ids(&owner).unwrap().phase,
                crate::native_generation::operation::Phase::Running);
            let snapshot = observation_store.generation_owned_preparation_snapshot(&owner).unwrap().unwrap();
            let attempt = crate::native_generation::prepare::prepare_ollama_owned(&snapshot);
            assert_eq!(attempt.result.unwrap_err(), PreparationError::ContextLimit);
            let assignments: Vec<_> = attempt.variables.assignments.iter().map(|(name, value)| json!({"name":name,"value":value})).collect();
            assert_eq!(json!(assignments), expected["loreObservation"]["assignments"], "{}", case["id"]);
            assert!(expected["loreObservation"]["requestScriptstate"].is_null());
        }
        let triggered = case["observeTriggers"] == true && route_decline(case).is_none();
        if triggered {
            // What the start trigger leaves stored once the send ends: written before the request, or kept by a failure.
            let (_observation_directory, mut observation_store, observation_intent) = stored(&expected["database"]);
            let observation_ticket = service::reserve_ollama(&mut observation_store, &observation_intent).unwrap();
            let crate::native_generation::operation::Start::Started { owner, .. } =
                observation_store.generation_resume_preparation(&observation_ticket).unwrap() else { panic!("{}: observation did not start", case["id"]) };
            observation_store.generation_ensure_history_ids(&owner).unwrap();
            let snapshot = observation_store.generation_owned_preparation_snapshot(&owner).unwrap().unwrap();
            let attempt = crate::native_generation::prepare::prepare_ollama_owned(&snapshot);
            let observation = &expected["triggerObservation"];
            assert!(observation.get("jsonUnsafe").is_none(), "{}", case["id"]);
            let (scriptstate, note) = stored_after(&snapshot.history.conversation, &attempt.variables);
            assert_eq!(scriptstate, observation["storedScriptstate"], "{}", case["id"]);
            assert_eq!(note, observation["storedNote"], "{}", case["id"]);
        }
        if let Some(name) = route_decline(case) {
            assert!(matches!(service::reserve_ollama(&mut store, &intent),
                Err(service::GenerationError::Preparation(PreparationError::Unsupported(refused))) if refused == name), "{}", case["id"]);
            continue;
        }
        let ticket = service::reserve_ollama(&mut store, &intent).unwrap();
        if case["outcome"] == "abort" {
            let mut cancellation = store.open_native_job_store().unwrap();
            let cancel_ticket = ticket.clone();
            service::BEFORE_PREPARATION.with(|hook| *hook.borrow_mut() = Some(Box::new(move || {
                assert_eq!(service::cancel_generation(&mut cancellation, &cancel_ticket).unwrap().phase,
                    crate::native_generation::operation::Phase::Cancelled);
            })));
        }
        let from = now();
        if triggered {
            // The start trigger's writes belong to the owner, which stores them with the request or the failure.
            let prepared = service::prepare_ready_ollama(&mut store, &ticket, &owner_host).unwrap();
            match (case["outcome"].as_str().unwrap(), &prepared) {
                ("success" | "provider-failure", ReadyPreparation::Ready(_)) | ("context-failure", ReadyPreparation::Failed { error: PreparationError::ContextLimit, .. }) => {}
                // A stopping start trigger ends the send before the request, Cancelled and without an error.
                ("stop", ReadyPreparation::Existing(status)) => assert_eq!((&status.phase, &status.preparation_error),
                    (&crate::native_generation::operation::Phase::Cancelled, &None), "{}", case["id"]),
                // A start trigger's Lua that fails to load fails the send, as TS's trigger error does.
                ("trigger-error", ReadyPreparation::Failed { error: PreparationError::Invalid(name), .. }) if name == "trigger-error" => {}
                _ => panic!("{}: {prepared:?}", case["id"]),
            }
        } else { match (case["outcome"].as_str().unwrap(), service::prepare_reserved_ollama(&mut store, &ticket).unwrap()) {
            // Provider failure, preflight refusal and cancellation before dispatch occur after this preparation boundary.
            ("success" | "provider-failure" | "network-failure" | "abort-before-request" | "invalid-host", PreparedGeneration::Ready { .. }) => {},
            ("context-failure", PreparedGeneration::Failed { error: PreparationError::ContextLimit, .. }) => {},
            ("abort", PreparedGeneration::Existing(status)) => assert_eq!(status.phase, crate::native_generation::operation::Phase::Cancelled),
            (_, result) => panic!("{}: {result:?}", case["id"]),
        } }
        // The interaction effect commits before ID normalization in every outcome; the memory marker belongs to the owner.
        let effects = &expected["sendEffects"];
        assert_eq!(store.read_root(None).unwrap().value["statics"], effects["statics"]["after"], "{}", case["id"]);
        let interaction = store.read_character("character", None).unwrap().unwrap().value["lastInteraction"].as_u64();
        assert_eq!(Some(interaction.is_some_and(|time| time >= from && time <= now())), effects["lastInteraction"]["afterWithinSend"].as_bool(), "{}", case["id"]);
        let saved = store.read_conversation("character", "conversation", None).unwrap().unwrap().value;
        if case["observeLore"] == true { assert_eq!(saved["scriptstate"], expected["loreObservation"]["storedScriptstate"], "{}", case["id"]); }
        if triggered && matches!(case["outcome"].as_str(), Some("context-failure" | "stop" | "trigger-error")) {
            // A failed or stopped preparation stores the trigger's writes itself.
            assert_eq!(saved["scriptstate"], expected["triggerObservation"]["storedScriptstate"], "{}", case["id"]);
            assert_eq!(saved["note"], expected["triggerObservation"]["storedNote"], "{}", case["id"]);
        }
        let rows = saved["message"].as_array().unwrap();
        let expected_rows = expected["storedMessages"].as_array().unwrap();
        assert_eq!(rows.len(), expected_rows.len());
        assert_eq!(expected["assignedIndices"], case["expectedIdAssignments"]);
        for (index, (row, expected_row)) in rows.iter().zip(expected_rows).enumerate() {
            let mut expected_row = expected_row.clone();
            if expected["assignedIndices"].as_array().unwrap().contains(&json!(index)) {
                // Each runtime owns its UUID entropy; only these declared ID assignments differ.
                assert!(!row["chatId"].as_str().unwrap().is_empty());
                expected_row["chatId"] = row["chatId"].clone();
            }
            assert_eq!(row, &expected_row, "{} row {index}", case["id"]);
        }
    }
}

// Inputs the prompt machine prepares (oracle cases `examples-*`, `depth-prompt*`, `template-*`, `utility-bot*`), which
// the route refused before it delegated to the machine.
#[test]
fn machine_prepared_inputs_are_admitted_and_sent() {
    use crate::native_generation::prepare::admit_ollama;
    let template = json!([{"type":"plain","type2":"main","text":"Template main.","role":"system"},
        {"type":"description","innerFormat":"<desc>{{slot}}</desc>"}, {"type":"chat","rangeStart":0,"rangeEnd":"end"}]);
    let cases = [
        json!({"character":{"exampleMessage":"<START>\n{{char}}: Example reply.\n{{user}}: Example question."}}),
        json!({"character":{"depth_prompt":{"depth":0,"prompt":"Depth note."}}}),
        json!({"preset":{"promptTemplate":template}}),
        json!({"character":{"utilityBot":true}}),
    ];
    for (index, patch) in cases.iter().enumerate() {
        let (_directory, mut store, intent) = stored(&database(patch));
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        assert_eq!(admit_ollama(&snapshot).map(|_| ()), Ok(()), "{patch}");
        let prepared = prepare_ollama(&snapshot).unwrap();
        let sent = |role: &str, content: &str, name: Option<&str>| prepared.messages.iter()
            .any(|message| message.role == role && message.content == content && message.name.as_deref() == name);
        match index {
            0 => assert!(sent("assistant", "Example reply.", Some("example_assistant")) && sent("user", "Example question.", Some("example_user")),
                "{:?}", prepared.messages),
            1 => assert!(sent("system", "Depth note.", None), "{:?}", prepared.messages),
            2 => {
                assert_eq!(prepared.messages[0].content, "Template main.");
                assert!(sent("system", "<desc>Synthetic description.</desc>", None), "{:?}", prepared.messages);
            }
            _ => assert!(!prepared.messages.iter().any(|message| message.content == "Synthetic author note."), "{:?}", prepared.messages),
        }
    }
}

// What the admission refuses from the stored records refuses the reservation, which records nothing. A decline or failure
// only a run reaches ends the owned send failed, by the same name.
#[test]
fn machine_refusals_come_before_the_reservation_and_run_declines_fail_the_owned_send() {
    use crate::native_generation::{operation::Phase, service::{self, GenerationError}};
    for (patch, name) in machine_refusals() {
        let refusal = PreparationError::Unsupported(name.into());
        let (_directory, mut store, intent) = stored(&database(&patch));
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        assert_eq!(admitted(&snapshot), Err(refusal.clone()), "{patch}");
        assert!(matches!(service::reserve_ollama(&mut store, &intent), Err(GenerationError::Preparation(error)) if error == refusal), "{patch}");
        assert_eq!(store.revision().unwrap(), intent.target.expected_revision);
        assert!(service::active_generations(&store).unwrap().is_empty(), "{patch}");
    }
    let failures = run_failures().into_iter().map(|(patch, name)| (patch, PreparationError::Unsupported(name.into())))
        .chain(machine_failures().into_iter().map(|(patch, name)| (patch, PreparationError::Invalid(name.into()))));
    let mismatched: Vec<_> = failures.filter_map(|(patch, failure)| {
        let (_directory, mut store, intent) = stored(&database(&patch));
        let outcome = owned_failure(&mut store, &intent);
        (outcome != Ok((failure.clone(), Phase::Failed))).then_some((patch, failure, outcome))
    }).collect();
    assert!(mismatched.is_empty(), "{mismatched:#?}");
}

// What the prompt machine declines from the stored records alone refuses the reservation without a run: the settings
// and character it reads first, the stored messages it selects, the start trigger's records and the
// `editprocess` rules. The same records with the decline's condition unmet are admitted.
#[test]
fn stored_record_declines_refuse_the_reservation_without_a_run() {
    use crate::native_generation::{cbs::PluginCapture, service::{self, GenerationError}};
    let now = i64::try_from(now()).unwrap();
    let host = HostCapture::new(vec![(now - 400 * 86_400_000, 0)], now + 86_400_000).with_regex_excluded(false);
    let script = |pattern: &str, out: &str, flag: &str| json!({"type":"editprocess","in":pattern,"out":out,"flag":flag,"ableFlag":!flag.is_empty()});
    let start = |effect: Value| json!([{"comment":"","type":"start","conditions":[],"effect":[effect]}]);
    let lore = json!([{"key":"absent","content":"Unmatched.","insertorder":100}]);
    let row = |role: &str, data: &str| json!({"role":role,"data":data,"chatId":format!("row-{data}")});
    let snapshot_of = |patch: &Value| {
        let (directory, mut store, mut intent) = stored(&database(patch));
        let mut host = host.clone();
        // A reverse proxy reads the plugin report.
        if patch["preset"]["aiModel"] == "reverse_proxy" { host.plugins = Some(PluginCapture { settled: true, ..Default::default() }); }
        intent.host = Some(host);
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        (directory, store, intent, snapshot)
    };
    let refusals = [
        (json!({"character":{"additionalText":"embedding text"}}), "memory-local-embedding"),
        (json!({"character":{"triggerscript":unsupported_start_command()}}), "triggers"),
        // The start trigger declines before the unsupported editprocess pattern is compiled.
        (json!({"character":{"triggerscript":unsupported_start_command(),"customscript":[script("[a]", "x", "gv")]}}), "triggers"),
        (json!({"character":{"lowLevelAccess":true,"triggerscript":start(json!({"type":"v2CheckSimilarity","sourceType":"value","source":"a",
            "valueType":"value","value":"a§b","outputVar":"sim","indent":0}))}}), "memory-local-embedding"),
        // An editprocess rule declines whether or not it matches.
        (json!({"character":{"customscript":[script("[a]", "x", "gv")]}}), "regex.engine"),
    ];
    for (patch, name) in refusals {
        let (_directory, mut store, intent, snapshot) = snapshot_of(&patch);
        let refusal = PreparationError::Unsupported(name.into());
        assert_eq!(admitted(&snapshot), Err(refusal.clone()), "{patch}");
        assert!(matches!(service::reserve_ollama(&mut store, &intent), Err(GenerationError::Preparation(error)) if error == refusal), "{patch}");
        assert_eq!(store.revision().unwrap(), intent.target.expected_revision, "{patch}");
        assert!(service::active_generations(&store).unwrap().is_empty(), "{patch}");
    }
    // A lorebook, character, persona or global-note write reserves, naming the unit the page's guard holds for it.
    let writes = json!({"character":{"globalLore":[],"triggerscript":[{"comment":"","type":"start","conditions":[],"effect":[
        {"type":"v2SetCharacterDesc","valueType":"value","value":"d","indent":0},
        {"type":"v2CreateLorebook","nameType":"value","name":"n","keyType":"value","key":"k","contentType":"value","content":"c",
            "insertOrderType":"value","insertOrder":"100","indent":0},
        {"type":"v2SetPersonaDesc","valueType":"value","value":"p","indent":0},
        {"type":"v2SetCharacterDesc","valueType":"value","value":"e","indent":0}]},
        {"comment":"","type":"output","conditions":[],"effect":[
            {"type":"v2SetCharacterDesc","valueType":"value","value":"reply","indent":0},
            {"type":"v2SetReplaceGlobalNote","valueType":"value","value":"note","indent":0}]}]}});
    let (_directory, _store, _intent, snapshot) = snapshot_of(&writes);
    use crate::native_generation::{preparation_effects::RecordUnit, prepare::admit_ollama};
    let admission = admit_ollama(&snapshot).unwrap();
    assert_eq!(admission.record_units, [RecordUnit::Character("desc"), RecordUnit::Character("globalLore"),
        RecordUnit::Persona("persona-a".into()), RecordUnit::Character("replaceGlobalNote")]);
    assert_eq!(admission.output_record_units, [RecordUnit::Character("desc"), RecordUnit::Character("replaceGlobalNote")]);
    // The store refuses a group card before admission; admission refuses one too.
    let (_directory, _store, _intent, mut snapshot) = snapshot_of(&json!({}));
    snapshot.history.character["type"] = json!("group");
    assert_eq!(admitted(&snapshot), Err(PreparationError::Unsupported("groupChat".into())));
    let unmet = [
        json!({"character":{"emotionImages":[["happy","assets/happy.png"]],"customscript":[script("absent", "@@emo happy", "")]}}),
        json!({"character":{"utilityBot":true,"prebuiltAssetCommand":true}}),
        json!({"character":{"customscript":[script("absent", "@@inject", "")]}}),
        json!({"messages":[row("user", "A {{inlay::synthetic}}"), row("char", "{{inlayeddata::synthetic}}")]}),
        json!({"character":{"additionalAssets":[["pic","pic.png","png"]]},
            "messages":[row("user", "{{asset_prompt::icon}}"), row("char", "{{AssetPrompt::pic}}")]}),
        json!({"root":{"hypaModel":"nomic"},"character":{"additionalText":""}}),
        // A disabled message, one before `allBefore`, and the character's own inlay, which the prompt removes.
        json!({"messages":[{"role":"user","data":"{{inlay::a}}","chatId":"a","disabled":true}, {"role":"user","data":"{{inlay::b}}","chatId":"b"},
            {"role":"user","data":"Reset.","chatId":"c","disabled":"allBefore"}, row("char", "{{inlay::c}}"), row("user", "{{asset_prompt::absent}}")]}),
        // A foreign speaker with or without an explicit name is valid in a single-character chat.
        json!({"messages":[{"role":"user","data":"Q.","chatId":"q","saying":"other-character"}]}),
        json!({"character":{"globalLore":lore,"chaId":"character"},"messages":[{"role":"user","data":"Q.","chatId":"q","saying":"other-character","name":"Other"},
            {"role":"user","data":"R.","chatId":"r","saying":"character"}]}),
        json!({"character":{"emotionImages":[["sad","assets/sad.png"]],"customscript":[script("greeting", "@@emo happy", "")]}}),
        json!({"root":{"promptInfoInsideChat":true,"promptTextInfoInsideChat":true}}),
        json!({"root":{"promptInfoInsideChat":true,"promptTextInfoInsideChat":false}}),
        // A stored custom tokenizer counts with its bundled model.
        json!({"root":{"customTokenizer":"mistral"},"preset":{"aiModel":"reverse_proxy","forceReplaceUrl":"http://127.0.0.1:1/v1/chat/completions"}}),
        // The reads of those records run.
        json!({"character":{"globalLore":lore,"replaceGlobalNote":"n","triggerscript":[{"comment":"","type":"start","conditions":[],"effect":[
            {"type":"v2GetCharacterDesc","outputVar":"d","indent":0}, {"type":"v2GetLorebook","targetType":"value","target":"absent","outputVar":"l","indent":0},
            {"type":"v2GetPersonaDesc","outputVar":"p","indent":0}, {"type":"v2GetReplaceGlobalNote","outputVar":"g","indent":0}]}]}}),
    ];
    for patch in unmet {
        let (_directory, _store, _intent, snapshot) = snapshot_of(&patch);
        assert_eq!(admitted(&snapshot), Ok(()), "{patch}");
    }
}

#[test]
fn buffered_openai_default_counts_with_o200k_and_exposes_catalog_model_info() {
    use risunest_tokenizer::tiktoken::Encoding;
    let text = "生成言語のためのテストを続けます。";
    let counts = [Encoding::O200kBase, Encoding::Cl100kBase].map(|encoding| encoding.count(text).unwrap());
    assert_ne!(counts[0], counts[1], "fixture must distinguish the tokenizers");

    let prepare = |greeting: &str| {
        let card = database(&json!({ "root":{"customTokenizer":"tik", "bias":[["stale root bias",3]]}, "character":{"firstMessage":greeting},
            "preset":{"aiModel":"reverse_proxy", "bias":null, "mainPrompt":"Prefill {{prefillsupported}}.", "forceReplaceUrl":"http://127.0.0.1:1/"}}));
        let (_directory, mut store, intent) = stored(&card);
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        assert!(crate::native_generation::prepare::admit_ollama(&snapshot).is_ok());
        prepare_ollama(&snapshot).unwrap()
    };
    let short = "test";
    let control = prepare(short);
    let actual = prepare(text);
    let expected = control.input_tokens.as_u64().unwrap() + counts[0] as u64 - Encoding::O200kBase.count(short).unwrap() as u64;
    assert_eq!(actual.input_tokens.as_u64(), Some(expected));
    let system = &actual.buffered_messages().unwrap()[0];
    assert_eq!(system.role, risunest_ir::chat::Role::System);
    assert_eq!(system.content.as_unicode(), Some("Prefill 0.\n\nSynthetic description.\n\nSynthetic persona."));
}

#[test]
fn claude_model_availability_is_checked_before_reverse_proxy_reservation() {
    for format in [0, 2] {
        let data = database(&json!({
            "root": {"customTokenizer": "claude"},
            "preset": {"aiModel":"reverse_proxy","customAPIFormat":format,"forceReplaceUrl":"http://127.0.0.1:1/fixture"},
        }));
        assert_claude_model_availability(&data);
    }
}

fn assert_claude_model_availability(data: &Value) {
    use crate::native_generation::service::{self, GenerationError};
    use crate::native_tokenizer::tests::{public_asset, with_generation_assets};

    for assets in [(|_| None) as fn(&str) -> Option<Vec<u8>>, |_| Some(b"not a Claude model".to_vec())] {
        with_generation_assets(assets, || {
            let (_directory, mut store, intent) = stored(data);
            let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
            let expected = PreparationError::Unsupported("tokenizerModel".into());
            assert_eq!(admitted(&snapshot), Err(expected.clone()));
            assert!(matches!(service::reserve_ollama(&mut store, &intent), Err(GenerationError::Preparation(error)) if error == expected));
            assert!(service::active_generations(&store).unwrap().is_empty());
        });
    }
    with_generation_assets(public_asset, || {
        let (_directory, mut store, intent) = stored(data);
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        assert_eq!(admitted(&snapshot), Ok(()));
        service::reserve_ollama(&mut store, &intent).unwrap();
    });
}

#[test]
fn buffered_openai_refuses_unserved_settings_before_reservation() {
    use crate::native_generation::{cbs::PluginCapture, service::{self, GenerationError}};
    let cases = [
        ("model", json!({"preset":{"customAPIFormat":1}})), // OpenAI Legacy Instruct
        ("requestBuild", json!({"root":{"seperateParametersByModel":true}, "preset":{"seperateParametersEnabled":true}})),
    ];
    for (field, case) in cases {
        let mut card = database(&case);
        let preset = &mut card["botPresets"][0];
        preset["aiModel"] = json!("reverse_proxy");
        preset["forceReplaceUrl"] = json!("http://127.0.0.1:1/v1/chat/completions");
        let (_directory, mut store, mut intent) = stored(&card);
        let mut host = lore_host();
        host.plugins = Some(PluginCapture { settled: true, replacer_before_request: 1, chat_output: 1, ..Default::default() });
        intent.host = Some(host);
        let root = store.read_root(None).unwrap().value;
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        assert_eq!(admitted(&snapshot), Err(PreparationError::Unsupported(field.into())), "{field}: {case}");
        assert!(matches!(service::reserve_ollama(&mut store, &intent), Err(GenerationError::Preparation(PreparationError::Unsupported(ref name)))
            if name == field), "{field}: {case}");
        assert!(service::active_generations(&store).unwrap().is_empty(), "{field}");
        assert_eq!(store.revision().unwrap(), intent.target.expected_revision, "{field}");
        assert_eq!(store.read_root(None).unwrap().value["statics"], root["statics"], "{field}");
    }

    let mut card = database(&json!({"root":{"aiModel":"reverse_proxy"}, "preset":{"aiModel":null}}));
    card["botPresets"][0].as_object_mut().unwrap().remove("aiModel");
    let (_directory, mut store, intent) = stored(&card);
    assert!(matches!(service::reserve_ollama(&mut store, &intent),
        Err(GenerationError::Preparation(PreparationError::Unsupported(ref field))) if field == "model"));
}

#[test]
fn direct_openai_declines_unsupported_settings_and_protocols_before_dispatch() {
    use crate::native_generation::service::{self, GenerationError};
    for (model, settings, field) in [
        ("gpt-5.5", json!({"cipherChat":true}), "cipherChat"),
        ("deepinfra_deepseek-ai/DeepSeek-V3", json!({"cipherChat":true}), "cipherChat"),
        ("gpt-unregistered-response-api", json!({}), "model"),
    ] {
        let card = database(&json!({ "root": settings, "preset": { "aiModel": model } }));
        let (_directory, mut store, intent) = stored(&card);
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        let refusal = PreparationError::Unsupported(field.into());
        assert_eq!(admitted(&snapshot), Err(refusal.clone()), "{model}");
        assert!(matches!(service::reserve_ollama(&mut store, &intent), Err(GenerationError::Preparation(error)) if error == refusal), "{model}");
        assert!(service::active_generations(&store).unwrap().is_empty(), "{model}");
        assert_eq!(store.revision().unwrap(), intent.target.expected_revision, "{model}");
    }
}

#[test]
fn buffered_and_streamed_replies_admit_card_and_selected_module_output_listeners() {
    use crate::native_generation::inputs::SendMode;
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let listener = json!([{"type":"start","effect":[{"type":"triggerlua","code":"listenEdit('editOutput', function(id, value) return value .. ' edited' end)"}]}]);
    for (model, settings, character) in [
        ("gpt-5.5", json!({"genTime":2}), json!({})),
        ("gpt-5-mini", json!({"genTime":2,"useStreaming":true}), json!({})),
        ("gpt41-mini", json!({"genTime":"2"}), json!({})),
        ("gpt-5-mini", json!({"genTime":2,"useStreaming":true}), json!({"triggerscript":listener.clone()})),
        ("gpt-5.5", json!({"genTime":2}), json!({"triggerscript":listener.clone()})),
        ("gpt41-mini", json!({"genTime":"2"}), json!({"triggerscript":listener.clone()})),
        ("gpt-5.5", json!({"genTime":1}), json!({"triggerscript":listener.clone()})),
        ("novellist", json!({"genTime":1}), json!({"triggerscript":listener.clone()})),
    ] {
        let mut card = database(&json!({ "root": settings.clone(), "preset": { "aiModel": model }, "character": character }));
        card["openAIKey"] = json!("synthetic-multiple-choices-key");
        let (_directory, mut store, intent) = stored(&card);
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        assert_eq!(admitted(&snapshot), Ok(()), "{model} {settings}");
    }
    let module = json!({"id":"selected","trigger":listener});
    for (model, gen_time, streaming) in [
        ("gpt-5.5", 1, false), ("gpt-5.5", 2, false), ("novellist_damsel", 1, false),
        ("gpt-5-mini", 2, true),
    ] {
        let case = json!({"root":{"modules":[module.clone()],"enabledModules":["selected"],"genTime":gen_time,"useStreaming":streaming},
            "preset":{"moduleIntergration":""}});
        let mut card = lore_database(&case);
        card["botPresets"][0]["aiModel"] = json!(model);
        card["openAIKey"] = json!("synthetic-multiple-choices-key");
        let (_directory, mut store, mut intent) = stored(&card);
        intent.host = Some(lore_host());
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        assert_eq!(admitted(&snapshot), Ok(()), "{model} module, genTime {gen_time}");
    }
    // A selected Lua listener can run on Continue, but a declarative module start still cannot.
    for declarative in [false, true] {
        let mut selected = module.clone();
        if declarative {
            selected["trigger"].as_array_mut().unwrap().push(json!({"type":"start","effect":[
                {"type":"v2SetVar","var":"early","value":"yes","operator":"=","valueType":"value","indent":0}
            ]}));
        }
        let case = json!({"root":{"modules":[selected],"enabledModules":["selected"]},"preset":{"moduleIntergration":""},
            "messages":[{"role":"user","chatId":"q","data":"Question."},{"role":"char","chatId":"a","data":"Partial"}]});
        let (_directory, mut store, mut intent) = stored(&lore_database(&case));
        intent.host = Some(lore_host());
        intent.mode = SendMode::Continue { used_continue_tokens: 0 };
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        let expected = if declarative { Err(PreparationError::Unsupported("modules".into())) } else { Ok(()) };
        assert_eq!(admitted(&snapshot), expected, "Continue, declarative start {declarative}");
    }
}

pub(crate) fn openrouter_catalog() -> Value {
    json!({"data":[
        {"id":"synthetic/paid","name":"Paid","pricing":{"prompt":"0","completion":"0.001"},"context_length":32768},
        {"id":"synthetic/first","name":"First","pricing":{"prompt":"0","completion":"0"},"context_length":16384},
        {"id":"synthetic/tied","name":"Tied","pricing":{"prompt":"0","completion":"0"},"context_length":16384},
    ]})
}

#[test]
fn openrouter_admits_instruct_with_free_and_auto_presets() {
    use crate::native_generation::service;
    for model in ["risu/free", "openrouter/auto"] {
        let card = database(&json!({
            "root":{"openrouterKey":"synthetic-router","openrouterRequestModel":"openai/gpt-4o-mini","useInstructPrompt":false},
            "preset":{"aiModel":"openrouter","openrouterRequestModel":model,"useInstructPrompt":true,"instructChatTemplate":"chatml"}
        }));
        let (_directory, mut store, intent) = stored(&card);
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        service::precheck_provider(&snapshot.root, &snapshot.preset, intent.mode, intent.host.as_ref()).unwrap();
        assert_eq!(admitted(&snapshot), Ok(()), "{model}");
        service::reserve_ollama(&mut store, &intent).unwrap();
    }
}

// Unknown formats keep the Ollama protocol. All three alternative formats use a provider prompt.
#[test]
fn ollama_cloud_request_formats_select_the_corresponding_prompt() {
    for (format, key, provider_prompt) in [
        (json!(2), "synthetic-ollama-key", true),
        (json!(0), "synthetic-ollama-key", true),
        (json!(18), "synthetic-ollama-key", true),
        (json!(0), "", true),
        (json!(15), "", false),
        (json!(4), "", false),
        (json!("2"), "", false),
        (json!(2), "", true),
        (json!(18), "", true),
    ] {
        let card = database(&json!({"preset":{"aiModel":"ollama-cloud"}, "root":{"ollamaRequestFormat":format,"ollamaApiKey":key,
            "claudeAPIKey":"synthetic-claude-key","openAIKey":"synthetic-openai-key","ollamaCloudModel":"synthetic-cloud"}}));
        let (_directory, mut store, intent) = stored(&card);
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        assert_eq!(admitted(&snapshot), Ok(()), "{format} {key:?}");
        assert_eq!(prepare_ollama(&snapshot).unwrap().messages.is_empty(), provider_prompt, "{format} {key:?}");
    }
}

#[test]
fn direct_gemini_declines_out_of_scope_options_before_dispatch() {
    use crate::native_generation::service::{self, GenerationError};
    let custom = |preset: Value, mut patch: Value| {
        patch["preset"] = json!({"customAPIFormat":5,"customProxyRequestModel":"gemini-2.5-pro","forceReplaceUrl":"https://proxy.example.test/gemini"});
        for (key, value) in preset.as_object().unwrap() { patch["preset"][key] = value.clone(); }
        patch
    };
    for (model, patch, field) in [
        // The Custom API in the Gemini format falls under the same static declines.
        ("reverse_proxy", custom(json!({"customAPIFormat":6}), json!({})), "model"),
        // The count API prints the stored key into its URL.
        ("gemini-flash-latest", json!({"root":{"googleClaudeTokenizing":true,"google":{"accessToken":7}}}), "tokenizer"),
        ("gemini-unregistered-flash", json!({}), "model"),
        ("gemini-2.5-flash-image-vertex", json!({"preset":{"enableCustomFlags":true,"customFlags":[1]}}), "model"),
        ("gemini-flash-latest-vertex", json!({"preset":{"enableCustomFlags":true,"customFlags":[3]}}), "model"),
    ] {
        let mut card = database(&patch);
        if card["google"].is_null() { card["google"] = json!({"accessToken":"synthetic"}); }
        card["botPresets"][0]["aiModel"] = json!(model);
        let (_directory, mut store, intent) = stored(&card);
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        let refusal = PreparationError::Unsupported(field.into());
        assert_eq!(admitted(&snapshot), Err(refusal.clone()), "{model}: {field}");
        assert!(matches!(service::reserve_ollama(&mut store, &intent), Err(GenerationError::Preparation(error)) if error == refusal));
        assert!(service::active_generations(&store).unwrap().is_empty());
        assert_eq!(store.revision().unwrap(), intent.target.expected_revision);
    }
    // Output triggers count with the main model even when another model receives the request.
    for (base, target, use_api, remote) in [
        ("gemini-flash-latest", "ollama-hosted", true, true),
        ("gemini-flash-latest", "ollama-hosted", false, false),
        ("ollama-hosted", "gemini-flash-latest", true, false),
    ] {
        let card = database(&json!({
            "root":{"google":{"accessToken":"synthetic"},"googleClaudeTokenizing":use_api},
            "preset":{"aiModel":base,"seperateModelsForAxModels":true,"seperateModels":{"model":target}},
            "character":{"triggerscript":[{"type":"output","conditions":[],"effect":[
                {"type":"v2Tokenize","value":"Hello friend","valueType":"value","outputVar":"tokens","indent":0}
            ]}]}
        }));
        let (_directory, mut store, intent) = stored(&card);
        let preview = store.generation_preview_snapshot(&intent, true);
        let reserved = service::reserve_ollama(&mut store, &intent);
        if remote {
            assert!(matches!(preview, Err(GenerationError::Preparation(PreparationError::Unsupported(name))) if name == "triggers"));
            assert!(matches!(reserved, Err(GenerationError::Preparation(PreparationError::Unsupported(name))) if name == "triggers"));
            assert!(service::active_generations(&store).unwrap().is_empty());
            assert_eq!(store.revision().unwrap(), intent.target.expected_revision);
        } else {
            assert!(preview.is_ok() && reserved.is_ok(), "{base} to {target}");
        }
    }
    let image = "gemini-2.5-flash-image";
    let text = "gemini-flash-lite-latest";
    let vertex_image = "gemini-2.5-flash-image-vertex";
    let vertex_text = "gemini-flash-latest-vertex";
    for (model, target, enabled, streaming) in [
        (image, None, false, false), (text, None, true, false), (text, None, false, true),
        (text, Some(image), false, false), (image, Some(text), false, true),
        (vertex_image, None, false, false), (vertex_text, None, true, false), (vertex_text, None, false, true),
        (text, Some(vertex_image), false, false), (vertex_image, Some(text), false, true),
    ] {
        let card = database(&json!({"root":{"google":{"accessToken":"synthetic"},"useStreaming":true},
            "preset":{"aiModel":model,"outputImageModal":enabled,"seperateModelsForAxModels":target.is_some(),"seperateModels":{"model":target}}}));
        let (_directory, mut store, intent) = stored(&card);
        let (_, reserved, ..) = store.generation_reserve_ollama(&intent, None).unwrap();
        assert_eq!(reserved, streaming, "image reservation is buffered: {model}, target={target:?}, preset={enabled}");
        assert_eq!(store.read_root(None).unwrap().value["useStreaming"], true);
    }
    // An image response can carry a tool call. A preview cannot list the selected tools.
    for (model, enabled) in [(vertex_image, false), (vertex_text, true)] {
        let card = database(&json!({"root":{"google":{"accessToken":"synthetic"},"useStreaming":true,
                "modules":[{"id":"tool","mcp":{"url":"internal:dice"}}],"enabledModules":["tool"]},
            "preset":{"aiModel":model,"outputImageModal":enabled}}));
        let (_directory, mut store, intent) = stored(&card);
        assert!(matches!(store.generation_preview_snapshot(&intent, true),
            Err(GenerationError::Preparation(PreparationError::Unsupported(name))) if name == "tools.loop"), "{model}");
        let (_, streaming, ..) = store.generation_reserve_ollama(&intent, None).unwrap();
        assert!(!streaming, "{model} with tools must buffer image output");
    }
    // TypeScript counts a Custom API send with its own tokenizer setting, and a stock model through the count API.
    for (model, patch) in [("reverse_proxy", custom(json!({}), json!({"root":{"googleClaudeTokenizing":true}}))),
        ("gemini-flash-latest", json!({"root":{"googleClaudeTokenizing":true}}))] {
        let mut card = database(&patch);
        card["google"] = json!({"accessToken":"synthetic"});
        card["botPresets"][0]["aiModel"] = json!(model);
        let (_directory, mut store, intent) = stored(&card);
        assert_eq!(admitted(&store.generation_preparation_snapshot(&intent).unwrap()), Ok(()), "{model}");
    }
}

#[test]
fn send_triggers_read_the_captured_environment() {
    use crate::native_generation::prepare::prepare_ollama_owned;
    let card = database(&json!({
        "preset": {"maxContext":8192, "mainPrompt":concat!(
            "{{screen_width}}x{{screen_height}} {{metadata::version}} {{metadata::major}} ",
            "{{metadata::lang}} {{metadata::browserLocale}} {{metadata::modelname}} {{metadata::maxcontext}} {{trigger_id}}")},
        "character": {"triggerscript":[{"type":"start","conditions":[],"effect":[
            {"type":"v2SetVar","operator":"=","var":"observed","valueType":"value","indent":0,"value":concat!(
                "{{screenwidth}}x{{screenheight}} {{metadata::local}} {{metadata::risutype}} ",
                "{{metadata::mobile}} {{metadata::node}} {{metadata::imateapot}} {{triggerid}}")}
        ]}]}
    }));
    let (_directory, mut store, mut intent) = stored(&card);
    intent.host = Some(serde_json::from_value(json!({
        "timeZone":{"transitions":[[0,0]],"end":4_000_000_000_000_i64}, "regexExcluded":false,
        "cbs":{"screenWidth":1280,"screenHeight":720,"appVersion":"21.2.0","language":"ko","browserLanguage":"fr-CA","triggerId":"send-click"}
    })).unwrap());
    let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
    let attempt = prepare_ollama_owned(&snapshot);
    let turn = attempt.result.unwrap().turn();
    assert_eq!(turn.messages[0].content, "1280x720 21.2.0 21 ko fr-CA Local 8192 send-click");
    assert_eq!(attempt.variables.assignments, [("observed".to_owned(), json!("1280x720 1 local 0 0 🫖 null"))]);
}

#[test]
fn send_triggers_read_the_captured_model_metadata() {
    use crate::native_generation::prepare::prepare_ollama_owned;
    for (model, key, expected) in [
        ("gemini-flash-lite-latest", "modelinternalid", Some("gemini-flash-lite-latest")),
        ("gemini-flash-lite-latest", "version", None),
        ("deepinfra_deepseek-ai/DeepSeek-V3", "modelinternalid", Some("deepseek-ai/DeepSeek-V3")),
    ] {
        let card = database(&json!({
            "root": {"aiModel":"ollama-hosted","google":{"accessToken":"synthetic"}},
            "preset": {"aiModel":model},
            "character": {"triggerscript":[{"type":"start","conditions":[],"effect":[
                {"type":"v2SetVar","operator":"=","var":"key","valueType":"value","value":key,"indent":0},
                {"type":"v2SetVar","operator":"=","var":"observed","valueType":"value","value":"{{metadata::{{getvar::key}}}}","indent":0}
            ]}]}
        }));
        let (_directory, mut store, intent) = stored(&card);
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        assert_eq!(admitted(&snapshot), Ok(()));
        let attempt = prepare_ollama_owned(&snapshot);
        if let Some(expected) = expected {
            assert!(attempt.result.is_ok());
            assert!(attempt.variables.assignments.contains(&("observed".into(), json!(expected))));
        } else {
            assert_eq!(attempt.result.map(|_| ()), Err(PreparationError::Unsupported("cbs.metadata".into())));
        }
    }
}

#[test]
fn responses_search_follows_send_settings_and_accepts_schema() {
    use crate::native_generation::{prepare::openai_request_body, service::GenerationError};
    let tool_history = |id: &str| json!({
        "preset": {"aiModel":"gpt-5.5-response-api"},
        "conversation": {"toolCalls":{"known":{"call":{"id":"known","name":"synthetic"}}}},
        "messages": [
            {"role":"char","chatId":"assistant","data":format!("<tool_call> {id}\u{f100}synthetic</tool_call>")},
            {"role":"user","chatId":"user","data":"Continue the story."}
        ]
    });
    for streaming in [false, true] {
        let card = database(&json!({
            "root":{"useStreaming":streaming,"openAIKey":"synthetic-model-tools-key"},
            "preset":{"aiModel":"gpt-5.5-response-api","modelTools":["search"],"jsonSchemaEnabled":true,
                "jsonSchema":r#"{"type":"object","properties":{"answer":{"type":"string"}}}"#,"extractJson":"answer"}
        }));
        let (_directory, mut store, intent) = stored(&card);
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        assert_eq!(admitted(&snapshot), Ok(()), "streaming={streaming}");
        let (_, reserved, ..) = store.generation_reserve_ollama(&intent, None).unwrap();
        assert_eq!(reserved, streaming);
    }
    for id in ["known", "missing"] {
        let mut card = database(&tool_history(id));
        card["openAIKey"] = json!("synthetic-responses-tool-history-key");
        let (_directory, mut store, intent) = stored(&card);
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        assert_eq!(admitted(&snapshot), Ok(()), "{id}");
    }
    // Search follows the request model and the bound preset even without a selected MCP.
    for (model, target, tools, search) in [
        ("gpt-5.5-response-api", None, json!(["search"]), true),
        ("gpt-5.5", Some("gpt-5.5-response-api"), json!(["search"]), true),
        ("reverse_proxy", None, json!(["search"]), true),
        ("ollama-cloud", None, json!(["search"]), true),
        ("gpt-5.5-response-api", None, json!(["synthetic"]), false),
        ("gpt-5.5-response-api", None, json!("synthetic"), false),
        ("gpt-5.5-response-api", None, json!("websearch"), false),
        ("gpt-5.5-response-api", None, json!({"search":true}), false),
        ("gpt-5.5-response-api", None, json!(null), false),
        ("gpt-5.5", None, json!(["search"]), false),
        ("ollama-hosted", None, json!(["search"]), false),
    ] {
        let mirror = if search { json!([]) } else { json!(["search"]) };
        let mut card = database(&json!({
            "preset":{"aiModel":model,"modelTools":tools,"seperateModelsForAxModels":target.is_some(),"seperateModels":{"model":target}},
            "root":{"openAIKey":"synthetic-model-tools-key","ollamaRequestFormat":18,"ollamaCloudModel":"synthetic-cloud",
                "ollamaApiKey":"synthetic-cloud-key","modelTools":mirror,"customTokenizer":"tik"}
        }));
        if model == "reverse_proxy" {
            let preset = &mut card["botPresets"][0];
            preset["customAPIFormat"] = json!(18);
            preset["customProxyRequestModel"] = json!("synthetic-proxy-model");
            preset["forceReplaceUrl"] = json!("https://synthetic-proxy.invalid/v1/responses");
        }
        for streaming in [false, true] {
            card["useStreaming"] = json!(streaming);
            let (_directory, mut store, intent) = stored(&card);
            let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
            let case = format!("{model} {target:?} {tools} streaming={streaming}");
            assert_eq!(admitted(&snapshot), Ok(()), "{case}");
            if search || tools == "websearch" || tools.is_object() {
                assert!(matches!(store.generation_preview_snapshot(&intent, true),
                    Err(GenerationError::Preparation(PreparationError::Unsupported(name))) if name == "tools"), "{case}");
            }
            if model == "ollama-hosted" { continue; }
            let body = openai_request_body(&snapshot, &effect_budget());
            if search {
                assert_eq!(body["stream"], streaming, "{case}");
                assert_eq!(body["tools"], json!([{"type":"web_search_preview"}]), "{case}");
            } else { assert!(body.get("tools").is_none(), "{case}"); }
        }
    }
}

#[test]
fn mistral_routes_admit_stored_tool_history() {
    let card = |preset: &Value, id: &str| database(&json!({
        "preset": preset,
        "conversation": {"toolCalls":{"known":{"call":{"id":"known","name":"synthetic"}}}},
        "messages": [
            {"role":"char","chatId":"assistant","data":format!("Looked it up.<tool_call>{id}\u{f100}synthetic</tool_call>")},
            {"role":"user","chatId":"user","data":"Continue the story."}
        ]
    }));
    for preset in [json!({"aiModel":"mistral-small-latest"}),
        json!({"aiModel":"reverse_proxy","customAPIFormat":4,"forceReplaceUrl":"http://127.0.0.1:1/v1/chat/completions"})] {
        for id in ["known", "missing"] {
            let (_directory, mut store, intent) = stored(&card(&preset, id));
            let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
            assert_eq!(admitted(&snapshot), Ok(()), "{preset} {id}");
        }
    }
}

#[test]
fn anthropic_refuses_unserved_features_before_reservation() {
    use crate::native_generation::{cbs::PluginCapture, service::{self, GenerationError}};

    let cases = [
        ("model", json!({"preset":{"aiModel":"reverse_proxy","customAPIFormat":17}})),
        ("model", json!({"preset":{"aiModel":"dynamic_anthropic_synthetic"}})),
        ("model", json!({"preset":{"aiModel":"reverse_proxy","customAPIFormat":"2"}})),
        ("requestBuild", json!({"root":{"seperateParametersByModel":true},"preset":{"seperateParametersEnabled":true}})),
    ];
    for (name, patch) in cases {
        let mut data = database(&patch);
        if patch["preset"]["aiModel"].is_null() { data["botPresets"][0]["aiModel"] = json!("claude-sonnet-4-6"); }
        let (_directory, mut store, mut intent) = stored(&data);
        let mut host = lore_host();
        host.plugins = Some(PluginCapture { settled: true, ..Default::default() });
        intent.host = Some(host);
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        let expected = PreparationError::Unsupported(name.into());
        assert_eq!(admitted(&snapshot), Err(expected.clone()), "{name}: {patch}");
        assert!(matches!(service::reserve_ollama(&mut store, &intent), Err(GenerationError::Preparation(error)) if error == expected),
            "{name}: {patch}");
        assert!(service::active_generations(&store).unwrap().is_empty(), "{name}");
        assert_eq!(store.revision().unwrap(), intent.target.expected_revision, "{name}");
    }
}

#[test]
fn plugin_participation_uses_the_reservation_capture() {
    use crate::native_generation::{cbs::PluginCapture, prepare::admit_ollama, service::{self, GenerationError}};
    let empty = PluginCapture { settled: true, ..Default::default() };
    let cases = [
        ("no host", true, None, Some("plugins")),
        ("no plugin report", true, Some(None), Some("plugins")),
        ("empty report", true, Some(Some(empty.clone())), None),
        ("still starting", false, Some(Some(PluginCapture { settled: false, ..empty.clone() })), Some("plugins.starting")),
        ("editprocess", false, Some(Some(PluginCapture { edit_process: 1, ..empty.clone() })), None),
        ("editoutput", false, Some(Some(PluginCapture { edit_output: 1, ..empty.clone() })), None),
        ("streamed editoutput", false, Some(Some(PluginCapture { edit_output: 1, ..empty.clone() })), None),
        ("before request", false, Some(Some(PluginCapture { replacer_before_request: 1, ..empty.clone() })), None),
        ("after request", false, Some(Some(PluginCapture { replacer_after_request: 1, ..empty.clone() })), None),
        ("chat output", false, Some(Some(PluginCapture { chat_output: 1, ..empty.clone() })), None),
        ("body interceptors", true, Some(Some(PluginCapture { body_intercepters: 1, ..empty.clone() })), None),
        ("large counts", false, Some(Some(PluginCapture { edit_process: u32::MAX, edit_output: u32::MAX, ..empty.clone() })), None),
    ];
    for (name, enabled, plugins, unsupported) in cases {
        let streaming = name.starts_with("streamed");
        let card = database(&json!({"root":{"plugins":[{"name":"synthetic", "enabled":enabled, "version":"3.0"}], "useStreaming": streaming}}));
        let (_directory, mut store, mut intent) = stored(&card);
        intent.host = plugins.map(|plugins| {
            let mut host = lore_host();
            host.plugins = plugins;
            host
        });
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        let result = admit_ollama(&snapshot).map(|_| ());
        let reservation = service::reserve_ollama(&mut store, &intent);
        if let Some(field) = unsupported {
            let refusal = PreparationError::Unsupported(field.into());
            assert_eq!(result, Err(refusal.clone()), "{name}");
            assert!(matches!(reservation, Err(GenerationError::Preparation(error)) if error == refusal), "{name}");
            assert!(service::active_generations(&store).unwrap().is_empty(), "{name}");
        } else {
            assert_eq!(result, Ok(()), "{name}");
            assert!(reservation.is_ok(), "{name}: {reservation:?}");
        }
        assert_eq!(store.revision().unwrap(), intent.target.expected_revision, "{name}");
    }
}

// Local time requires a fitting captured zone, or the owned run declines it. Root Rust case mapping runs without a host
// capture.
#[test]
fn time_checks_the_host_capture_and_case_uses_rust_tables() {
    use crate::native_generation::service::{self, PreparedGeneration};
    let reserve = |prompt: &str, host: HostCapture| {
        let (_directory, mut store, mut intent) = stored(&database(&json!({"preset":{"mainPrompt":prompt}})));
        intent.host = Some(host);
        let ticket = service::reserve_ollama(&mut store, &intent).unwrap_or_else(|error| panic!("{prompt}: {error:?}"));
        match service::prepare_reserved_ollama(&mut store, &ticket).unwrap() {
            PreparedGeneration::Ready { .. } => None,
            PreparedGeneration::Failed { error: PreparationError::Unsupported(name), .. } => Some(name),
            outcome => panic!("{prompt}: {outcome:?}"),
        }
    };
    let now = i64::try_from(now()).unwrap();
    let (day, end) = (86_400_000, now + 86_400_000);
    // From more than a year back, which a format's day of the year reads.
    let start = now - 400 * day;
    let zone = |transitions: Vec<(i64, i64)>| HostCapture::new(transitions, end);
    let (_directory, mut store, intent) = stored(&database(&json!({"preset":{"mainPrompt":concat!("{{lower::I}} {{upper::a", "\u{a7d3}", "}} {{trigger_id}}")}})));
    let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
    assert_eq!(prepare_ollama(&snapshot).unwrap().messages[0].content, "i A\u{a7d2} null");
    for (prompt, host, refusal) in [
        ("{{date}} {{time}} {{date::HH:mm DDDD}}", zone(vec![(start, 3_600_000)]), None),
        ("{{date::YYYY::1000}}", zone(vec![(start, 0)]), Some("cbs.local-time")),
        // An hour ahead, so the clock cannot pass it while the rows run.
        ("{{date}}", zone(vec![(now + 3_600_000, 0)]), Some("cbs.local-time")),
        ("{{date}}", zone(vec![(start, 0), (start - 1, 0)]), Some("cbs.local-time")),
        ("{{date}}", zone(vec![(start, day)]), Some("cbs.local-time")),
        ("{{date}}", zone(vec![(start, 0), (end, 0)]), Some("cbs.local-time")),
        ("{{date}}", zone(Vec::new()), Some("cbs.local-time")),
        ("{{date}}", zone((0..1025).map(|k| (start + k, 0)).collect()), Some("cbs.local-time")),
        ("{{date}}", HostCapture::new(vec![(start, 0)], 8_640_000_000_000_001), Some("cbs.local-time")),
        ("{{date}}", zone((0..1024).map(|k| (start + k, 0)).collect()), None),
        ("{{date}}", zone(vec![(start, 0), (now - 1_000, -day + 1)]), None),
    ] {
        assert_eq!(reserve(prompt, host).as_deref(), refusal, "{prompt}");
    }
}

// `requestNovelAI`, `requestOpenAILegacyInstruct` and `requestEcho` name no body interceptor, so a registered one does not
// refuse their sends.
#[test]
fn plain_text_routes_admit_registered_body_interceptors() {
    use crate::native_generation::cbs::PluginCapture;
    for (model, root) in [("novelai", json!({"novelai": {"token": "synthetic-novelai-token"}})),
        ("instructgpt35", json!({"openAIKey": "sk-synthetic-legacy-key"})), ("echo_model", json!({}))] {
        let card = database(&json!({"root": root, "preset": {"aiModel": model}}));
        let (_directory, mut store, mut intent) = stored(&card);
        let mut host = lore_host();
        host.plugins = Some(PluginCapture { settled: true, body_intercepters: 1, ..Default::default() });
        intent.host = Some(host);
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        assert_eq!(admitted(&snapshot), Ok(()), "{model}");
    }
}

// The model records the CBS stage reads are `getModelInfo` as the TS oracle recorded them.
#[test]
fn the_static_model_record_is_the_recorded_typescript_record() {
    let expected: Value = serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/cbs/model-info.expected.json")).unwrap();
    use crate::native_generation::cbs::{OLLAMA_CLOUD, OLLAMA_HOSTED};
    for (id, record) in [("ollama-hosted", OLLAMA_HOSTED), ("ollama-cloud", OLLAMA_CLOUD)] {
        let case = expected["cases"].as_array().unwrap().iter().find(|case| case["id"] == id).unwrap();
        assert_eq!(case["result"]["json"], record, "{id}");
    }
}

// Stored records reach the machine as `JSON.parse` reads their JSON: property order, numbers and text.
#[test]
fn stored_records_reach_the_machine_as_json_parse_reads_them() {
    use crate::native_generation::prepare::record_value;
    use risunest_ir::{json::stringify, parse_json, Budget, Limits};
    let budget = Budget::new(Limits { max_owned_bytes: 1 << 28, max_json_bytes: 1 << 24, max_text_units: 1 << 24, max_values: 1 << 22,
        max_depth: 128, max_work: usize::MAX / 4 }, std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false))).unwrap();
    let text = |value: &risunest_ir::Value| String::from_utf16(&stringify(value, &budget).unwrap().unwrap().units().collect::<Vec<_>>()).unwrap();
    let mut records = vec![database(&json!({}))];
    records.push(serde_json::from_str(r#"{"b":1,"10":"ten","2":[1.5,-0.0,1e300,9007199254740993,0.1],"a":{"01":true,"4294967295":null,
        "4294967294":"last index","x":"�é😀é"},"0":{}}"#).unwrap());
    for record in records {
        let direct = record_value(&record, &budget).unwrap();
        let parsed = parse_json(&serde_json::to_string(&record).unwrap(), &budget).unwrap();
        assert_eq!(text(&direct), text(&parsed));
    }
    let indexed = record_value(&json!({"b":1,"10":2,"2":3,"a":4}), &budget).unwrap();
    assert_eq!(text(&indexed), r#"{"2":3,"10":2,"b":1,"a":4}"#);
}

// TS replaces isolated surrogates before every native save (`nativePersistenceValue.ts`), the native commit decoder
// rejects one that bypasses it, and the replacement character reaches the prompt unchanged.
#[test]
fn isolated_surrogates_never_reach_preparation() {
    let envelope = |text: &str| format!(r#"{{"commit":{{"expectedRevision":1,"root":{{"note":"{text}"}}}},"assetAliases":[]}}"#);
    assert!(crate::persistent_commit_raw::decode_envelope(envelope(r"�").as_bytes()).is_ok());
    for isolated in [r"H\ud800x", r"L\udc00y", r"\udc00\ud800"] {
        assert!(crate::persistent_commit_raw::decode_envelope(envelope(isolated).as_bytes()).is_err(), "{isolated}");
    }
    let data = "H\u{fffd}xL\u{fffd}yP\u{1f600}De\u{301}";
    let (_directory, mut store, intent) = stored(&database(&json!({"messages":[{"role":"user","data":data,"chatId":"repaired"}]})));
    let prepared = prepare_ollama(&store.generation_preparation_snapshot(&intent).unwrap()).unwrap();
    assert!(prepared.messages.iter().any(|message| message.role == "user" && message.content == data), "{:?}", prepared.messages);
}

#[test]
fn isolated_units_created_during_preparation_are_replaced_in_the_wire_body() {
    use crate::native_generation::{prepare::preparation_from_outcome, service};
    use risunest_ir::{chat::{PromptMessage, Role}, Text};
    use risunest_prompt::machine::{PromptOutcome, PromptOutput};
    let (_directory, mut store, intent) = stored(&database(&json!({})));
    let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
    let budget = effect_budget();
    let message = PromptMessage::new(Role::User, Text::from_units(&[0xD800, 0xE9B8, b'x' as u16, 0xE9B9, 0xDC00], &budget).unwrap());
    let outcome = PromptOutcome::Ready(PromptOutput { prompt_text: None, messages: vec![message], input_tokens: 8.0, output_tokens: 64.0, max_tokens: 64.0,
        max_context: 4096.0, biases: Vec::new(), effects: Vec::new() });
    let prepared = preparation_from_outcome(&snapshot, Ok(outcome), Vec::new()).result.unwrap().turn();
    let body: Value = serde_json::from_slice(&service::wire_body(&snapshot, &prepared)).unwrap();
    assert_eq!(body["messages"], json!([{"role":"user","content":"\u{fffd}{x}\u{fffd}"}]));
}

// An unsupported editprocess pattern declines before reservation. Exceeding a search limit during execution
// fails the owned send. Exclusion runs only character regex.
#[test]
fn editprocess_scripts_run_natively_or_decline() {
    use crate::native_generation::{operation::Phase, service::{self, GenerationError}};
    let now = i64::try_from(now()).unwrap();
    let host = |excluded| HostCapture::new(vec![(now - 400 * 86_400_000, 0)], now + 86_400_000)
        .with_regex_excluded(excluded);
    let script = |pattern: &str, out: &str, flag: &str| json!({"type":"editprocess","in":pattern,"out":out,"flag":flag,"ableFlag":!flag.is_empty()});
    let reserve = |patch: &Value, host: HostCapture| {
        let (directory, store, mut intent) = stored(&database(patch));
        intent.host = Some(host);
        (directory, store, intent)
    };
    let declines = [
        (json!({}), script("[a]", "x", "gv"), "regex.engine"),
    ];
    for (character, script, refusal) in declines {
        let mut character = character;
        character["customscript"] = json!([script]);
        let patch = json!({"character":character});
        let refusal = PreparationError::Unsupported(refusal.into());
        let (_directory, mut store, intent) = reserve(&patch, host(false));
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        assert_eq!(admitted(&snapshot), Err(refusal.clone()), "{patch}");
        assert!(matches!(service::reserve_ollama(&mut store, &intent), Err(GenerationError::Preparation(error)) if error == refusal), "{patch}");
        assert_eq!(store.revision().unwrap(), intent.target.expected_revision);
        assert!(service::active_generations(&store).unwrap().is_empty(), "{patch}");
    }
    let limit = json!({"character":{"firstMessage":"a".repeat(40),"customscript":[script("(a+)+b", "x", "")]}});
    let (_directory, mut store, intent) = reserve(&limit, host(false));
    assert_eq!(owned_failure(&mut store, &intent), Ok((PreparationError::Unsupported("regex.limit".into()), Phase::Failed)));
    let prepared = |patch: &Value, host: HostCapture| {
        let (_directory, mut store, intent) = reserve(patch, host);
        prepare_ollama(&store.generation_preparation_snapshot(&intent).unwrap()).unwrap().messages
    };
    let greeting = |messages: &[crate::native_generation::prepare::PreparedMessage], expected: &str| {
        assert!(messages.iter().any(|message| message.role == "assistant" && message.content == expected), "{expected}: {messages:?}");
    };
    // The greeting precedes history. Equal text at different chat indices still produces separate events.
    let patch = json!({"character":{"emotionImages":[["happy","assets/happy.png"],["sad","assets/sad.png"],["calm","assets/calm.png"]],
        "customscript":[script("greeting", "@@emo sad", ""), script("greeting", "@@emo calm", ""),
            script("greeting", "@@emo happy", ""), script("Again", "@@emo sad", ""), script("Last", "@@emo calm", ""),
            script("absent", "@@emo happy", "")]},
        "messages":[{"role":"user","data":"Again","chatId":"a"},{"role":"char","data":"Again","chatId":"b"},
            {"role":"user","data":"Last","chatId":"c"}]});
    let emotions = |patch: &Value| {
        let (_directory, mut store, intent) = reserve(patch, host(false));
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        assert_eq!(admitted(&snapshot), Ok(()), "{patch}");
        let attempt = prepare_ollama_with(&snapshot, &Draws::Fresh);
        greeting(&attempt.result.unwrap().turn().messages, "Synthetic greeting.");
        attempt.process_emotions
    };
    assert_eq!(emotions(&patch), ["calm", "happy", "sad", "sad", "calm"]);
    // A greeting has no history row, so the directive is an ordinary replacement.
    let inject = json!({"character":{"customscript":[script("greeting", "@@inject", "")]}});
    greeting(&prepared(&inject, host(false)), "Synthetic @@inject.");
    // A matching pattern without a usable emotion image leaves the greeting unchanged.
    for images in [json!([["sad","assets/sad.png"]]), json!([["happy"]])] {
        let patch = json!({"character":{"emotionImages":images,"customscript":[script("greeting", "@@emo happy", "")]}});
        assert!(emotions(&patch).is_empty());
    }
    // Rust runs Unicode property and case-insensitive patterns.
    let unicode = json!({"character":{"customscript":[script("\\p{Lu}", "U", "gu"), script("\u{c9}", "e", "gi")],
        "firstMessage":"Synthetic \u{e9}greeting."}});
    greeting(&prepared(&unicode, host(false)), "Uynthetic egreeting.");
    let malformed = json!({"character":{"firstMessage":"Take 7 steps.",
        "customscript":[null, {"type":"editprocess","in":7,"out":false}]}});
    greeting(&prepared(&malformed, host(false)), "Take false steps.");
    // `presetRegex` runs before the character's scripts, and not at all in a start that excludes regex.
    let ordered = json!({"preset":{"regex":[script("greeting", "PRESET", "")]},"character":{"customscript":[script("Synthetic", "CHAR", "")]}});
    greeting(&prepared(&ordered, host(false)), "CHAR PRESET.");
    greeting(&prepared(&ordered, host(true)), "CHAR greeting.");
}

// Every refusal name the route can return maps to the lane that removes it.
#[test]
fn every_admission_refusal_is_in_the_ledger() {
    use std::collections::BTreeSet;
    // Names built at run time include boolean options, host refusals and pattern-engine limits.
    // `lua-host` and `lua-std` stand for the `lua-host:<name>` and `lua-std:<name>` declines of the Lua screen; `lua-host`
    // also for the Lua host's failures without a label of their own.
    // The provider projectors and request builds also forward reachable core errors for authorization and parameter overrides.
    const BUILT: [&str; 13] = [
        "lua", "plugins", "hostRequest", "regex-pattern-units", "regex-alternation-depth",
        "regex-compiled-bytes", "unicode_sets", "regex_nesting_depth", "lua-host", "lua-std", "header-name-non-ascii", "max-tokens-form",
        "memory-local-embedding"];
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let ledger: Value = serde_json::from_slice(&std::fs::read(manifest.join("../tests/fixtures/rust-core/admission-ledger.json")).unwrap()).unwrap();
    let listed: BTreeSet<String> = ledger["refusals"].as_object().unwrap().keys().cloned().collect();
    for (name, entry) in ledger["refusals"].as_object().unwrap() {
        assert!(entry["lane"].as_str().is_some_and(|lane| !lane.is_empty()), "{name}");
    }
    let tests = regex::Regex::new(r"(?m)^#\[cfg\(test\)\]\r?\n(?:pub(?:\(crate\))? )?mod \w+ \{").unwrap();
    // Each form separately, since a field-named `literal` call can hold an `unsupported` call. The prompt helpers that
    // convert a stored value take the name they refuse with as an argument.
    let refusals = [r#"unsupported\("([^"]+)"\)"#, r#"Unsupported\("([^"]+)""#, r#"Unsupported\(Cow::Borrowed\("([^"]+)"\)\)"#, r#"\bdecline\("(memory[^"]*)"\)"#,
        r#"\bliteral\([^;\n]*?, "([A-Za-z]+)"\)\?"#, r#"\b(?:js::string|js::number|text_or)\([^;\n]*?, "([A-Za-z.]+)", &?budget\)"#,
        r#"\bto_number\([^;\n]*?, "([A-Za-z-]+)", budget\)"#, r#"\.truthy_text\("([A-Za-z-]+)"\)"#]
        .map(|pattern| regex::Regex::new(pattern).unwrap());
    // The buffered reverse proxy also forwards the shared request parameter refusals.
    let mut sources = vec![manifest.join("src/persistent_store/generation.rs"), manifest.join("src/native_tokenizer.rs"),
        manifest.join("src/cbs_records.rs"),
        manifest.join("../crates/core/providers/src/common/params.rs"),
        manifest.join("../crates/core/providers/src/google/project.rs"),
        manifest.join("../crates/core/providers/src/novelai/project.rs"),
        manifest.join("../crates/core/providers/src/novellist/project.rs"),
        manifest.join("../crates/core/providers/src/legacy_instruct/project.rs")];
    for directory in ["src/native_generation", "../crates/core/prompt/src", "../crates/core/records/src", "../crates/core/lorebook/src"] {
        for entry in std::fs::read_dir(manifest.join(directory)).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_str().unwrap();
            if name.ends_with(".rs") && !name.ends_with("_tests.rs") { sources.push(path); }
        }
    }
    let mut found = BTreeSet::new();
    for path in sources {
        let source = std::fs::read_to_string(&path).unwrap();
        let production = tests.find(&source).map_or(source.as_str(), |test| &source[..test.start()]);
        for pattern in &refusals {
            found.extend(pattern.captures_iter(production).map(|captures| {
                let name = &captures[1];
                match name.split_once(':') {
                    Some((family @ ("lua-host" | "lua-std"), _)) => family.to_owned(),
                    _ => name.to_owned(),
                }
            }));
        }
    }
    found.extend(BUILT.iter().map(|name| (*name).to_owned()));
    assert_eq!(found.difference(&listed).collect::<Vec<_>>(), Vec::<&String>::new(), "refusals missing from the ledger");
    assert_eq!(listed.difference(&found).collect::<Vec<_>>(), Vec::<&String>::new(), "ledger names no source refuses");
}

// `characterFormatUpdate` sets a missing greeting index to the character's `firstMsgIndex`, then -1.
#[test]
fn a_missing_greeting_index_reads_the_character_default() {
    let cases = [
        (without_greeting_index(&json!({})), "Synthetic greeting."),
        (without_greeting_index(&json!({"character":{"firstMsgIndex":0}})), "Alternate greeting."),
        (database(&json!({"conversation":{"fmIndex":null},"character":{"firstMsgIndex":0}})), "Alternate greeting."),
    ];
    for (database, greeting) in cases {
        let (_directory, mut store, intent) = stored(&database);
        let prepared = prepare_ollama(&store.generation_preparation_snapshot(&intent).unwrap()).unwrap();
        let greetings: Vec<&str> = prepared.messages.iter().map(|message| message.content.as_str())
            .filter(|content| ["Synthetic greeting.", "Alternate greeting."].contains(content)).collect();
        assert_eq!(greetings, [greeting], "{:?}", prepared.messages);
    }
}

// The durable store assigns a chat ID before Send. Direct snapshots treat missing and empty IDs alike.
#[test]
fn missing_and_empty_chat_ids_share_the_same_hash_read() {
    let main = "{{pick::a::b}} {{rollp::2d6}}";
    let (_directory, mut store, intent) = stored(&database(&json!({"preset":{"mainPrompt":main}})));
    let mut snapshot = store.generation_preparation_snapshot(&intent).unwrap();
    snapshot.history.conversation.as_object_mut().unwrap().remove("id");
    let absent = prepare_ollama(&snapshot).unwrap().messages;
    snapshot.history.conversation["id"] = json!("");
    let empty = prepare_ollama(&snapshot).unwrap().messages;
    assert_eq!(absent, empty);
    let (choice, roll) = absent[0].content.split_once(' ').expect("a pick and a roll");
    assert!(matches!(choice, "a" | "b"));
    assert!((2..=12).contains(&roll.parse::<u32>().unwrap()));
}

// A reserved send prepares, or fails only on its context limit, the tokenizer or a decline only a run reaches: admission
// refuses everything else.
#[test]
fn every_reserved_send_prepares() {
    use crate::native_generation::{owner::OwnerHost, service::{self, GenerationError, PreparedGeneration, ReadyPreparation}};
    let fixture = cases();
    let owner_host = OwnerHost::new("RisuNest preparation test").unwrap();
    // The app's setup, which starts the Lua thread the owner's start trigger Lua runs on. The process keeps the first
    // navigator value, so this is the one the command tests send.
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let mut inputs = Vec::new();
    // A case that pins a time zone reserves with the capture its Send oracle recorded, and a trigger row the route
    // declines is refused with the name its `decline` holds. A row whose lore or start trigger writes variables prepares
    // through the owner, which stores them.
    for case in fixture["cases"].as_array().unwrap() {
        let decline = route_decline(case).map(str::to_owned);
        let owns_effects = case["observeLore"] == true || case["observeTriggers"] == true;
        inputs.push((case["id"].to_string(), database(case), recorded_host(case), owns_effects, decline, None));
    }
    for case in fixture["effects"].as_array().unwrap() {
        let mut case = case.clone();
        if case.get("messages").is_none() { case["messages"] = fixture["effectMessages"].clone(); }
        let owns_lore = case["observeLore"] == true;
        let decline = route_decline(&case).map(str::to_owned);
        let owns_effects = owns_lore || case["observeTriggers"] == true;
        inputs.push((case["id"].to_string(), database(&case), owns_lore.then(lore_host), owns_effects, decline, None));
    }
    for (patch, _) in machine_refusals().into_iter().chain(route_refusals()) {
        inputs.push((patch.to_string(), database(&patch), None, false, None, None));
    }
    let failures = run_failures().into_iter().map(|(patch, name)| (patch, PreparationError::Unsupported(name.into())))
        .chain(machine_failures().into_iter().map(|(patch, name)| (patch, PreparationError::Invalid(name.into()))));
    for (patch, failure) in failures {
        inputs.push((patch.to_string(), database(&patch), None, false, None, Some(failure)));
    }
    for patch in [json!({}), json!({"character":{"firstMsgIndex":0}}), json!({"character":{"firstMessage":"{{char}}"}})] {
        inputs.push((format!("without fmIndex {patch}"), without_greeting_index(&patch), None, false, None, None));
    }
    let (mut reserved, mut refused, mut stopped, mut failed) = (0, 0, 0, 0);
    // Sends that fail on a decline only the run reaches, by name; and anything else, with its input.
    let mut run_declined = std::collections::BTreeMap::<String, usize>::new();
    let mut unexpected = Vec::new();
    for (label, database, host, owns_effects, decline, failure) in inputs {
        let (_directory, mut store, mut intent) = stored(&database);
        intent.host = host;
        let ticket = match (service::reserve_ollama(&mut store, &intent), decline) {
            (Err(GenerationError::Preparation(PreparationError::Unsupported(name))), Some(decline)) if name == decline => { refused += 1; continue; }
            (Ok(ticket), None) => ticket,
            (Err(_), None) if !owns_effects => continue,
            (result, decline) => { unexpected.push(format!("{label}: want the refusal {decline:?}, got {:?}", result.map(|_| ()))); continue; }
        };
        reserved += 1;
        if owns_effects {
            match service::prepare_ready_ollama(&mut store, &ticket, &owner_host).unwrap() {
                ReadyPreparation::Ready(_) | ReadyPreparation::Failed { error: PreparationError::ContextLimit | PreparationError::Tokenizer(_), .. } => {}
                // A start trigger's Lua that fails to load fails the send, as TS's trigger error does.
                ReadyPreparation::Failed { error: PreparationError::Invalid(name), .. } if name == "trigger-error" => {}
                // A start trigger that stops the send ends it Cancelled, with no error.
                ReadyPreparation::Existing(status) if status.phase == crate::native_generation::operation::Phase::Cancelled
                    && status.preparation_error.is_none() => stopped += 1,
                ReadyPreparation::Failed { error: PreparationError::Unsupported(name), .. } => *run_declined.entry(name).or_default() += 1,
                prepared => unexpected.push(format!("{label}: {prepared:?}")),
            }
        } else {
            match (service::prepare_reserved_ollama(&mut store, &ticket).unwrap(), failure) {
                (PreparedGeneration::Failed { error, .. }, Some(failure)) if error == failure => failed += 1,
                (PreparedGeneration::Ready { .. } | PreparedGeneration::Failed { error: PreparationError::ContextLimit | PreparationError::Tokenizer(_), .. }, None) => {}
                (PreparedGeneration::Failed { error: PreparationError::Unsupported(name), .. }, None) => *run_declined.entry(name).or_default() += 1,
                (prepared, failure) => unexpected.push(format!("{label}: want {failure:?}, got {prepared:?}")),
            }
        }
    }
    assert!(unexpected.is_empty(), "{unexpected:#?}");
    // The trigger rows the route declines are refused with their `decline`, the three that stop the send end it, and each
    // decline only a run reaches fails its send: the listed run failures, and the two local-time cases, whose recorded
    // time zone capture has ended; at least as many inputs as the cases the route admits, plus two, reserve.
    let admitted = fixture["cases"].as_array().unwrap().iter().filter(|case| route_decline(case).is_none()).count();
    assert_eq!((refused, stopped, failed, run_declined), (4, 3, run_failures().len() + machine_failures().len(),
        [("cbs.local-time".to_owned(), 2)].into()));
    assert!(reserved >= admitted + 2, "{reserved}");
}

// A random branch reaches a declined function in a send's preparation exactly when its draws take it there: pinned
// draws decide it, and a reserved send, whose admission reads no draw, declines or prepares by its own draw.
#[test]
fn a_random_branch_declines_in_preparation_by_its_draws() {
    use crate::native_generation::{operation::Phase, service::{self, PreparedGeneration}};
    let gated = json!({"preset":{"mainPrompt":"{{#if {{equal::{{randint::1::2}}::1}}}}{{screenwidth}}{{/if}}Main."}});
    let (_directory, mut store, intent) = stored(&database(&gated));
    let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
    assert_eq!(admitted(&snapshot), Ok(()));
    for (draw, declined) in [(0.0, true), (0.9, false)] {
        let refusal = || PreparationError::Unsupported("cbs.screenwidth".into());
        assert_eq!(prepare_pinned(&snapshot, &Draws::Pinned(Entropy::pinned(0.0, &[draw]))).err(), declined.then(refusal), "{draw}");
    }
    let (mut prepared, mut failed) = (0, 0);
    for _ in 0..512 {
        if prepared >= 16 && failed >= 1 { break; }
        let (_directory, mut store, intent) = stored(&database(&gated));
        let ticket = service::reserve_ollama(&mut store, &intent).unwrap();
        match service::prepare_reserved_ollama(&mut store, &ticket).unwrap() {
            PreparedGeneration::Ready { .. } => prepared += 1,
            PreparedGeneration::Failed { error, status } => {
                assert_eq!((error, status.phase), (PreparationError::Unsupported("cbs.screenwidth".into()), Phase::Failed));
                failed += 1;
            }
            outcome => panic!("{outcome:?}"),
        }
    }
    assert!(prepared >= 16 && failed >= 1, "{prepared} prepared, {failed} failed");
    // A memory card formats each memory chat the trimmed history keeps; a send whose card draws prepares with fresh
    // draws.
    let memory = |inner: &str| json!({"preset":{"promptTemplate":[{"type":"memory","innerFormat":inner},{"type":"chat","rangeStart":0,"rangeEnd":"end"}]},
        "messages":[{"role":"user","chatId":"supaMemory","data":"Summary."},{"role":"user","chatId":"question","data":"Question."}]});
    for inner in ["{{random::a::b}} {{slot}}", "Memory: {{slot}}"] {
        let (_directory, mut store, intent) = stored(&database(&memory(inner)));
        let ticket = service::reserve_ollama(&mut store, &intent).unwrap();
        assert!(matches!(service::prepare_reserved_ollama(&mut store, &ticket).unwrap(), PreparedGeneration::Ready { .. }), "{inner}");
    }
}


// Each summary prerequisite refuses whenever memory is active, below the summary threshold too: Lua can change the
// history's counts after reservation.
#[test]
fn supa_admission_checks_summary_capabilities_whenever_memory_is_active() {
    use crate::native_generation::{cbs::PluginCapture, inputs::HistoryWindowRequest, operation::{Phase, Start}, service};
    let fixture: Value = serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/memory/send.cases.json")).unwrap();
    let (_directory, mut store, mut intent) = stored(&database(&fixture["base"]));
    intent.history_window = Some(HistoryWindowRequest { multiplier: 1.0 });
    let ticket = service::reserve_ollama(&mut store, &intent).unwrap();
    let Start::Started { owner, .. } = store.generation_start(&ticket).unwrap() else { panic!("reserved send did not start") };
    assert_eq!(store.generation_ensure_history_ids(&owner).unwrap().phase, Phase::Running);
    let mut snapshot = store.generation_owned_preparation_snapshot(&owner).unwrap().unwrap();
    assert_eq!(snapshot.history.messages.len(), fixture["base"]["messages"].as_array().unwrap().len());
    assert!(snapshot.history.window.is_none());
    let refuse = |name: &str| Err(PreparationError::Unsupported(name.to_owned()));

    // A preset without a sub-model keeps the root's, and a root without one has the default Gemini model TS loads;
    // an unwired one refuses below the summary threshold as well.
    snapshot.preset.as_object_mut().unwrap().remove("subModel");
    snapshot.root.as_object_mut().unwrap().remove("subModel");
    assert_eq!(admitted(&snapshot), Ok(()));
    snapshot.root["subModel"] = json!("unsupported-summary");
    assert_eq!(admitted(&snapshot), refuse("memory-model"));
    snapshot.preset["maxContext"] = json!(280);
    assert_eq!(admitted(&snapshot), refuse("memory-model"));
    snapshot.root["subModel"] = json!("ollama-hosted");
    assert_eq!(admitted(&snapshot), Ok(()));

    snapshot.preset["seperateModelsForAxModels"] = json!(true);
    snapshot.preset["seperateModels"]["memory"] = json!("unsupported-summary");
    assert_eq!(admitted(&snapshot), refuse("memory-model"));
    snapshot.preset["maxContext"] = json!(4000);
    assert_eq!(admitted(&snapshot), refuse("memory-model"));
    snapshot.preset["seperateModels"]["memory"] = json!("ollama-hosted");

    let now = i64::try_from(now()).unwrap();
    let mut host = HostCapture::new(vec![(now - 400 * 86_400_000, 0)], now + 86_400_000).with_regex_excluded(false);
    host.plugins = Some(PluginCapture { settled: true, replacer_after_request: 1, ..PluginCapture::default() });
    snapshot.host = Some(host);
    assert!(crate::native_generation::prepare::admit_ollama(&snapshot).unwrap().page_calls);
    snapshot.preset["maxContext"] = json!(280);
    assert!(crate::native_generation::prepare::admit_ollama(&snapshot).unwrap().page_calls);
    snapshot.host = None;
    snapshot.root["applyAdditionalParamsToAll"] = json!(true);
    snapshot.root["additionalParams"] = json!([["temperature","1"]]);
    snapshot.preset["aiModel"] = json!("reverse_proxy");
    snapshot.preset["forceReplaceUrl"] = json!("http://127.0.0.1:1/v1/chat/completions");
    assert_eq!(admitted(&snapshot), Ok(()));
    snapshot.preset["seperateModels"]["memory"] = json!("reverse_proxy");
    assert_eq!(admitted(&snapshot), Ok(()));
    snapshot.preset["seperateModels"]["memory"] = json!("ollama-hosted");
    snapshot.preset["aiModel"] = json!("ollama-hosted");
    snapshot.root["applyAdditionalParamsToAll"] = json!(false);

    snapshot.root["supaModelType"] = json!("distilbart");
    assert_eq!(admitted(&snapshot), refuse("memory-local-summary"));
    snapshot.preset["maxContext"] = json!(4000);
    assert_eq!(admitted(&snapshot), refuse("memory-local-summary"));
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    snapshot.history.character["triggerscript"] = json!([{"comment":"","type":"start","conditions":[],"effect":[
        {"type":"triggerlua","code":"function onStart(id) setChat(id, 0, string.rep('synthetic ', 9999)) end"}]}]);
    assert_eq!(admitted(&snapshot), refuse("memory-local-summary"));

    // A local summary ignores remote memory model settings. Saved Hypa entries still need a ranking model.
    let mut host = HostCapture::new(vec![(0, 0)], 8_640_000_000_000_000).with_regex_excluded(false);
    host.finish_local_embedding_on_stop = true;
    host.local_distil_bart = true;
    snapshot.host = Some(host);
    snapshot.preset["maxContext"] = json!(280);
    snapshot.preset["seperateModels"]["memory"] = json!("novelai");
    snapshot.root["hypaMemory"] = json!(true);
    snapshot.root["hypaModel"] = json!("nomic");
    assert_eq!(admitted(&snapshot), Ok(()));
    let saved = fixture["cases"].as_array().unwrap().iter().find(|row| row["id"] == "legacy-hypa-ranked-stored-resume").unwrap();
    snapshot.history.conversation["supaMemoryData"] = saved["conversation"]["supaMemoryData"].clone();
    assert_eq!(admitted(&snapshot), refuse("memory-local-embedding"), "saved Hypa entries require supported retrieval");
    snapshot.host.as_mut().unwrap().local_mini_lm = true;
    let admission = crate::native_generation::prepare::admit_ollama(&snapshot).unwrap();
    assert!(admission.local_distil_bart && admission.local_embedding.is_some());
    snapshot.root["hypaModel"] = json!("openai3small");
    let admission = crate::native_generation::prepare::admit_ollama(&snapshot).unwrap();
    assert!(admission.local_distil_bart && admission.local_embedding.is_none());
    snapshot.host.as_mut().unwrap().local_distil_bart = false;
    assert_eq!(admitted(&snapshot), refuse("memory-local-summary"));
}

#[test]
fn admission_screens_memory_cards_without_serving_memory_requests() {
    use crate::native_generation::cbs::PluginCapture;
    let fixture: Value = serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/memory/send.cases.json")).unwrap();
    let rows = fixture["cases"].as_array().unwrap();
    let cards = rows.iter().find(|row| row["id"] == "decline-memory-card-draws").unwrap();
    let hypa_v3 = rows.iter().find(|row| row["id"] == "hypav3-summary-success").unwrap();
    let hanurai = rows.iter().find(|row| row["id"] == "hanurai-remote-embedding").unwrap();
    let hypa_v2 = rows.iter().find(|row| row["id"] == "hypav2-remote-embedding").unwrap();
    for (mode, root, context) in [("SupaMemory", &Value::Null, 280), ("HypaV3", &hypa_v3["root"], 180),
        ("Hanurai", &hanurai["root"], 1220), ("HypaV2", &hypa_v2["root"], 340)] {
        let mut base = fixture["base"].clone();
        if root.is_object() { base["root"] = merge(&base["root"], root); }
        base["preset"] = merge(&base["preset"], &cards["preset"]);
        base["preset"]["maxContext"] = json!(context);
        let (_directory, mut store, intent) = stored(&database(&base));
        let mut snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        // A memory card that draws is admitted: the owned run draws fresh after the history is trimmed.
        assert_eq!(admitted(&snapshot), Ok(()), "{mode}");
        if mode == "HypaV3" {
            let mut host = HostCapture::new(vec![(0, 0)], 8_640_000_000_000_000);
            host.local_distil_bart = true;
            snapshot.host = Some(host);
            snapshot.root["supaModelType"] = json!("distilbart");
            assert!(!crate::native_generation::prepare::admit_ollama(&snapshot).unwrap().local_distil_bart);
            snapshot.root["hypaV3Presets"][0]["settings"]["summarizationModel"] = json!("Qwen3-1.7B-q4f32_1-MLC");
            assert_eq!(admitted(&snapshot), Err(PreparationError::Unsupported("memory-local-summary".into())));
        }
        if mode == "HypaV2" {
            // The summary model and its hooks are checked whether or not the history reaches a summary.
            snapshot.preset["maxContext"] = json!(280);
            snapshot.preset["subModel"] = json!("unsupported-summary");
            assert_eq!(admitted(&snapshot), Err(PreparationError::Unsupported("memory-model".into())));
            snapshot.preset["maxContext"] = json!(4000);
            assert_eq!(admitted(&snapshot), Err(PreparationError::Unsupported("memory-model".into())));
            snapshot.preset["subModel"] = json!("ollama-hosted");
            let stamp = i64::try_from(now()).unwrap();
            let mut host = HostCapture::new(vec![(stamp - 400 * 86_400_000, 0)], stamp + 86_400_000);
            host.plugins = Some(PluginCapture { settled: true, replacer_after_request: 1, ..PluginCapture::default() });
            snapshot.host = Some(host);
            assert!(crate::native_generation::prepare::admit_ollama(&snapshot).unwrap().page_calls);
            snapshot.preset["maxContext"] = json!(280);
            assert!(crate::native_generation::prepare::admit_ollama(&snapshot).unwrap().page_calls);
            snapshot.preset["maxContext"] = json!(4000);
        }
        if mode == "Hanurai" {
            for target in ["ada", "openai3small", "openai3large"] {
                snapshot.root["hypaModel"] = json!(target);
                assert_eq!(admitted(&snapshot), Ok(()), "{target}");
            }
        }
        if matches!(mode, "Hanurai" | "HypaV2") {
            snapshot.host = None;
            snapshot.root["hypaModel"] = Value::Null;
            let refused = Err(PreparationError::Unsupported("memory-local-embedding".into()));
            assert_eq!(admitted(&snapshot), refused);
            let mut host = HostCapture::new(vec![(0, 0)], 8_640_000_000_000_000);
            snapshot.root["supaModelType"] = json!("distilbart");
            host.local_distil_bart = true;
            snapshot.host = Some(host);
            assert_eq!(admitted(&snapshot), refused, "DistilBART cannot serve {mode} retrieval");
            snapshot.host.as_mut().unwrap().local_mini_lm = true;
            let admission = crate::native_generation::prepare::admit_ollama(&snapshot).unwrap();
            assert_eq!(admission.local_distil_bart, mode == "HypaV2", "{mode}");
            snapshot.host.as_mut().unwrap().local_distil_bart = false;
            if mode == "HypaV2" {
                assert_eq!(admitted(&snapshot), Err(PreparationError::Unsupported("memory-local-summary".into())));
            }
            snapshot.root["supaModelType"] = json!("subModel");
            assert_eq!(admitted(&snapshot), Ok(()), "{mode}");
            for model in ["MiniLMGPU", "nomic", "nomicGPU", "bgeSmallEn", "bgeSmallEnGPU", "bgem3", "bgem3GPU",
                "multiMiniLM", "multiMiniLMGPU", "bgeM3Ko", "bgeM3KoGPU"] {
                snapshot.root["hypaModel"] = json!(model);
                assert_eq!(admitted(&snapshot), Ok(()), "{mode}: {model}");
            }
            snapshot.root["hypaModel"] = json!("unknownGPU");
            assert_eq!(admitted(&snapshot), refused, "{mode}");
            snapshot.root["hypaModel"] = json!("MiniLM");
            snapshot.root["useStreaming"] = json!(true);
            assert_eq!(admitted(&snapshot), Ok(()), "{mode}: streamed");
            snapshot.root["useStreaming"] = json!(false);
            snapshot.preset["aiModel"] = json!("claude-sonnet-4-6");
            snapshot.root["claudeBatching"] = json!(true);
            let batch = crate::native_generation::prepare::admit_ollama(&snapshot).unwrap();
            assert_eq!(batch.local_embedding, Some(crate::native_generation::inputs::LocalEmbedding::FinishOnStop), "{mode}: batch");
            snapshot.root["claudeBatching"] = json!(false);
            snapshot.preset["aiModel"] = json!("ollama-hosted");

            // The pinned Stop policy must match the current memory mode when preparation reopens the ticket.
            snapshot.streaming = Some(false);
            assert_eq!(admitted(&snapshot), refused);
            snapshot.host.as_mut().unwrap().finish_local_embedding_on_stop = true;
            assert_eq!(admitted(&snapshot), Ok(()));
            snapshot.root["hanuraiEnable"] = json!(false);
            snapshot.root["hypav2"] = json!(false);
            snapshot.root["hypaV3"] = json!(true);
            assert_eq!(admitted(&snapshot), refused);
        }
    }
}

// Stored fields use the same defaults and normalization as the prompt and CBS readers.
#[test]
fn stored_value_normalization_admits_and_prepares_the_equivalent_text() {
    use crate::native_generation::service::{self, PreparedGeneration};
    let chat = json!({"type":"chat","rangeStart":0,"rangeEnd":"end"});
    let without = |patch: &Value, record: &str, key: &str| {
        let mut database = database(patch);
        let record = if record == "character" { &mut database["characters"][0] } else { &mut database["personas"][1] };
        record.as_object_mut().unwrap().remove(key).unwrap();
        database
    };
    let reset = |first: Value| json!([first, {"role":"char","chatId":"reset","disabled":"allBefore","data":"Reset."},
        {"role":"user","chatId":"selected","data":"Selected question."}]);
    let named = |name: Value| json!({"preset":{"promptTemplate":[{"type":"plain","type2":"main","text":"Main.","role":"system"}, chat.clone()],
        "promptSettings":{"sendName":true},"messageNameTemplate":name}});
    let bound = |name: Value| json!({"root":{"personas":[persona("persona-a", json!("Synthetic user"), json!("Synthetic persona.")),
        persona("persona-b", name, json!("Bound persona."))]},"conversation":{"bindedPersona":"persona-b"}});
    let unbound = |name: Value| json!({"root":{"personas":[persona("persona-a", name, json!("Synthetic persona.")),
        persona("persona-b", json!("Bound user"), json!("Bound persona."))]}});
    let cases = [
        (database(&json!({"character":{"alternateGreetings":[null]}})), None),
        (database(&json!({"character":{"alternateGreetings":{"0":"Greeting."}}})), None),
        (database(&json!({"preset":{"promptTemplate":[5, "authornote", {"type":"authornote","defaultText":7}, chat.clone()]}})), None),
        // `{{authornote}}` reads the template only when the chat note is not truthy.
        (database(&json!({"preset":{"promptTemplate":[{"type":"authornote","defaultText":7},
            {"type":"plain","type2":"normal","text":"Note {{authornote}}.","role":"system"}, chat.clone()]},"conversation":{"note":"Chat note."}})), None),
        (database(&json!({"conversation":{"scriptstate":"text"}})), None),
        (database(&json!({"conversation":{"scriptstate":{"$obj":{"a":1},"$list":[1,null]}},"preset":{"mainPrompt":"{{getvar::obj}}"}})), None),
        (database(&json!({"conversation":{"scriptstate":{"$odd":{"toString":"x"}}}})), Some(database(&json!({})))),
        // `characterFormatUpdate` gives a character without `triggerscript` an empty list.
        (without(&json!({}), "character", "triggerscript"), Some(database(&json!({})))),
        // Text fields convert primitives. The chain has already been resolved when preparation starts.
        (database(&json!({"conversation":{"note":0}})), Some(database(&json!({"conversation":{"note":"0"}})))),
        (database(&json!({"conversation":{"note":false}})), Some(database(&json!({"conversation":{"note":"false"}})))),
        (database(&json!({"root":{"presetChain":7}})), Some(database(&json!({"root":{"presetChain":""}})))),
        (database(&json!({"preset":{"moduleIntergration":0}})), Some(database(&json!({"preset":{"moduleIntergration":""}})))),
        (database(&named(json!(0))), Some(database(&named(json!("0"))))),
        // Missing and null description read as empty. A numeric description stays visible in its string form.
        (without(&json!({}), "character", "desc"), Some(database(&json!({"character":{"desc":""}})))),
        (database(&json!({"character":{"desc":null}})), Some(database(&json!({"character":{"desc":""}})))),
        (database(&json!({"preset":{"promptPreprocess":true},"character":{"desc":2}})),
            Some(database(&json!({"preset":{"promptPreprocess":true},"character":{"desc":"2"}})))),
        // A reset leaves the greeting unread, and the history reads neither the role nor the ID of a disabled row or one
        // before the reset.
        (database(&json!({"character":{"alternateGreetings":"Greeting text"},"conversation":{"fmIndex":0},"messages":reset(json!({"role":"user","chatId":"before","data":"Before."}))})),
            Some(database(&json!({"conversation":{"fmIndex":0},"messages":reset(json!({"role":"user","chatId":"before","data":"Before."}))})))),
        (database(&json!({"conversation":{"fmIndex":0.5},"messages":reset(json!({"role":"user","chatId":"before","data":"Before."}))})),
            Some(database(&json!({"messages":reset(json!({"role":"user","chatId":"before","data":"Before."}))})))),
        (database(&json!({"messages":reset(json!({"role":7,"chatId":7,"data":"Before."}))})),
            Some(database(&json!({"messages":reset(json!({"role":"char","chatId":"before","data":"Before."}))})))),
        (database(&json!({"messages":[{"role":7,"chatId":7,"disabled":true,"data":"Off."},{"role":"user","chatId":"question","data":"Question."}]})),
            Some(database(&json!({"messages":[{"role":"char","chatId":"off","disabled":true,"data":"Off."},{"role":"user","chatId":"question","data":"Question."}]})))),
        // A bound persona's name is the user name as stored, so a nullish one adds no response marker; an unbound one
        // reads as `User`.
        (database(&bound(Value::Null)), Some(database(&bound(json!(""))))),
        (without(&bound(json!("")), "persona", "name"), Some(database(&bound(json!(""))))),
        (database(&unbound(Value::Null)), Some(database(&unbound(json!("User"))))),
        // `JSON.parse` reads a stored `4000.0` as the whole number 4000.
        (database(&json!({"preset":{"maxContext":4000.0}})), Some(database(&json!({"preset":{"maxContext":4000}})))),
    ];
    let prepare = |database: &Value| {
        let (_directory, mut store, intent) = stored(database);
        let ticket = service::reserve_ollama(&mut store, &intent).unwrap_or_else(|error| panic!("{database}: {error:?}"));
        match service::prepare_reserved_ollama(&mut store, &ticket).unwrap() {
            PreparedGeneration::Ready { prepared, .. } => serde_json::to_value(prepared).unwrap(),
            outcome => panic!("{database}: {outcome:?}"),
        }
    };
    for (database, same) in cases {
        let prepared = prepare(&database);
        if let Some(same) = same { assert_eq!(prepared, prepare(&same), "{database}"); }
    }
}

// The committed Send oracle (`benchmarks/rust-core-oracles/prompt.oracle.test.ts`) for each Ollama case: the stored records
// real `sendChat` read prepare the messages, token counts and memory marker it sent, with the CBS of the `cbs-*` cases
// evaluated under the clock and random draws the case pins, and the start triggers the route runs. A trigger row the route
// declines is refused by the admission that would reserve it, with the refusal its `decline` names.
#[test]
fn every_ollama_case_prepares_what_the_recorded_send_sent() {
    // The Lua rows need the process's Lua thread, which the app's setup starts.
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let expected: Value = serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/prompt/ollama-text.expected.json")).unwrap();
    let fixture = cases();
    let (recorded, params) = (expected["cases"].as_array().unwrap(), fixture["cases"].as_array().unwrap());
    assert_eq!(recorded.len(), params.len());
    let base = &recorded[0]["result"]["database"]["root"];
    let mut refused = 0;
    for (case, recorded) in params.iter().zip(recorded) {
        assert_eq!(case["id"], recorded["id"]);
        let (result, view) = (&recorded["result"], &recorded["result"]["database"]);
        assert_eq!(result["sent"], true, "{}", case["id"]);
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
        let (_directory, mut store, intent) = stored(&root);
        let (snapshot, draws) = pinned(case, store.generation_preparation_snapshot(&intent).unwrap());
        if let Some(name) = route_decline(case) {
            let refusal = PreparationError::Unsupported(name.into());
            assert_eq!(admitted(&snapshot), Err(refusal.clone()), "{}", case["id"]);
            // Without that admission the preparation declines as well.
            assert_eq!(prepare_pinned(&snapshot, &draws).err(), Some(refusal), "{}", case["id"]);
            refused += 1;
            continue;
        }
        if view["character"]["prebuiltAssetCommand"] == true {
            assert_eq!(admitted(&snapshot), Ok(()), "{}", case["id"]);
        }
        let prepared = prepare_pinned(&snapshot, &draws).unwrap_or_else(|error| panic!("{}: {error:?}", case["id"]));
        let messages: Vec<Value> = prepared.messages.iter().map(|message| json!({"role": message.role, "content": message.content})).collect();
        let mut expected_turn = result["generation"].clone();
        expected_turn["messages"] = result["messages"].clone();
        native_ollama_expectation(case, &mut expected_turn, None);
        assert_eq!(json!({"messages": messages, "inputTokens": prepared.input_tokens, "outputTokens": prepared.output_tokens,
            "maxContext": prepared.max_context}), expected_turn, "{}", case["id"]);
        assert_eq!(json!(prepared.last_memory), result["lastMemory"], "{}", case["id"]);
    }
    assert_eq!(refused, 4);
}

// The `multimodal-*` rows of the Send oracle (`benchmarks/rust-core-oracles/prompt.oracle.test.ts`): a start trigger's Lua
// `editRequest` listener gives a user entry `multimodals`, which the route admits and counts as `tokenizeMultiModal` does,
// in the token total and in the final recheck, which empties removable entries or fails the send.
#[test]
fn lua_request_multimodals_count_as_the_recorded_send_counted_them() {
    use risunest_ir::chat::{MultimodalData, MultimodalKind, PromptMessage, Role};
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let cases: Value = serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/prompt/send.cases.json")).unwrap();
    let expected: Value = serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/prompt/send.expected.json")).unwrap();
    let recorded = expected["cases"].as_array().unwrap();
    let base = &recorded[0]["result"]["database"]["root"];
    let number = |value: &Value| value.as_f64().map_or(Value::Null, |value| json!(value));
    // Role, content and each entry's type, data and dimensions, as the request array holds them.
    let sent = |message: &Value| json!([message["role"], message["content"], message["multimodals"].as_array().map(|entries| entries.iter()
        .map(|entry| json!([entry["type"], entry["base64"], number(&entry["width"]), number(&entry["height"])])).collect::<Vec<_>>())]);
    let prepared = |message: &PromptMessage| {
        let role = match message.role { Role::System => "system", Role::User => "user", Role::Assistant => "assistant", Role::Function => "function" };
        let entries = message.multimodals.as_ref().map(|entries| entries.iter().map(|entry| {
            let kind = match entry.kind {
                MultimodalKind::Image => "image", MultimodalKind::Video => "video", MultimodalKind::Audio => "audio", MultimodalKind::Signature => "signature",
            };
            let MultimodalData::Inline(data) = &entry.data;
            json!([kind, data.as_unicode(), entry.width.map_or(Value::Null, |width| json!(width)), entry.height.map_or(Value::Null, |height| json!(height))])
        }).collect::<Vec<_>>());
        json!([role, message.content.as_unicode(), entries])
    };
    let (mut rows, mut media, mut failures) = (0, 0, Vec::new());
    for (case, recorded) in cases["cases"].as_array().unwrap().iter().zip(recorded) {
        assert_eq!(case["id"], recorded["id"]);
        let id = case["id"].as_str().unwrap();
        if !id.starts_with("multimodal-") { continue; }
        rows += 1;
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
        let (_directory, mut store, intent) = stored(&root);
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        if let Err(error) = admitted(&snapshot) { failures.push(format!("{id}: admission {error:?}")); continue; }
        match prepare_ollama(&snapshot) {
            Ok(turn) => {
                let messages: Vec<Value> = turn.buffered_messages().unwrap().iter().map(prepared).collect();
                media += turn.buffered_messages().unwrap().iter().filter(|message| message.multimodals.as_ref().is_some_and(|entries| !entries.is_empty())).count();
                let got = json!({"sent": true, "messages": messages,
                    "generation": {"inputTokens": turn.input_tokens, "outputTokens": turn.output_tokens, "maxContext": turn.max_context}});
                let want = json!({"sent": result["sent"], "messages": result["request"]["prompt_chat"].as_array().map(|messages| messages.iter().map(sent).collect::<Vec<_>>()),
                    "generation": result["generation"]});
                if got != want { failures.push(format!("{id}:\n  want {want}\n  got  {got}")); }
            }
            Err(PreparationError::ContextLimit) if result["sent"] == false
                && result["errors"][0].as_str().is_some_and(|error| error.contains("At token rechecking")) => {}
            Err(error) => failures.push(format!("{id}: {error:?}, recorded sent {} with errors {}", result["sent"], result["errors"])),
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    // Every sent row carries its media into the request.
    assert_eq!((rows, media), (8, 7));
}

// The conversation's `scriptstate` and `note` once the send stores `plan`, as its Variables effect writes them.
fn stored_after(conversation: &Value, plan: &crate::native_generation::preparation_effects::PreparedVariablePlan) -> (Value, Value) {
    let mut scriptstate = conversation.get("scriptstate").cloned().unwrap_or(Value::Null);
    if !plan.assignments.is_empty() {
        if scriptstate.is_null() { scriptstate = json!({}); }
        for (name, value) in &plan.assignments { scriptstate[format!("${name}")] = value.clone(); }
        for name in &plan.removed { scriptstate.as_object_mut().unwrap().shift_remove(&format!("${name}")); }
    }
    let note = plan.note.as_ref().map_or_else(|| conversation.get("note").cloned().unwrap_or(Value::Null), |note| note.value.clone());
    (scriptstate, note)
}

fn runs_lua(case: &Value) -> bool {
    case["character"]["triggerscript"].as_array().into_iter().flatten()
        .any(|trigger| trigger["effect"].as_array().into_iter().flatten().any(|effect| effect["type"] == "triggerlua"))
}

// A value as the Lua trigger oracle tags it (`benchmarks/rust-core-oracles/lua-trigger.oracle.test.ts` `tag`).
fn untagged(tagged: &Value) -> Value {
    let entries = |value: &Value| value.as_array().unwrap().iter().map(|entry| (entry[0].as_str().unwrap().to_owned(), untagged(&entry[1])))
        .collect::<serde_json::Map<_, _>>();
    match tagged[0].as_str().unwrap() {
        "null" => Value::Null,
        "bool" | "string" => tagged[1].clone(),
        "number" => serde_json::from_str(tagged[1].as_str().unwrap()).unwrap(),
        "array" => tagged[1].as_array().unwrap().iter().map(untagged).collect(),
        "object" => Value::Object(entries(&tagged[1])),
        other => panic!("untaggable {other}"),
    }
}

// The oracle's conversation: its sorted `scriptstate` entries and its messages as stored rows, a new ID as one no stored
// row holds.
fn oracle_conversation(start: &Value) -> (Value, Value, Value) {
    let scriptstate = Value::Object(start["scriptstate"].as_array().unwrap().iter()
        .map(|entry| (entry[0].as_str().unwrap().to_owned(), untagged(&entry[1]))).collect());
    let rows = start["messages"].as_array().unwrap().iter().enumerate().map(|(index, row)| {
        let mut stored = json!({"role": untagged(&row[0]), "data": untagged(&row[1])});
        stored["chatId"] = match row[2][0].as_str().unwrap() { "kept" => row[2][1].clone(), "new" => json!(format!("new-{index}")), other => panic!("{other}") };
        for field in row[3].as_array().unwrap() { stored[field[0].as_str().unwrap()] = untagged(&field[1]); }
        stored
    }).collect();
    (scriptstate, untagged(&start["note"]), rows)
}

// Every start trigger row of the Send oracle, through the admission that reserves a send and the owner's preparation of
// the reserved send: a row the route runs reserves and prepares, and for a row whose start trigger runs Lua the
// preparation stores what TS's start trigger left (`tests/fixtures/rust-core/lua/trigger.expected.json`); a row the route
// declines refuses with its `decline` and reserves nothing.
#[test]
fn start_trigger_rows_run_natively_or_decline_the_reservation() {
    use crate::native_generation::{operation::Start, service::{self, GenerationError}};
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let lua: Value = serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/lua/trigger.expected.json")).unwrap();
    let fixture = cases();
    let effects = fixture["effects"].as_array().unwrap().iter().map(|case| {
        let mut case = case.clone();
        if case.get("messages").is_none() { case["messages"] = fixture["effectMessages"].clone(); }
        case
    });
    // The two module request-listener controls are compared through the full Send.
    let rows: Vec<Value> = fixture["cases"].as_array().unwrap().iter().cloned().chain(effects)
        .filter(|case| case["observeTriggers"] == true
            && !matches!(case["id"].as_str(), Some("lua-module-edit-request" | "lua-module-edit-request-deselected"))).collect();
    let (mut native, mut declined) = (0, 0);
    for case in &rows {
        let (_directory, mut store, mut intent) = stored(&database(case));
        // An effects row has no Send oracle entry and pins nothing.
        let recorded = case.get("outcome").is_none();
        if recorded { intent.host = recorded_host(case); }
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        let (snapshot, draws) = if recorded { pinned(case, snapshot) } else { (snapshot, Draws::Fresh) };
        match route_decline(case) {
            Some(name) => {
                let refusal = PreparationError::Unsupported(name.into());
                assert_eq!(admitted(&snapshot), Err(refusal.clone()), "{}", case["id"]);
                assert!(matches!(service::reserve_ollama(&mut store, &intent), Err(GenerationError::Preparation(error)) if error == refusal),
                    "{}", case["id"]);
                assert_eq!(store.revision().unwrap(), intent.target.expected_revision, "{}", case["id"]);
                declined += 1;
            }
            None => {
                let (stops, runs_lua) = (case["outcome"] == "stop", runs_lua(case));
                assert_eq!(admitted(&snapshot), Ok(()), "{}", case["id"]);
                // The owner prepares from its snapshot of the reserved send, with the message IDs it assigns, under the
                // draws the row pins.
                let ticket = service::reserve_ollama(&mut store, &intent).unwrap();
                let Start::Started { owner, .. } = store.generation_resume_preparation(&ticket).unwrap() else { panic!("{}", case["id"]) };
                store.generation_ensure_history_ids(&owner).unwrap();
                let owned = store.generation_owned_preparation_snapshot(&owner).unwrap().unwrap();
                let attempt = prepare_ollama_with(&owned, &draws);
                let (failure, trigger_error) = (case["outcome"] == "context-failure", case["outcome"] == "trigger-error");
                assert!(match &attempt.result {
                    Ok(PreparedSend::Turn(_)) => !failure && !stops && !trigger_error,
                    Ok(PreparedSend::Stopped) => stops,
                    Err(PreparationError::ContextLimit) => failure,
                    Err(PreparationError::Invalid(name)) => trigger_error && name == "trigger-error",
                    Err(_) => false,
                }, "{}: {:?}", case["id"], attempt.result);
                let id = case["id"].as_str().unwrap();
                if runs_lua {
                    let start = &lua["cases"].as_array().unwrap().iter().find(|entry| entry["id"] == id).unwrap()["result"]["start"];
                    assert_eq!(start["stopSending"], stops, "{id}");
                    if case["observeRecords"] == true {
                        use crate::native_generation::preparation_effects::RecordUnit;
                        let mut records = json!({});
                        for record in &attempt.variables.records {
                            let field = match &record.unit {
                                RecordUnit::Character(field) => *field,
                                RecordUnit::LocalLore => "localLore",
                                RecordUnit::Persona(_) => panic!("{id}: unexpected persona write"),
                            };
                            records[field] = record.value.clone().unwrap();
                        }
                        assert_eq!(records, untagged(&start["records"]), "{id}: Lua records");
                    }
                    let (mut scriptstate, note, mut rows) = oracle_conversation(start);
                    if id == "lua-edit-request-listener" { scriptstate["$requestLength"] = json!("10"); }
                    // The capture names the ID a message without one is given by the message's index; the reservation
                    // gave that message a fresh ID of its own.
                    for row in rows.as_array_mut().unwrap() {
                        let Some(index) = row["chatId"].as_str().and_then(|chat| chat.strip_prefix("assigned-")) else { continue };
                        let index: usize = index.parse().unwrap();
                        let chat = owned.history.messages[index]["chatId"].clone();
                        assert!(chat != snapshot.history.messages[index]["chatId"] && chat.as_str().is_some_and(|chat| uuid::Uuid::parse_str(chat).is_ok()),
                            "{id}: {index}");
                        row["chatId"] = chat;
                    }
                    assert_eq!(stored_after(&owned.history.conversation, &attempt.variables), (scriptstate, note), "{id}");
                    // A trigger error drops the message edits of the start trigger, which TS's failed send never stores.
                    if trigger_error { assert!(attempt.variables.messages.is_none(), "{id}"); } else {
                        assert_stored_rows(&messages_after(&owned.history.messages, &attempt.variables), &rows, &owned.history.messages, id);
                    }
                }
                if case["triggerEditsMessages"] == true { assert!(attempt.variables.messages.is_some(), "{}", case["id"]); }
                native += 1;
            }
        }
    }
    assert_eq!((native, declined), (48, 4));
}

// The admission that reserves a send runs no Lua. The owned run serves the start trigger's Lua and keeps its writes, and
// a decline it reaches fails it by the decline's name, or as invalid once its Lua ran.
#[test]
fn the_owned_run_serves_start_trigger_lua() {
    use crate::native_generation::prepare::prepare_ollama_owned;
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let card = json!({"character":{"triggerscript":[{"comment":"","type":"start","conditions":[],"effect":[
        {"type":"triggerlua","code":"function onStart(id)\n  setChatVar(id, \"probe\", \"ran\")\nend\n"}]}]}});
    let (_directory, mut store, intent) = stored(&database(&card));
    let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
    assert_eq!(admitted(&snapshot), Ok(()));
    let attempt = prepare_ollama_owned(&snapshot);
    assert!(attempt.result.is_ok(), "{:?}", attempt.result);
    assert_eq!(attempt.variables.assignments, [("probe".to_owned(), json!("ran"))]);

    let start = |effect: Value| json!({"comment":"","type":"start","conditions":[],"effect":[effect]});
    let lua = |code: &str| start(json!({"type":"triggerlua","code":code}));
    let prompt = |value: &str| start(json!({"type":"v2SystemPrompt","location":"historyend","value":value,"valueType":"value","indent":0}));
    let snapshot_of = |triggers: Vec<Value>| {
        let (directory, mut store, intent) = stored(&database(&json!({"character":{"triggerscript":triggers}})));
        (directory, store.generation_preparation_snapshot(&intent).unwrap())
    };
    let (_alone, alone) = snapshot_of(vec![prompt("{{screenwidth}}")]);
    assert_eq!(admitted(&alone), Ok(()));
    assert_eq!(prepare_ollama_owned(&alone).result.map(|_| ()), Err(PreparationError::Unsupported("cbs.screenwidth".into())));
    let (_after, after) = snapshot_of(vec![lua("function onStart(id) end"), prompt("{{screenwidth}}")]);
    assert_eq!(prepare_ollama_owned(&after).result.map(|_| ()), Err(PreparationError::Invalid("cbs.screenwidth".into())));
    // The owned run's `editRequest` batch passes the prompt through `json.lua` as TS does with no listener, so a lone
    // surrogate in the prompt reaches the request as three U+FFFD.
    let (_lone, lone) = snapshot_of(vec![lua("function onStart(id) end"), prompt("<{{u::d800}}>")]);
    assert_eq!(admitted(&lone), Ok(()));
    let prepared = prepare_ollama(&lone);
    assert!(prepared.as_ref().is_ok_and(|prepared| prepared.messages.iter()
        .any(|message| message.content == "<\u{FFFD}\u{FFFD}\u{FFFD}>")), "{prepared:?}");
}

// A card whose start triggers write `before` and then run `body` in `onStart`, over the stored `scriptstate`.
fn lua_card(body: &str, scriptstate: Value) -> Value {
    json!({"character":{"triggerscript":[
        {"comment":"","type":"start","conditions":[],"effect":[
            {"type":"v2SetVar","operator":"=","var":"before","valueType":"value","value":"kept","indent":0}]},
        {"comment":"","type":"start","conditions":[],"effect":[
            {"type":"triggerlua","code":format!("function onStart(id)\n{body}\nend\n")}]}]},
        "conversation":{"scriptstate":scriptstate}})
}

// What the owned run of `card` stores: its stored rows, and the prepared plan's `scriptstate` and history.
fn lua_send(card: &Value) -> (Value, Vec<Value>) {
    use crate::native_generation::prepare::{admit_ollama, prepare_ollama_owned};
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let (_directory, mut store, intent) = stored(&database(card));
    let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
    assert!(admit_ollama(&snapshot).is_ok());
    let attempt = prepare_ollama_owned(&snapshot);
    assert!(attempt.result.is_ok(), "{:?}", attempt.result);
    (stored_after(&snapshot.history.conversation, &attempt.variables).0, messages_after(&snapshot.history.messages, &attempt.variables))
}

// The `scriptstate` the store holds once the owner prepares a send whose start trigger stops it.
fn stored_state_after_stop(card: &Value) -> Value {
    use crate::native_generation::{operation::Phase, owner::OwnerHost, service::{self, ReadyPreparation}};
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let (_directory, mut store, intent) = stored(&database(card));
    let ticket = service::reserve_ollama(&mut store, &intent).unwrap();
    let prepared = service::prepare_ready_ollama(&mut store, &ticket, &OwnerHost::new("RisuNest preparation test").unwrap()).unwrap();
    assert!(matches!(&prepared, ReadyPreparation::Existing(status) if status.phase == Phase::Cancelled && status.preparation_error.is_none()),
        "{prepared:?}");
    store.read_conversation("character", "conversation", None).unwrap().unwrap().value["scriptstate"].clone()
}

fn logged(code: &str) -> usize {
    let line = format!("{code} mode=start");
    crate::native_log::global_state().tail(None).iter().filter(|entry| entry.message == line).count()
}

// A Lua chat variable is stored as TS's next save and reload holds it: a table as JSON, a number JSON cannot hold as
// null, and a missing value as a removal, which writes nothing when the variable was not stored.
#[test]
fn a_lua_chat_variable_is_stored_as_ts_saves_it() {
    let body = "setChatVar(id, 'table', {a = 1, b = {1, 2}})\n\
        setChatVar(id, 'nan', 0/0) setChatVar(id, 'inf', -1/0)\n\
        setChatVar(id, 'gone') setChatVar(id, 'absent')";
    let (state, _) = lua_send(&lua_card(body, json!({"$gone": "old", "$kept": "same"})));
    assert_eq!(state, json!({"$kept": "same", "$before": "kept", "$table": {"a": 1, "b": [1, 2]}, "$nan": null, "$inf": null}));
}

// A Lua string cut inside a UTF-8 sequence, as a chat variable's value or name or as message data, is stored with one
// U+FFFD for each isolated surrogate, as TS's next save stores it.
#[test]
fn a_byte_cut_lua_string_is_stored_with_a_replacement_character() {
    let body = "local cut = string.char(237) .. ' a'\n\
        setChatVar(id, 'cut', cut) setChatVar(id, cut, 'named')\n\
        setChat(id, 0, cut) addChat(id, 'char', cut)";
    let (state, rows) = lua_send(&lua_card(body, json!({})));
    assert_eq!(state, json!({"$before": "kept", "$cut": "\u{FFFD}", "$\u{FFFD}": "named"}));
    assert_eq!(rows[0]["data"], "\u{FFFD}");
    assert_eq!((&rows.last().unwrap()["role"], &rows.last().unwrap()["data"]), (&json!("char"), &json!("\u{FFFD}")));
}

// A chat variable key that is not text is stored under its string form, as TS's `'$' + key` names it.
#[test]
fn a_lua_variable_key_that_is_not_text_is_stored_under_its_string_form() {
    let (state, _) = lua_send(&lua_card("setChatVar(id, 1, 'slot') setChatVar(id, true, 'flag')", json!({})));
    assert_eq!(state, json!({"$before": "kept", "$1": "slot", "$true": "flag"}));
}

// A Lua write of a function, a cyclic table or a value nested past what TS's next save stores, as a chat variable, drops
// the value and logs the drop by mode only; the send goes on with every other write. A value at that depth is stored.
// These rows are native only, under an accepted difference: TS holds the live value until its next save leaves it out
// or refuses it, and its same-run read sees it.
#[test]
fn a_function_or_cyclic_lua_chat_variable_is_dropped_and_the_send_goes_on() {
    let nested = |depth: usize| format!("(function() local value = 1 for _ = 1, {depth} do value = {{value}} end return value end)()");
    let (state, _) = lua_send(&lua_card(&format!("setChatVar(id, 'deep', {})", nested(95)), json!({})));
    let mut deep = json!(1);
    for _ in 0..95 { deep = json!([deep]); }
    assert_eq!(state, json!({"$before": "kept", "$deep": deep}));
    let past = nested(96);
    for (value, code) in [("function() end", "lua-variable-function"),
        ("(function() local value = {} value.self = value return value end)()", "lua-variable-cycle"), (past.as_str(), "lua-variable-depth")] {
        let before = logged(code);
        let body = format!("setChatVar(id, 'first', 'stored')\n\
            setChatVar(id, 'value', {value})\n\
            if setChatVarChanged(id, 'changed', {value}) then setChatVar(id, 'reported', 'yes') end\n\
            setChatVar(id, 'after', 'stored')");
        let (state, _) = lua_send(&lua_card(&body, json!({})));
        assert_eq!(state, json!({"$before": "kept", "$first": "stored", "$reported": "yes", "$after": "stored"}), "{code}");
        assert!(logged(code) >= before + 2, "{code}");
    }
}

// A dropped value removes a stored variable from what the store holds, and the other variables stay.
#[test]
fn a_dropped_lua_chat_variable_leaves_the_stored_variables() {
    let card = lua_card("setChatVar(id, 'value', function() end) stopChat(id)", json!({"$a": "1", "$value": "old", "$z": "2"}));
    let state = stored_state_after_stop(&card);
    assert_eq!(state.as_object().unwrap().iter().collect::<Vec<_>>(),
        [(&"$a".to_owned(), &json!("1")), (&"$z".to_owned(), &json!("2")), (&"$before".to_owned(), &json!("kept"))]);
}

// What TS throws inside a Lua host call raises inside the handler: a protected call goes on, and an unprotected one ends
// the handler with its earlier writes kept, as TS logs the handler's error. The send prepares either way.
#[test]
fn a_lua_error_ts_raises_inside_the_handler_keeps_the_send() {
    for call in ["logMain('{')"] {
        let (state, _) = lua_send(&lua_card(&format!("setChatVar(id, 'first', 'stored') pcall(function() {call} end) \
            setChatVar(id, 'second', 'stored')"), json!({})));
        assert_eq!(state, json!({"$before": "kept", "$first": "stored", "$second": "stored"}), "{call}");
        let (state, _) = lua_send(&lua_card(&format!("setChatVar(id, 'first', 'stored') {call} setChatVar(id, 'second', 'stored')"),
            json!({})));
        assert_eq!(state, json!({"$before": "kept", "$first": "stored"}), "{call}");
    }
}

// Each screen decline reaches the reservation by its name and leaves the store as it was.
#[test]
fn a_screened_lua_source_declines_the_reservation() {
    use crate::native_generation::{lua_admission::WITHOUT_THREAD, service::{self, GenerationError}};
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let lua = |code: &str| json!({"character":{"triggerscript":[{"comment":"","type":"start","conditions":[],"effect":[
        {"type":"triggerlua","code":code}]}]}});
    let long = "-".repeat(risunest_native_lua_experimental::Limits::default().source_bytes + 1);
    for (card, name, without_thread) in [
        (lua("function onStart(id) os.time() end"), "lua-std:os", false),
        (lua("function onStart(id) _G['get' .. 'Tokens'](id, 'x') end"), "lua-host:_G", false),
        (lua(&long), "lua-host:source-bytes", false),
        (lua("function onStart(id) end"), "lua-host:thread", true),
    ] {
        let (_directory, mut store, intent) = stored(&database(&card));
        WITHOUT_THREAD.set(without_thread);
        let reserved = service::reserve_ollama(&mut store, &intent);
        WITHOUT_THREAD.set(false);
        assert!(matches!(&reserved, Err(GenerationError::Preparation(PreparationError::Unsupported(refused))) if refused == name),
            "{name}: {:?}", reserved.map(|_| ()));
        assert_eq!(store.revision().unwrap(), intent.target.expected_revision, "{name}");
        assert!(service::active_generations(&store).unwrap().is_empty(), "{name}");
    }
}

// Repeating an ordinary prompt section grows the assembled request after the stored rows have been read. A card
// with only onStart still sends that entire request through Lua, so a request past the host's limits fails the owned
// send.
#[test]
fn an_oversized_edit_request_fails_the_owned_send() {
    use crate::native_generation::operation::Phase;
    use risunest_native_lua_experimental::Limits;
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let text = "Rewrite this paragraph while preserving the narrator's voice. ".repeat(8192);
    let cap = Limits::default().values.utf8_bytes;
    let outcomes: Vec<_> = [cap / 2, cap].into_iter().map(|bytes| {
        let card = json!({"character":{"triggerscript":[{"comment":"","type":"start","conditions":[],"effect":[
            {"type":"triggerlua","code":"function onStart(id) end"}]}]},
            "messages":[{"role":"user","data":text,"chatId":"last"}],
            "preset":{"maxContext":64_000_000,"formatingOrder":vec!["lastChat"; bytes / text.len() + 1]}});
        let (_directory, mut store, intent) = stored(&database(&card));
        let ticket = crate::native_generation::service::reserve_ollama(&mut store, &intent).unwrap();
        match crate::native_generation::service::prepare_reserved_ollama(&mut store, &ticket).unwrap() {
            crate::native_generation::service::PreparedGeneration::Failed { error, status } => Some((error, status.phase)),
            _ => None,
        }
    }).collect();
    // Half the value cap exhausts the engine's memory in the JSON round trip, and the whole cap exceeds the edit's
    // limits: the Lua run reports either, and the send fails with its name.
    assert_eq!(outcomes, [PreparationError::Unsupported("lua-memory".into()), PreparationError::Unsupported("lua-edit-limit".into())]
        .map(|error| Some((error, Phase::Failed))));
}

#[test]
fn an_edit_request_fits_after_normal_token_trimming() {
    use crate::native_generation::prepare::{admit_ollama, prepare_ollama};
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let older = "Older notes about what the character did on a different day. ".repeat(2048);
    let latest = "What should the narrator do next?";
    let mut messages: Vec<_> = (0..32).map(|index| json!({"role": if index % 2 == 0 { "user" } else { "char" },
        "data":older,"chatId":format!("older-{index}")})).collect();
    messages.push(json!({"role":"user","data":latest,"chatId":"latest"}));
    let card = json!({"character":{"triggerscript":[{"comment":"","type":"start","conditions":[],"effect":[
        {"type":"triggerlua","code":"function onStart(id) end"}]}]}, "messages":messages});
    let (_directory, mut store, intent) = stored(&database(&card));
    let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
    assert_eq!(admit_ollama(&snapshot).map(|_| ()), Ok(()));
    let prepared = prepare_ollama(&snapshot).unwrap();
    assert!(prepared.messages.iter().any(|message| message.content == latest));
    assert!(prepared.messages.iter().all(|message| !message.content.contains("Older notes")));
}

// A long chat: at the host's node limit a reader of the whole history prepares, and one row past it the send declines
// before reservation.
#[test]
fn a_whole_history_reader_declines_one_row_past_the_host_limit() {
    use crate::native_generation::{prepare::admit_ollama, service::{self, GenerationError}};
    let card = |count: usize| {
        let mut card = lua_card("setChatVar(id, 'rows', #getFullChat(id))", json!({}));
        card["messages"] = (0..count).map(|index| json!({"role": if index % 2 == 0 { "user" } else { "char" }, "data": "m",
            "chatId": format!("m{index}")})).collect();
        card
    };
    // A row is nine nodes and the list one more, under 16,384 nodes.
    let (state, _) = lua_send(&card(1820));
    assert_eq!(state["$rows"], json!(1820));
    let (_directory, mut store, intent) = stored(&database(&card(1821)));
    let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
    let refusal = PreparationError::Unsupported("lua-host:history-limit".into());
    assert_eq!(admit_ollama(&snapshot).map(|_| ()), Err(refusal.clone()));
    assert!(matches!(service::reserve_ollama(&mut store, &intent), Err(GenerationError::Preparation(error)) if error == refusal));
    assert_eq!(store.revision().unwrap(), intent.target.expected_revision);
}

// A function inside a table is left out of an object and written as null in an array, and a later read in the same
// handler sees the table as it is stored.
#[test]
fn a_function_inside_a_lua_table_is_stored_as_json_leaves_it() {
    let body = "setChatVar(id, 'stats', {hp = 1, heal = function() end})\n\
        setChatVar(id, 'list', {1, function() end, 3})\n\
        setChatVar(id, 'hp', getChatVar(id, 'stats').hp)";
    let (state, _) = lua_send(&lua_card(body, json!({})));
    assert_eq!(state, json!({"$before": "kept", "$stats": {"hp": 1}, "$list": [1, null, 3], "$hp": 1}));
}

// The start trigger reads the selected preset's template defaults and module selection, maps case with the tables the
// WebView reported, and takes appended message IDs apart from the send's recorded draws. What TS throws on declines in
// the run.
#[test]
fn the_start_trigger_reads_the_effective_records_and_declines_what_ts_throws_on() {
    use crate::native_generation::prepare::{admit_ollama, prepare_ollama_owned};
    let start = |effects: Value| json!([{"comment":"","type":"start","conditions":[],"effect":effects}]);
    let snapshot_of = |database: &Value, host: Option<HostCapture>| {
        let (_directory, mut store, mut intent) = stored(database);
        intent.host = host;
        store.generation_preparation_snapshot(&intent).unwrap()
    };
    let assignments = |snapshot: &PreparationSnapshot| {
        let attempt = prepare_ollama_owned(snapshot);
        attempt.result.unwrap();
        attempt.variables.assignments
    };
    let fixture = cases();
    let row = |id: &str| database(fixture["cases"].as_array().unwrap().iter().find(|case| case["id"] == id).unwrap());
    // The template defaults of the selected preset, over the stored root mirror.
    assert_eq!(assignments(&snapshot_of(&row("trigger-template-default-preset"), None)),
        [("readTmpl".to_owned(), json!("preset-effective")), ("readBoth".to_owned(), json!("character-default"))]);
    // The selected preset's module integration overrides the stored root mirror.
    let module = json!({"id":"mirror","name":"Mirror","trigger":start(json!([
        {"type":"v2SetVar","operator":"=","var":"fromMirror","valueType":"value","value":"yes","indent":0}]))});
    let integration = |selected: &str| database(&json!({"root":{"modules":[module],"enabledModules":[],"moduleIntergration":"mirror"},
        "preset":{"moduleIntergration":selected}}));
    assert_eq!(assignments(&snapshot_of(&integration(""), None)), Vec::<(String, Value)>::new());
    assert_eq!(assignments(&snapshot_of(&integration("mirror"), None)), [("fromMirror".to_owned(), json!("yes"))]);
    // Trigger case mapping can run without host capture.
    let upper = database(&json!({"character":{"triggerscript":start(json!([
        {"type":"v2ToUpperCase","outputVar":"upper","source":"\u{e0}b","sourceType":"value","indent":0}]))}}));
    assert_eq!(assignments(&snapshot_of(&upper, None)), [("upper".to_owned(), json!("\u{c0}B"))]);
    // `{{getvar}}` of a truthy number the trigger read throws a TypeError in TS, and of an object holding `var` reads that
    // `var`; both decline. A string reads as written.
    let read = |element: &str| database(&json!({"conversation":{"scriptstate":{"$vals":format!("[{element}]")}},
        "character":{"triggerscript":start(json!([
            {"type":"v2GetArrayVar","var":"vals","index":"0","indexType":"value","outputVar":"read","indent":0},
            {"type":"v2SystemPrompt","location":"start","value":"Read {{getvar::read}}.","valueType":"value","indent":0}]))}}));
    for element in ["1.5", r#"{"text":"t","var":{"x":"1"}}"#] {
        let snapshot = snapshot_of(&read(element), None);
        assert_eq!(admitted(&snapshot), Ok(()), "{element}");
        assert_eq!(prepare_ollama_owned(&snapshot).result.map(|_| ()), Err(PreparationError::Unsupported("triggers".into())), "{element}");
    }
    let text = snapshot_of(&read("\"a\""), None);
    assert_eq!(admit_ollama(&text).map(|_| ()), Ok(()));
    assert!(prepare_ollama(&text).unwrap().messages.iter().any(|message| message.content == "Read a."));
    // A message the trigger appends takes its ID from operating-system entropy, not `Math.random()`: a send with an empty
    // tape prepares it.
    let impersonate = snapshot_of(&row("trigger-impersonate"), None);
    assert_eq!(admit_ollama(&impersonate).map(|_| ()), Ok(()));
    assert!(prepare_ollama_with(&impersonate, &Draws::Pinned(Entropy::pinned(0.0, &[]))).result.is_ok());
}

// The history macro returns a JSON array of serialized rows, starting with the greeting on a full chat.
pub(crate) fn recap_rows(messages: &[Value]) -> Vec<Value> {
    let recap = messages.iter().find_map(|row| row["content"].as_str()?.strip_prefix("Recap ")).expect("missing history recap");
    let entries: Vec<String> = serde_json::from_str(recap).unwrap();
    let mut rows = entries.iter().map(|entry| serde_json::from_str::<Value>(entry).unwrap());
    assert_eq!(rows.next().unwrap(), json!({"role":"char","data":"Synthetic greeting."}));
    rows.collect()
}

// The same reserved send draws fresh IDs on each run. Only a prompt reading whole rows sends those IDs.
#[test]
fn history_reads_the_ids_the_start_trigger_assigned_to_appended_messages() {
    use crate::native_generation::{operation::Start, service};
    let fixture = cases();
    let case = fixture["cases"].as_array().unwrap().iter().find(|case| case["id"] == "trigger-impersonate").unwrap();
    let (_directory, mut store, mut intent) = stored(&database(case));
    intent.host = recorded_host(case);
    let (_, draws) = pinned(case, store.generation_preparation_snapshot(&intent).unwrap());
    let ticket = service::reserve_ollama(&mut store, &intent).unwrap();
    let Start::Started { owner, .. } = store.generation_resume_preparation(&ticket).unwrap() else { panic!() };
    store.generation_ensure_history_ids(&owner).unwrap();
    let owned = store.generation_owned_preparation_snapshot(&owner).unwrap().unwrap();
    let (first, second) = (prepare_ollama_with(&owned, &draws), prepare_ollama_with(&owned, &draws));
    let request = |attempt: &crate::native_generation::prepare::PreparationAttempt| match attempt.result.as_ref().unwrap() {
        crate::native_generation::prepare::PreparedSend::Turn(turn) => serde_json::to_value(turn).unwrap(),
        stopped => panic!("{stopped:?}"),
    };
    assert_eq!(request(&first), request(&second));
    let (first_plan, first_ids) = without_appended_ids(&first.variables, &owned.history.messages);
    let (second_plan, second_ids) = without_appended_ids(&second.variables, &owned.history.messages);
    assert_eq!(first_plan, second_plan);
    assert_eq!(first_ids.len(), 2);
    assert!(first_ids.iter().all(|id| !second_ids.contains(id)));
    // The recap must contain the edits from its own run, including both new IDs.
    let mut reads = case.clone();
    reads["character"]["depth_prompt"] = json!({"depth":1,"prompt":"Recap {{history}}"});
    let (_directory, mut store, mut intent) = stored(&database(&reads));
    intent.host = recorded_host(&reads);
    let (snapshot, draws) = pinned(&reads, store.generation_preparation_snapshot(&intent).unwrap());
    assert_eq!(admitted(&snapshot), Ok(()));
    let attempt = prepare_ollama_with(&snapshot, &draws);
    let rows = recap_rows(request(&attempt)["messages"].as_array().unwrap());
    assert_eq!(rows.len(), 5);
    assert_eq!(rows, messages_after(&snapshot.history.messages, &attempt.variables));
}

// TS sends one request whatever `requestRetrys` holds (the `retry-*` effects of `ollama-oracle.test.ts`), so the route
// admits every stored value.
#[test]
fn a_configured_retry_count_is_admitted() {
    use crate::native_generation::service;
    for retries in [json!(2), json!(10), json!(null), json!("3")] {
        let (_directory, mut store, intent) = stored(&database(&json!({"root":{"requestRetrys":retries}})));
        let ticket = service::reserve_ollama(&mut store, &intent).unwrap_or_else(|error| panic!("{retries}: {error:?}"));
        assert!(matches!(service::prepare_reserved_ollama(&mut store, &ticket).unwrap(), service::PreparedGeneration::Ready { .. }), "{retries}");
    }
}

#[test]
fn editoutput_static_admission_covers_unmatched_rules_before_reservation() {
    use crate::native_generation::service::{self, GenerationError};
    let now = now() as i64;
    let host = |excluded| HostCapture::new(vec![(now - 86_400_000, 0)], now + 86_400_000)
        .with_regex_excluded(excluded);
    let rule = |pattern: &str, replacement: &str, flag: &str| json!({"type":"editoutput","in":pattern,"out":replacement,"flag":flag,"ableFlag":!flag.is_empty()});
    let predicate = "{{greater::{{chatindex}}::0}}";
    let cases = [
        (rule(predicate, "safe", "g<cbs>"), "regex.replacementCbs"),
        (rule("{{screenwidth}}", "safe", "g<cbs>"), "regex.replacementCbs"),
        (rule("{{getvar::unsafe}}", "@@emo happy", "g<cbs>"), "regex.replacementCbs"),
        (rule("{{setvar::x::value}}", "safe", "g<cbs>"), "regex.replacementCbs"),
        (rule("{{char}}", "safe", "gv<cbs>"), "regex.engine"),
        (rule("absent", "@@inject", ""), "regex.inject"),
        (rule("absent", "safe", "g<inject>"), "regex.inject"),
        (rule("absent", "safe", "gv"), "regex.engine"),
        (rule("absent", "{{screenwidth}}", ""), "regex.replacementCbs"),
        (rule("absent", "{{getvar::{{random::safe::unsafe}}}}", ""), "regex.replacementCbs"),
        (rule("absent", "{{getvar::$1}}", ""), "regex.replacementCbs"),
        (rule("absent", "{{description}}", ""), "regex.replacementCbs"),
        (rule("absent", "{{#func f}}{{screenwidth}}{{/func}}{{call::f}}", ""), "regex.replacementCbs"),
        (rule("(absent)", "{{setvar::mood::$1}}", ""), "regex.replacementCbs"),
        (rule("absent", "{{setvar::mood::{{user}}}}", ""), "regex.replacementCbs"),
    ];
    let mut cases: Vec<_> = cases.into_iter().map(|(script, name)| (vec![script], name)).collect();
    // A stored <cbs> still parses the cache key with Custom Flag off, even for an invalid static pattern.
    for pattern in ["({{setvar::x::value}}", predicate] {
        let mut cache_only = rule(pattern, "safe", "g<cbs>");
        cache_only["ableFlag"] = json!(false);
        cases.push((vec![cache_only], "regex.replacementCbs"));
    }
    let large_nan_plan: Vec<_> = (0..64).map(|index| rule("absent", "safe", if index == 0 { "g<order NaN>" } else { "g" })).collect();
    cases.push((large_nan_plan, "regex.engine"));
    for (scripts, name) in cases {
        let patch = json!({"character":{"customscript":scripts},"conversation":{"scriptstate":{"$safe":"literal","$unsafe":"{{screenwidth}}"}}});
        let (_directory, mut store, mut intent) = stored(&database(&patch));
        intent.host = Some(host(false));
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        assert_eq!(admitted(&snapshot), Err(PreparationError::Unsupported(name.into())), "{patch}");
        assert!(matches!(service::reserve_ollama(&mut store, &intent), Err(GenerationError::Preparation(PreparationError::Unsupported(ref value))) if value == name), "{patch}");
        assert_eq!(store.revision().unwrap(), intent.target.expected_revision);
        assert!(service::active_generations(&store).unwrap().is_empty());
    }
    // Invalid/empty patterns cannot execute their replacement, while the supported rules retain their order.
    let scripts = json!([rule("(", "{{screenwidth}}", ""), rule("", "{{description}}", ""),
        rule("{{char}}", predicate, "g<cbs>"), rule("absent", "@@repeat_back end", ""),
        rule("seed", "{{getvar::{{getvar::key}}}} {{char}} {{user}}", "")]);
    let patch = json!({"character":{"customscript":scripts},"conversation":{"scriptstate":{"$key":"safe","$safe":"literal","$unused":"{{screenwidth}}"}}});
    let (_directory, mut store, mut intent) = stored(&database(&patch));
    intent.host = Some(host(false));
    assert!(crate::native_generation::prepare::admit_ollama(&store.generation_preparation_snapshot(&intent).unwrap()).is_ok());
    // `@@emo` names an emotion with the rest of its replacement, which is never parsed.
    for streaming in [false, true] {
        let patch = json!({"root":{"useStreaming":streaming},"character":{"customscript":[
            rule("absent", "@@emo {{screenwidth}}", ""),
            rule("seed", "{{setvar::mood::bright}}{{addvar::n::1}}{{setdefaultvar::color::blue}}bright", "g")
        ]}});
        let (_directory, mut store, mut intent) = stored(&database(&patch));
        intent.host = Some(host(false));
        assert_eq!(admitted(&store.generation_preparation_snapshot(&intent).unwrap()), Ok(()), "{patch}");
        assert!(service::reserve_ollama(&mut store, &intent).is_ok(), "{patch}");
    }
    // Exclusion removes an unsafe preset rule; the engine admits property classes and a small NaN-order plan.
    for patch in [json!({"preset":{"regex":[rule("absent", "{{screenwidth}}", "")]}}),
        json!({"character":{"customscript":[rule("\\p{L}", "safe", "gu")]}}),
        json!({"character":{"customscript":[rule("absent", "safe", "g<order NaN>")]}})] {
        let (_directory, mut store, mut intent) = stored(&database(&patch));
        intent.host = Some(host(true));
        assert!(crate::native_generation::prepare::admit_ollama(&store.generation_preparation_snapshot(&intent).unwrap()).is_ok(), "{patch}");
    }
    for (patch, name) in [
        (json!({"root":{"dynamicAssets":true},"character":{"customscript":[rule("absent", "safe", "")],"additionalAssets":[["asset","synthetic-path","txt"]]}}), "memory-local-embedding"),
        (json!({"character":{"triggerscript":[{"comment":"","type":"manual","conditions":[],"effect":[{"type":"triggerlua","code":"function onOutput(id) setChatRole(id, 0, 'user') end"}]}]}}), "lua-output"),
        (json!({"character":{"triggerscript":[{"comment":"","type":"manual","conditions":[],"effect":[{"type":"triggercode","code":"synthetic"}]}]}}), "triggers"),
        (json!({"root":{"plugins":[{"enabled":true,"version":"3.0","name":"synthetic"}]}}), "plugins"),
    ] {
        let (_directory, mut store, mut intent) = stored(&database(&patch));
        intent.host = Some(host(false));
        assert!(matches!(service::reserve_ollama(&mut store, &intent), Err(GenerationError::Preparation(PreparationError::Unsupported(ref value))) if value == name), "{patch}");
        assert_eq!(store.revision().unwrap(), intent.target.expected_revision);
    }
}

#[test]
fn dynamic_assets_require_effective_scripts() {
    use crate::native_generation::service::{self, GenerationError};
    let rule = json!({"type":"editdisplay","in":"absent","out":"replacement"});
    for (source, excluded, dynamic) in [
        ("none", false, false), ("unselected", false, false),
        ("module", true, false), ("preset", true, false),
        ("module", false, true), ("preset", false, true), ("character", true, true),
    ] {
        let mut patch = json!({"root":{"dynamicAssets":true,"hypaModel":"nomicGPU2"},
            "character":{"additionalAssets":[["pic","assets/pic.png","png"]]}});
        match source {
            "module" | "unselected" => {
                patch["root"]["modules"] = json!([{"id":"m","regex":[rule]}]);
                if source == "module" { patch["root"]["enabledModules"] = json!(["m"]); }
            }
            "preset" => patch["preset"] = json!({"regex":[rule]}),
            "character" => patch["character"]["customscript"] = json!([rule]),
            _ => {}
        }
        let (_directory, mut store, mut intent) = stored(&database(&patch));
        intent.host = Some(lore_host().with_regex_excluded(excluded));
        if dynamic {
            assert!(matches!(service::reserve_ollama(&mut store, &intent),
                Err(GenerationError::Preparation(PreparationError::Unsupported(ref value))) if value == "memory-local-embedding"),
                "{source}, excluded={excluded}");
            assert!(service::active_generations(&store).unwrap().is_empty());
        } else {
            let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
            assert_eq!(admitted(&snapshot), Ok(()), "{source}, excluded={excluded}");
            let turn = prepare_ollama(&snapshot).unwrap();
            assert!(turn.messages.iter().any(|row| row.content.trim() == "Second question."), "{source}, excluded={excluded}");
        }
        assert_eq!(store.revision().unwrap(), intent.target.expected_revision);
    }
}

fn effect_budget() -> risunest_ir::Budget {
    risunest_ir::Budget::new(risunest_ir::Limits { max_owned_bytes: 1 << 20, max_json_bytes: 1 << 20, max_text_units: 1 << 18,
        max_values: 1 << 16, max_depth: 128, max_work: 1 << 20 },
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false))).unwrap()
}

fn lore_variable(name: &str, budget: &risunest_ir::Budget) -> risunest_ir::stage::Effect {
    risunest_ir::stage::Effect::ChatVariable { name: risunest_ir::Text::from_str(name, budget).unwrap(),
        value: risunest_ir::Value::Text(risunest_ir::Text::from_str("true", budget).unwrap()) }
}

#[test]
fn variable_plan_keeps_assignment_order_and_original_presence() {
    use crate::native_generation::preparation_effects::preparation_variables;
    let (_directory, mut store, intent) = stored(&database(&json!({"conversation":{"scriptstate":{
        "$__internal_ka_null":null,"$__internal_da_value":{"nested":[1,false]},"unrelated":"preserved"}}})));
    let mut snapshot = store.generation_preparation_snapshot(&intent).unwrap();
    snapshot.selected_preset_id = Some("gui-selection".into());
    let budget = effect_budget();
    let names = ["__internal_ka_missing", "__internal_ka_null", "__internal_da_value", "__internal_ka_missing", "__internal_ka_"];
    let effects = names.iter().map(|name| lore_variable(name, &budget)).collect::<Vec<_>>();
    let (plan, result) = preparation_variables(&snapshot, &effects);
    assert_eq!(result, Ok(()));
    assert_eq!(plan.assignments, names.map(|name| (name.to_owned(), json!("true"))));
    assert_eq!(plan.original.len(), 4);
    assert_eq!(plan.original["$__internal_ka_missing"], None);
    assert_eq!(plan.original["$__internal_ka_null"], Some(Value::Null));
    assert_eq!(plan.original["$__internal_da_value"], Some(json!({"nested":[1,false]})));
    assert_eq!(plan.selected_preset_id.as_deref(), Some("gui-selection"));
    for state in [None, Some(Value::Null)] {
        snapshot.history.conversation.as_object_mut().unwrap().remove("scriptstate");
        if let Some(state) = state { snapshot.history.conversation["scriptstate"] = state; }
        snapshot.selected_preset_id = None;
        let (plan, result) = preparation_variables(&snapshot, &effects);
        assert_eq!(result, Ok(()));
        assert!(plan.original.values().all(Option::is_none));
        assert_eq!(plan.selected_preset_id, None);
    }
    for state in [json!([]), json!(7), json!(false), json!("invalid")] {
        snapshot.history.conversation["scriptstate"] = state;
        let (plan, result) = preparation_variables(&snapshot, &effects);
        assert_eq!(result, Ok(()));
        assert_eq!(plan.assignments, names.map(|name| (name.to_owned(), json!("true"))));
        assert!(plan.original.values().all(Option::is_none));
        assert_eq!(plan.malformed_scriptstate.as_ref(), snapshot.history.conversation.get("scriptstate"));
    }
}

#[test]
fn variable_plan_rejects_unrepresentable_effects_without_losing_completed_prefix() {
    use crate::native_generation::preparation_effects::preparation_variables;
    use risunest_ir::{stage::{Effect, MessageEdit}, OwnedVec, Text, Value as Ir};
    let (_directory, mut store, intent) = stored(&database(&json!({})));
    let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
    let budget = effect_budget();
    let note = |value| Effect::ChatField { field: Text::from_str("note", &budget).unwrap(), value };
    // The author note is text only.
    let invalids = [
        (note(Ir::Undefined), "effect.note"),
        (note(Ir::Number(f64::NAN)), "effect.note"),
        (note(Ir::Object(OwnedVec::new(&budget).unwrap())), "effect.note"),
        (note(Ir::Null), "effect.note"),
        (note(Ir::Bool(true)), "effect.note"),
        (note(Ir::Number(1.0)), "effect.note"),
        (Effect::ChatField { field: Text::from_str("unknownTestField", &budget).unwrap(), value: Ir::Null }, "effect"),
        (Effect::Message(MessageEdit::Replace { messages: Ir::Number(1.0) }), "effect.message"),
        (Effect::Message(MessageEdit::SetData { index: 0.0, data: Ir::Number(1.0) }), "effect.message"),
        (Effect::CharacterField { field: Text::from_str("chaId", &budget).unwrap(), value: Text::from_str("other", &budget).unwrap() }, "effect"),
    ];
    for (invalid, name) in invalids {
        let effects = vec![lore_variable("__internal_da_prefix", &budget), invalid, lore_variable("__internal_ka_after", &budget)];
        let (plan, result) = preparation_variables(&snapshot, &effects);
        assert_eq!(result, Err(PreparationError::Invalid(name.into())));
        assert_eq!(plan.assignments, [("__internal_da_prefix".to_owned(), json!("true"))]);
        assert_eq!((plan.original.len(), &plan.note), (1, &None));
    }
    // A record write of a unit the reservation's guard does not hold declines without a record.
    let mut snapshot = snapshot;
    snapshot.record_units = Some(vec![crate::native_generation::preparation_effects::RecordUnit::Character("desc")]);
    let rename = Effect::CharacterField { field: Text::from_str("name", &budget).unwrap(), value: Text::from_str("Renamed", &budget).unwrap() };
    let (plan, result) = preparation_variables(&snapshot, &[rename]);
    assert_eq!(result, Err(PreparationError::Invalid("effect.record".into())));
    assert!(plan.records.is_empty());
    // A persona selected after the reservation named another one keeps its prompt, and the other writes stay.
    use crate::native_generation::preparation_effects::RecordUnit;
    snapshot.record_units = Some(vec![RecordUnit::Character("desc"), RecordUnit::Persona("persona-other".into())]);
    let effects = [Effect::PersonaPrompt { value: Ir::Text(Text::from_str("Written persona.", &budget).unwrap()) },
        Effect::CharacterValue { field: Text::from_str("desc", &budget).unwrap(), value: Ir::Text(Text::from_str("Written.", &budget).unwrap()) }];
    let (plan, result) = preparation_variables(&snapshot, &effects);
    assert_eq!(result, Ok(()));
    assert_eq!(plan.records.iter().map(|record| &record.unit).collect::<Vec<_>>(), [&RecordUnit::Character("desc")]);
}

// A chat variable, whether a trigger, CBS, lore or Lua wrote it, is stored as TS holds it after its next save and reload:
// `undefined` removes the variable (an absent one stays absent), a non-finite number is null, -0 is 0, an array or object
// is its JSON with an `undefined` member left out and null in an array, an isolated surrogate in a value, a key or the
// name is one U+FFFD, and of two keys that become the same the later value is kept.
#[test]
fn variable_plan_stores_what_ts_saves_for_each_value() {
    use crate::native_generation::preparation_effects::preparation_variables;
    use risunest_ir::{stage::Effect, OwnedVec, Text, Value as Ir};
    let (_directory, mut store, intent) = stored(&database(&json!({"conversation":{"scriptstate":{"$kept":"old","$gone":"old"}}})));
    let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
    let budget = effect_budget();
    let text = |units: &[u16]| Text::from_units(units, &budget).unwrap();
    let list = |items: Vec<Ir>| {
        let mut list = OwnedVec::new(&budget).unwrap();
        for item in items { list.push(item).unwrap(); }
        Ir::Array(list)
    };
    let object = |entries: Vec<(Text, Ir)>| {
        let mut object = OwnedVec::new(&budget).unwrap();
        for entry in entries { object.push(entry).unwrap(); }
        Ir::Object(object)
    };
    let write = |name: &str, value| Effect::ChatVariable { name: Text::from_str(name, &budget).unwrap(), value };
    let effects = vec![
        write("ratio", Ir::Number(f64::NAN)), write("high", Ir::Number(f64::INFINITY)), write("low", Ir::Number(f64::NEG_INFINITY)),
        write("zero", Ir::Number(-0.0)), write("count", Ir::Number(2.0)), write("half", Ir::Number(0.5)),
        write("list", list(vec![Ir::Number(1.0), Ir::Undefined, Ir::Number(f64::NAN)])),
        write("inv", object(vec![(text(&[0x70]), Ir::Number(2.0)), (text(&[0x75]), Ir::Undefined),
            (text(&[0x6b, 0xd800]), Ir::Text(text(&[0xdc00, 0x61])))])),
        write("merged", object(vec![(text(&[0xd800]), Ir::Number(1.0)), (text(&[0xfffd]), Ir::Number(2.0))])),
        Effect::ChatVariable { name: text(&[0x74, 0xd821]), value: Ir::Text(text(&[0xd821])) },
        write("absent", Ir::Undefined), write("gone", Ir::Undefined),
        write("kept", Ir::Undefined), write("kept", Ir::Text(Text::from_str("new", &budget).unwrap())),
    ];
    let (plan, result) = preparation_variables(&snapshot, &effects);
    assert_eq!(result, Ok(()));
    assert_eq!(stored_after(&snapshot.history.conversation, &plan).0, json!({"$kept": "new", "$ratio": null, "$high": null,
        "$low": null, "$zero": 0, "$count": 2, "$half": 0.5, "$list": [1, null, null], "$inv": {"p": 2, "k\u{FFFD}": "\u{FFFD}a"},
        "$merged": {"\u{FFFD}": 2}, "$t\u{FFFD}": "\u{FFFD}"}));
}

#[test]
fn preparation_carrier_retains_variables_and_the_original_failure() {
    use crate::native_generation::prepare::{preparation_from_outcome, prepare_ollama_owned, PreparedSend};
    use risunest_prompt::machine::{PromptFailure, PromptOutcome, PromptOutput};
    use risunest_ir::{stage::Effect, Text, Value as Ir};
    let (_directory, mut store, intent) = stored(&database(&json!({})));
    let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
    let budget = effect_budget();
    let ready = |tokens, effects| PromptOutcome::Ready(PromptOutput { prompt_text: None, messages: Vec::new(), input_tokens: tokens,
        output_tokens: 1.0, max_tokens: 1.0, max_context: 4096.0, biases: Vec::new(), effects });
    let effects = || vec![lore_variable("__internal_ka_written", &budget),
        Effect::ChatField { field: Text::from_str("lastMemory", &budget).unwrap(), value: Ir::Text(Text::from_str("memory", &budget).unwrap()) }];
    // The author note is text only.
    let unrepresentable = || Effect::ChatField { field: Text::from_str("note", &budget).unwrap(), value: Ir::Undefined };
    let attempt = preparation_from_outcome(&snapshot, Ok(ready(1.0, effects())), Vec::new());
    assert_eq!(attempt.result.unwrap().turn().last_memory, Some(Some(json!("memory"))));
    let memory = attempt.variables.last_memory.as_ref().unwrap();
    assert_eq!((&memory.value, &memory.original), (&Some(json!("memory")), &snapshot.history.conversation.get("lastMemory").cloned()));
    assert_eq!(attempt.variables.assignments, [("__internal_ka_written".to_owned(), json!("true"))]);
    for original in [PreparationError::Invalid("start-stage".into()), PreparationError::Invalid("resume-stage".into()),
        PreparationError::Tokenizer("tokenizer-original".into())] {
        let mut prefix = effects();
        prefix.push(unrepresentable());
        let attempt = preparation_from_outcome(&snapshot, Err(original.clone()), prefix);
        assert_eq!(attempt.result.unwrap_err(), original);
        assert_eq!(attempt.variables.last_memory.as_ref().unwrap().value, Some(json!("memory")));
        assert_eq!(attempt.variables.assignments, [("__internal_ka_written".to_owned(), json!("true"))]);
    }
    for (reason, expected) in [
        (PromptFailure::ContextLimit { required_tokens: 5000.0, recheck: true }, PreparationError::ContextLimit),
        (PromptFailure::Unsupported("original-refusal".into()), PreparationError::Unsupported("original-refusal".into())),
        (PromptFailure::Memory(Text::from_str("memory-error", &budget).unwrap()), PreparationError::Memory("memory-error".into())),
    ] {
        let mut prefix = effects();
        prefix.push(unrepresentable());
        let attempt = preparation_from_outcome(&snapshot, Ok(PromptOutcome::Failed { reason, effects: prefix }), Vec::new());
        assert_eq!(attempt.result.unwrap_err(), expected);
        assert_eq!(attempt.variables.last_memory.as_ref().unwrap().value, Some(json!("memory")));
        assert_eq!(attempt.variables.assignments.len(), 1);
    }
    // A start trigger's stop ends the send with the writes it can store.
    let stop = |effects| PromptOutcome::Failed { reason: PromptFailure::StopSending, effects };
    let attempt = preparation_from_outcome(&snapshot, Ok(stop(effects())), Vec::new());
    assert!(matches!(attempt.result, Ok(PreparedSend::Stopped)), "{:?}", attempt.result);
    assert_eq!(attempt.variables.assignments, [("__internal_ka_written".to_owned(), json!("true"))]);
    let mut prefix = effects();
    prefix.push(unrepresentable());
    let attempt = preparation_from_outcome(&snapshot, Ok(stop(prefix)), Vec::new());
    assert_eq!(attempt.result.unwrap_err(), PreparationError::Invalid("effect.note".into()));
    assert_eq!(attempt.variables.assignments.len(), 1);
    let attempt = preparation_from_outcome(&snapshot, Ok(ready(f64::INFINITY, effects())), Vec::new());
    assert_eq!(attempt.result.unwrap_err(), PreparationError::Invalid("inputTokens".into()));
    assert_eq!(attempt.variables.assignments.len(), 1);
    let null_memory = vec![lore_variable("__internal_ka_written", &budget),
        Effect::ChatField { field: Text::from_str("lastMemory", &budget).unwrap(), value: Ir::Null }];
    let attempt = preparation_from_outcome(&snapshot, Ok(ready(0.5, null_memory)), Vec::new());
    let turn = attempt.result.unwrap().turn();
    assert_eq!(turn.last_memory, Some(Some(Value::Null)));
    assert_eq!(turn.input_tokens.as_f64(), Some(0.5));
    assert_eq!(attempt.variables.assignments.len(), 1);
    let mut invalid = effects();
    invalid.push(unrepresentable());
    let attempt = preparation_from_outcome(&snapshot, Ok(ready(1.0, invalid)), Vec::new());
    assert_eq!(attempt.result.unwrap_err(), PreparationError::Invalid("effect.note".into()));
    assert_eq!(attempt.variables.assignments.len(), 1);
    let ordinary = prepare_ollama_owned(&snapshot);
    assert!(ordinary.variables.assignments.is_empty());
    let mut refused = snapshot;
    refused.preset["aiModel"] = json!("unsupported-model");
    let attempt = prepare_ollama_owned(&refused);
    assert_eq!(attempt.result.unwrap_err(), PreparationError::Unsupported("model".into()));
    assert!(attempt.variables.assignments.is_empty());
}


fn lore_host() -> HostCapture {
    HostCapture::new(vec![(0, 0)], 8_640_000_000_000_000)
}

fn lore_entry(id: &str, content: &str) -> Value {
    json!({"id":id,"key":"","content":content,"alwaysActive":true,"insertorder":100,"comment":id})
}

fn lore_database(case: &Value) -> Value {
    let mut db = database(case);
    db["loreBookDepth"] = json!(10);
    db["loreBookToken"] = json!(1000);
    if db["characters"][0].get("loreSettings").is_none() {
        db["characters"][0]["loreSettings"] = json!({"recursiveScanning":false});
    }
    db
}

#[test]
fn presend_history_keeps_disabled_and_reset_rows_and_their_variables() {
    use crate::native_generation::prepare::prepare_ollama_owned;
    let same = "{{getvar::same}}{{addvar::n::1}}";
    let case = json!({"conversation":{"bindedPersona":"persona-a","scriptstate":{"$same":same,"preserve":"value"}},"messages":[
        {"role":"user","chatId":"before","data":"{{char}}{{setvar::n::2}}","futureMessage":{"preserve":true}},
        {"role":"char","chatId":"reset","disabled":"allBefore","data":"{{user}} reset."},
        {"role":"user","chatId":"disabled","disabled":true,"data":same},
        {"role":"user","chatId":"selected","data":"Selected {{getvar::n}}."}
    ]});
    let (_directory, mut store, intent) = stored(&database(&case));
    let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
    assert_eq!(admitted(&snapshot), Ok(()));
    let attempt = prepare_ollama_owned(&snapshot);
    let messages = attempt.result.unwrap().turn().messages;
    assert_eq!(messages.iter().filter(|message| message.role == "user").map(|message| message.content.as_str()).collect::<Vec<_>>(),
        ["Selected 3."]);
    let mut expected = case["messages"].as_array().unwrap().clone();
    expected[0]["data"] = json!("Synthetic character");
    expected[1]["data"] = json!("Synthetic user reset.");
    expected[3]["data"] = json!("Selected 3.");
    assert_eq!(messages_after(&snapshot.history.messages, &attempt.variables), expected);
    assert_eq!(stored_after(&snapshot.history.conversation, &attempt.variables).0, json!({"$same":same,"$n":"3","preserve":"value"}));
}

#[test]
fn presend_history_drives_lore_activation_and_keeps_its_writes_before_a_decline() {
    use crate::native_generation::{operation::Phase, prepare::prepare_ollama_owned};
    for unavailable in [false, true] {
        let mut matched = lore_entry("matched", if unavailable { "{{screenwidth}}" } else { "Matched the rewritten row." });
        matched["key"] = json!("opal");
        matched["alwaysActive"] = json!(false);
        let mut forced = lore_entry("forced", "@@keep_activate_after_match\nRead the newly set variable.");
        forced["key"] = json!("absent keyword");
        forced["alwaysActive"] = json!(false);
        let case = json!({"character":{"loreSettings":{"scanDepth":1,"recursiveScanning":false},"globalLore":[matched,forced]},
            "messages":[{"role":"user","chatId":"first","data":"{{setvar::marker::opal}}{{setvar::__internal_ka_forced::true}}First."},
                        {"role":"user","chatId":"last","data":"Look at the {{getvar::marker}}."}]});
        let (_directory, mut store, mut intent) = stored(&lore_database(&case));
        intent.host = Some(lore_host());
        let before = store.read_conversation("character", "conversation", None).unwrap().unwrap().value;
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        assert_eq!(admitted(&snapshot), Ok(()));
        if unavailable {
            // The decline fails the owned send, which keeps the variables the history set before it.
            assert_eq!(owned_failure(&mut store, &intent), Ok((PreparationError::Unsupported("cbs.screenwidth".into()), Phase::Failed)));
            let mut scriptstate = before.get("scriptstate").cloned().unwrap_or_else(|| json!({}));
            scriptstate["$marker"] = json!("opal");
            scriptstate["$__internal_ka_forced"] = json!("true");
            let saved = store.read_conversation("character", "conversation", None).unwrap().unwrap().value;
            assert_eq!(saved["scriptstate"], scriptstate, "{saved}");
        } else {
            let messages = prepare_ollama_owned(&snapshot).result.unwrap().turn().messages.into_iter()
                .map(|message| message.content).collect::<Vec<_>>().join("\n");
            assert!(messages.contains("Matched the rewritten row."), "{messages}");
            assert!(messages.contains("Read the newly set variable."), "{messages}");
            assert!(messages.contains("Look at the opal."), "{messages}");
            assert_eq!(store.revision().unwrap(), intent.target.expected_revision);
            assert_eq!(store.read_conversation("character", "conversation", None).unwrap().unwrap().value, before);
        }
    }
}

#[test]
fn real_lore_uses_effective_defaults_and_shares_completed_variables_with_later_cbs() {
    use crate::native_generation::prepare::prepare_ollama_owned;
    let case = json!({"root":{"templateDefaultVariables":"__internal_ka_first=true"},
        "preset":{"templateDefaultVariables":"__internal_ka_first=false"},
        "character":{"globalLore":[lore_entry("first", "@@keep_activate_after_match\n@@dont_activate_after_match\nfirst lore.")],
            "depth_prompt":{"depth":0,"prompt":"live={{getvar::__internal_ka_first}}/{{getvar::__internal_da_first}}"}},
        "conversation":{"localLore":[lore_entry("second", "@@keep_activate_after_match\nlater={{getvar::__internal_ka_first}}.")]}});
    let (_directory, mut store, mut intent) = stored(&lore_database(&case));
    intent.host = Some(lore_host());
    let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
    let before = store.read_conversation("character", "conversation", None).unwrap().unwrap().value;
    assert_eq!(admitted(&snapshot), Ok(()));
    let attempt = prepare_ollama_owned(&snapshot);
    assert_eq!(attempt.variables.assignments, ["__internal_ka_first", "__internal_da_first", "__internal_ka_second"]
        .map(|name| (name.to_owned(), json!("true"))));
    let messages = attempt.result.unwrap().turn().messages.into_iter().map(|message| message.content).collect::<Vec<_>>().join("\n");
    assert!(messages.contains("later=true."), "{messages}");
    assert!(messages.contains("live=true/true"), "{messages}");
    assert_eq!(store.read_conversation("character", "conversation", None).unwrap().unwrap().value, before);
    assert_eq!(store.revision().unwrap(), intent.target.expected_revision);
}

#[test]
fn lua_loads_active_lore_from_the_current_send_with_the_callers_permissions() {
    use crate::native_generation::prepare::prepare_ollama_owned;
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let code = r#"
        onStart = async(function(id)
            setChatVar(id, 'badKey', tostring(loadLoreBooksMain('invalid', 0):await()))
            setChat(id, getChatLength(id) - 1, 'opal')
            setChatVar(id, 'capped', loadLoreBooksMain(id, 4000):await())
            setChatVar(id, 'writes', getChatVar(id, '__internal_ka_once') .. '/' .. getChatVar(id, '__internal_da_once'))
            setChatVar(id, 'label', 'fresh')
            setChatVar(id, 'active', loadLoreBooks(id))
            setChatVar(id, 'prefix', json.decode(loadLoreBooksMain(id, 3997):await()))
        end)
        listenEdit('editRequest', function(id, value)
            setChatVar(id, 'listener', tostring(loadLoreBooksMain(id, 0):await()))
            return value
        end)
    "#;
    let trigger = json!({"type":"start","comment":"","conditions":[],"effect":[{"type":"triggerlua","code":code}]});
    // Prompt lore runs before onStart. Only the edited message can activate this entry.
    let mut once = lore_entry("once", "@@scan_depth 1\n@@keep_activate_after_match\n@@dont_activate_after_match\nOnce");
    once["alwaysActive"] = json!(false);
    once["key"] = json!("opal");
    let mut local = lore_entry("local", "@@role user\n  Local {{getvar::label}}  ");
    local["insertorder"] = json!(50);
    let mut module = lore_entry("module", "@@role assistant\nModule");
    module["insertorder"] = json!(150);
    // Selection counts the short chat variable. Rendering the selected row sees the earlier trigger's local.
    let status = "long ".repeat(48) + "status";
    let declare = json!({"type":"start","comment":"","conditions":[],"effect":[
        {"type":"v2DeclareLocalVar","var":"status","value":status,"valueType":"value","indent":0}
    ]});
    let mut main = lore_entry("main", "@@is_greeting 0\nMain {{getvar::status}}");
    let mut alternate = lore_entry("alternate", "@@is_greeting 1\nAlternate {{getvar::status}}");
    main["insertorder"] = json!(200);
    alternate["insertorder"] = json!(200);
    for (from_module, index, default_index, greeting) in [
        (false, None, 0, "Alternate"),
        (true, Some(Value::Null), 0, "Alternate"),
        (false, Some(json!(-1)), 0, "Main"),
        (true, Some(json!(0)), -1, "Alternate"),
    ] {
        let mut case = json!({
            "root":{"maxContext":8000,"modules":[{"id":"selected","namespace":"ns.selected","lorebook":[module]}]},
            "preset":{"maxContext":4000,"moduleIntergration":"ns.selected"},
            "character":{"firstMsgIndex":default_index,"loreSettings":{"scanDepth":0,"recursiveScanning":false,"tokenBudget":32},
                "globalLore":[lore_entry("card", "Card {{getvar::__internal_ka_once}}"), once, main, alternate]},
            "conversation":{"localLore":[local],"scriptstate":{"$label":"old","$status":"ok"}}
        });
        if from_module {
            case["root"]["modules"][0]["lowLevelAccess"] = json!(true);
            case["root"]["modules"][0]["trigger"] = json!([declare, trigger]);
        } else {
            case["character"]["lowLevelAccess"] = json!(true);
            case["character"]["triggerscript"] = json!([declare, trigger]);
        }
        let mut db = lore_database(&case);
        let chat = &mut db["characters"][0]["chats"][0];
        if let Some(index) = &index {
            chat["fmIndex"] = index.clone();
        } else {
            chat.as_object_mut().unwrap().remove("fmIndex").unwrap();
        }
        let (_directory, mut store, mut intent) = stored(&db);
        intent.host = Some(lore_host());
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        assert_eq!(admitted(&snapshot), Ok(()));
        let attempt = prepare_ollama_owned(&snapshot);
        assert!(attempt.result.is_ok(), "{:?}", attempt.result);
        let state = stored_after(&snapshot.history.conversation, &attempt.variables).0;
        assert_eq!(state["$badKey"], "nil");
        assert_eq!(state["$capped"], "[]");
        assert_eq!(state["$writes"], "true/true");
        assert_eq!(state["$__internal_ka_once"], "true");
        assert_eq!(state["$__internal_da_once"], "true");
        assert_eq!(state["$active"], json!([
            {"role":"user","data":"Local fresh"}, {"role":"system","data":"Card true"}, {"role":"char","data":"Module"},
            {"role":"system","data":format!("{greeting} {status}")}
        ]), "fmIndex={index:?}, firstMsgIndex={default_index}");
        assert_eq!(state["$status"], "ok");
        // Three tokens fit the first and third entries together, but the second ends the walk.
        assert_eq!(state["$prefix"], json!([{"role":"user","data":"Local fresh"}]));
        assert_eq!(state["$listener"], "nil");
    }
}

#[test]
fn lore_text_counts_have_no_message_overhead_and_budget_exclusion_keeps_writes() {
    use crate::native_generation::prepare::prepare_ollama_owned;
    let first = "L05ONLY_FIRST";
    let count = crate::native_tokenizer::count_generation_text(risunest_tokenizer::tiktoken::Encoding::Cl100kBase, first).unwrap();
    for tokens in [count, count - 1] {
        let case = json!({"character":{"loreSettings":{"recursiveScanning":false,"tokenBudget":tokens},"globalLore":[
            lore_entry("first", &format!("@@keep_activate_after_match\n{first}")),
            lore_entry("second", "@@keep_activate_after_match\nL05ONLY_SECOND repeated words exceed the first entry token budget.")]}});
        let (_directory, mut store, mut intent) = stored(&lore_database(&case));
        intent.host = Some(lore_host());
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        assert_eq!(admitted(&snapshot), Ok(()));
        let attempt = prepare_ollama_owned(&snapshot);
        assert_eq!(attempt.variables.assignments, ["__internal_ka_first", "__internal_ka_second"]
            .map(|name| (name.to_owned(), json!("true"))));
        let messages = attempt.result.unwrap().turn().messages.into_iter().map(|message| message.content).collect::<Vec<_>>().join("\n");
        assert_eq!(messages.contains(first), tokens == count, "{messages}");
        assert!(!messages.contains("L05ONLY_SECOND"), "{messages}");
    }
}

#[test]
fn lore_preserves_earlier_tokenizer_failure_and_owned_prefix_before_a_pattern_refusal() {
    use crate::native_generation::{prepare::prepare_ollama_owned, service};
    for module_only in [false, true] {
        for fails in [true, false] {
            let current = if fails { "<|endoftext|> I" } else { "I" };
            let mut case = json!({"character":{"loreSettings":{"recursiveScanning":true},"globalLore":[
                lore_entry("lead", "@@keep_activate_after_match\nlead."),
                lore_entry("current", &format!("@@keep_activate_after_match\n@@dont_activate_after_match\n{current}")),
                json!({"key":"/[a]/v","content":"Unused.","useRegex":true,"insertorder":100})]}});
            if module_only {
                let entries = case["character"].as_object_mut().unwrap().remove("globalLore").unwrap();
                case["root"] = json!({"modules":[{"id":"selected","lorebook":entries}],"enabledModules":["selected"]});
            }
            let (_directory, mut store, mut intent) = stored(&lore_database(&case));
            intent.host = Some(lore_host());
            let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
            assert_eq!(admitted(&snapshot), Ok(()));
            let attempt = prepare_ollama_owned(&snapshot);
            let expected = if fails { PreparationError::Tokenizer("disallowed_special_token".into()) }
                else { PreparationError::Unsupported("unicode_sets".into()) };
            assert_eq!(attempt.result.unwrap_err(), expected);
            let names = if fails { vec!["__internal_ka_lead"] }
                else { vec!["__internal_ka_lead", "__internal_ka_current", "__internal_da_current"] };
            assert_eq!(attempt.variables.assignments, names.iter().map(|name| (name.to_string(), json!("true"))).collect::<Vec<_>>());
            assert_eq!(store.revision().unwrap(), intent.target.expected_revision);
            assert!(service::active_generations(&store).unwrap().is_empty());
            let ticket = service::reserve_ollama(&mut store, &intent).unwrap();
            if module_only {
                use crate::native_generation::{operation::Phase, owner::OwnerHost, service::ReadyPreparation};
                let host = OwnerHost::new("RisuNest module failure test").unwrap();
                let ReadyPreparation::Failed { error, status } = service::prepare_ready_ollama(&mut store, &ticket, &host).unwrap()
                    else { panic!("module lore failure did not retain its failure carrier") };
                assert_eq!(error, expected);
                assert_eq!((status.phase, status.preparation_ready), (Phase::Failed, false));
                let saved = store.read_conversation("character", "conversation", None).unwrap().unwrap().value;
                for name in ["__internal_ka_lead", "__internal_ka_current", "__internal_da_current"] {
                    assert_eq!(saved["scriptstate"].get(format!("${name}")), names.contains(&name).then_some(&json!("true")), "{name}");
                }
                assert_eq!(saved.get("lastMemory"), snapshot.history.conversation.get("lastMemory"));
                let effects = store.generation_effects_evidence(&ticket).unwrap();
                let revision = store.revision().unwrap();
                service::BEFORE_PREPARATION.with(|hook| *hook.borrow_mut() = Some(Box::new(|| panic!("must not reevaluate failed module lore"))));
                assert!(matches!(service::prepare_ready_ollama(&mut store, &ticket, &host).unwrap(), ReadyPreparation::Existing(status)
                    if status.phase == Phase::Failed && status.preparation_error.as_ref() == Some(&expected)));
                service::BEFORE_PREPARATION.with(|hook| hook.borrow_mut().take());
                assert_eq!(store.revision().unwrap(), revision);
                assert_eq!(store.read_conversation("character", "conversation", None).unwrap().unwrap().value["scriptstate"], saved["scriptstate"]);
                assert_eq!(store.generation_effects_evidence(&ticket).unwrap(), effects);
            }
        }
    }
}

#[test]
fn captured_nonempty_lore_keeps_exact_counts_when_selection_has_no_fragments() {
    use crate::native_generation::prepare::prepare_ollama_owned;
    for module_only in [false, true] {
        for mode in ["inactive", "excluded", "injection"] {
            let mut entry = lore_entry("only", "@@keep_activate_after_match\nunused lore.");
            if mode == "inactive" { entry["alwaysActive"] = json!(false); }
            if mode == "injection" { entry["content"] = json!("@@inject_at nowhere\nunused lore."); }
            let mut case = json!({"preset":{"maxContext":200,"maxResponse":0},"character":{
                "globalLore":[entry],"loreSettings":{"recursiveScanning":false,"tokenBudget":if mode == "excluded" { 0 } else { 1000 }},
                "depth_prompt":{"depth":0,"prompt":"{{screenwidth}}"}},
                "messages":[{"role":"user","chatId":"long","data":" word".repeat(300)}]});
            if module_only {
                let entries = case["character"].as_object_mut().unwrap().remove("globalLore").unwrap();
                case["root"] = json!({"modules":[{"id":"only","lorebook":entries}],"enabledModules":["only"]});
            }
            let (_directory, mut store, mut intent) = stored(&lore_database(&case));
            intent.host = Some(lore_host());
            let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
            assert_eq!(admitted(&snapshot), Ok(()));
            assert_eq!(prepare_ollama_owned(&snapshot).result.unwrap_err(), PreparationError::ContextLimit, "{module_only}/{mode}");
        }
    }
}

#[test]
fn preparation_shares_one_tape_between_cbs_lore_probability_and_later_prompt() {
    use crate::native_generation::prepare::admit_ollama;
    let case = json!({"preset":{"mainPrompt":"{{random::MZERO::MONE}}"},"character":{
        "globalLore":[lore_entry("chance", "@@probability 50\n@@keep_activate_after_match\nnot selected.")],
        "depth_prompt":{"depth":0,"prompt":"{{random::DZERO::DONE}}"}}});
    let (_directory, mut store, mut intent) = stored(&lore_database(&case));
    intent.host = Some(lore_host());
    let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
    assert!(admit_ollama(&snapshot).is_ok());
    // The second draw decides the lore probability and the third the later prompt.
    for (lore_draw, selected) in [(0.9, false), (0.0, true)] {
        let attempt = prepare_ollama_with(&snapshot, &Draws::Pinned(Entropy::pinned(1_700_000_000_000.0, &[0.0, lore_draw, 0.9])));
        if !selected { assert!(attempt.variables.assignments.is_empty()); }
        let messages = attempt.result.unwrap().turn().messages.into_iter().map(|message| message.content).collect::<Vec<_>>().join("\n");
        assert!(messages.contains("MZERO") && messages.contains("DONE"), "{messages}");
        assert_eq!(messages.contains("not selected."), selected, "{messages}");
    }
}

#[test]
fn lore_capabilities_decline_and_unused_lore_settings_stay_dormant() {
    use crate::native_generation::{operation::Phase, prepare::admit_ollama};
    for (patch, expected) in [
        (json!({"character":{"globalLore":[lore_entry("host", "{{screenwidth}}") ]}}), "cbs.screenwidth"),
        (json!({"character":{"globalLore":[lore_entry("large", &"x".repeat(1_048_577))]}}), "tokenizer-input-limit"),
    ] {
        let (_directory, mut store, mut intent) = stored(&lore_database(&patch));
        intent.host = Some(lore_host());
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        let refusal = PreparationError::Unsupported(expected.into());
        // Only the run reaches the lore text, so the reserved send fails.
        assert_eq!(admitted(&snapshot), Ok(()));
        assert_eq!(owned_failure(&mut store, &intent), Ok((refusal, Phase::Failed)), "{patch}");
    }
    let db = database(&json!({"root":{"loreBookDepth":{"unused":true},"loreBookToken":[],"modules":[{"id":"unselected","lorebook":"unused"}]},
        "character":{"loreSettings":{"scanDepth":{},"tokenBudget":[],"recursiveScanning":true}},
        "preset":{"moduleIntergration":""}}));
    let (_directory, mut store, intent) = stored(&db);
    let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
    assert!(admit_ollama(&snapshot).is_ok());
    assert!(prepare_ollama(&snapshot).is_ok());
}


#[test]
fn lore_full_history_uses_captured_and_foreign_speakers() {
    use crate::native_generation::prepare::prepare_ollama_owned;
    for (saying, named, reset) in [
        ("character", false, false), ("character", true, false),
        ("foreign", false, false), ("foreign", true, false),
        ("foreign", false, true), ("foreign", true, true),
    ] {
        let mut message = json!({"role":"char","chatId":"scanned","saying":saying,"data":"needle","disabled":!reset});
        if named { message["name"] = json!("safe"); }
        let mut messages = vec![message];
        if reset { messages.push(json!({"role":"char","chatId":"reset","name":"safe","data":"reset","disabled":"allBefore"})); }
        messages.push(json!({"role":"user","chatId":"latest","data":"Question."}));
        let mut entry = lore_entry("found", "@@keep_activate_after_match\nmatched full history.");
        entry["alwaysActive"] = json!(false);
        entry["key"] = json!("needle");
        let case = json!({"character":{"name":"I","globalLore":[entry]},"messages":messages});
        let (_directory, mut store, mut intent) = stored(&lore_database(&case));
        intent.host = Some(lore_host());
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        assert_eq!(admitted(&snapshot), Ok(()), "{case}");
        let attempt = prepare_ollama_owned(&snapshot);
        let turn = attempt.result.unwrap().turn();
        assert!(turn.messages.iter().any(|row| row.content.contains("matched full history.")), "{case}");
        assert_eq!(attempt.variables.assignments, [("__internal_ka_found".to_owned(), json!("true"))]);
        assert_eq!(store.revision().unwrap(), intent.target.expected_revision);
    }
}

#[test]
fn imported_speakers_preserve_history_roles_and_lore_matches_only_message_data() {
    use crate::native_generation::{inputs::HistoryWindowRequest, operation::{Phase, Start}, prepare::prepare_ollama_owned, service};
    for (reset, windowed) in [(false, false), (true, false), (true, true)] {
        let mut rows = vec![json!({"role":"char","chatId":"scanned","saying":"char-b","data":"needle","disabled":!reset})];
        if reset { rows.push(json!({"role":"char","chatId":"reset","data":"Reset.","disabled":"allBefore"})); }
        rows.extend([
            json!({"role":"char","chatId":"known","saying":"char-b","data":"Reply from {{char}}."}),
            json!({"role":"user","chatId":"question","saying":"char-b","data":"Question."}),
            json!({"role":"char","chatId":"missing","saying":"char-z","data":"Another {{char}}."}),
            json!({"role":"user","chatId":"named","saying":"char-z","name":"Alias","data":"More."}),
            json!({"role":"char","chatId":"explicit","saying":"char-b","name":"Alias","data":"Named reply."}),
            json!({"role":"user","chatId":"latest","saying":"character","data":"Latest."}),
        ]);
        let mut db = lore_database(&json!({"character":{"name":"Selected"},"messages":rows}));
        db["characters"].as_array_mut().unwrap().push(json!({"type":"character","chaId":"char-b","name":"Brin","chatPage":0,"chats":[]}));
        if !windowed {
            // Full-history lore can see the disabled or pre-reset row even though the prompt skips it.
            db["loreBookDepth"] = json!(rows.len());
            db["characters"][0]["globalLore"] = json!([
                {"id":"found","key":"needle","content":"@@keep_activate_after_match\nMatched history.","alwaysActive":false,"insertorder":100},
                {"id":"speaker","key":"Brin,Alias","content":"Matched a name.","alwaysActive":false,"insertorder":100}
            ]);
        }
        let (_directory, mut store, mut intent) = stored(&db);
        intent.host = Some(lore_host());
        if windowed { intent.history_window = Some(HistoryWindowRequest { multiplier: 1.0 }); }
        let ticket = service::reserve_ollama(&mut store, &intent).unwrap();
        let Start::Started { owner, .. } = store.generation_start(&ticket).unwrap() else { panic!("reserved send did not start") };
        assert_eq!(store.generation_ensure_history_ids(&owner).unwrap().phase, Phase::Running);
        let snapshot = store.generation_owned_preparation_snapshot(&owner).unwrap().unwrap();
        let revision = store.revision().unwrap();
        let attempt = prepare_ollama_owned(&snapshot);
        let messages = attempt.result.unwrap().turn().messages;
        for (role, text) in [("assistant", "Reply from Selected."), ("user", "Question."), ("assistant", "Another Selected."),
            ("user", "More."), ("assistant", "Named reply."), ("user", "Latest.")] {
            assert!(messages.iter().any(|message| message.role == role && message.content == text && message.name.is_none()), "{messages:?}");
        }
        assert!(!messages.iter().any(|message| message.content.contains("needle") || message.content.contains("Matched a name.")), "{messages:?}");
        if !windowed {
            assert!(messages.iter().any(|message| message.content.contains("Matched history.")), "{messages:?}");
            assert_eq!(attempt.variables.assignments, [("__internal_ka_found".to_owned(), json!("true"))]);
        }
        let mut expected = rows.clone();
        for row in &mut expected {
            if row["chatId"] == "known" { row["data"] = json!("Reply from Selected."); }
            if row["chatId"] == "missing" { row["data"] = json!("Another Selected."); }
        }
        assert_eq!(messages_after(&rows, &attempt.variables), expected);
        assert_eq!(store.revision().unwrap(), revision);
        let saved = store.read_conversation("character", "conversation", None).unwrap().unwrap().value;
        assert_eq!(saved["message"], json!(rows));
    }
}

#[test]
fn selected_module_lore_and_scripts_follow_canonical_order_and_regex_exclusion() {
    use crate::native_generation::prepare::prepare_ollama_owned;
    let rule = |suffix: &str| json!({"type":"editprocess","in":"CHAIN(?:\\|[A-Z])*","out":format!("$&|{suffix}")});
    let module = |id: &str, namespace: &str| json!({"id":id,"namespace":namespace,
        "lorebook":[lore_entry(&format!("module-{id}"), &format!("@@keep_activate_after_match\nMODULE-{id} sees={{{{getvar::__internal_ka_module-B}}}}/{{{{getvar::moduleDefault}}}}."))],
        "regex":[rule(id)]});
    for excluded in [false, true] {
        let mut selected = persona("selected", json!("Selected user"), json!("Selected persona."));
        selected["embeddedModule"] = json!({"id":"not-bound","trigger":[{"type":"start","effect":[{"type":"v2StopTrigger"}]}]});
        let mut bound = persona("bound", json!("Bound user"), json!("Bound persona."));
        bound["embeddedModule"] = json!({"id":"B","lorebook":[lore_entry("embedded-poison", "EMBEDDED_POISON")],
            "trigger":[{"type":"start","effect":[{"type":"v2StopTrigger"}]}]});
        let case = json!({
            // Both stores refuse a repeated library module ID, so the bound persona's embedded `B` is the duplicate to drop.
            "root":{"modules":[module("B", "ns.b"),module("A", "ns.a"),module("C", "ns.c"),
                {"id":"D","trigger":[{"type":"start","effect":[{"type":"v2StopTrigger"}]}]}],
                "enabledModules":["A","ns.b"],"moduleIntergration":"D","personas":[selected,bound],"selectedPersona":0,
                "templateDefaultVariables":"moduleDefault=ROOT"},
            "preset":{"moduleIntergration":" ns.c ","templateDefaultVariables":"moduleDefault=PRESET","regex":[rule("P")]},
            "character":{"firstMessage":"CHAIN","modules":["A"],"globalLore":[],"customscript":[rule("H")]},
            "conversation":{"modules":["ns.b"],"bindedPersona":"bound","localLore":[]}
        });
        let (_directory, mut store, mut intent) = stored(&lore_database(&case));
        intent.host = Some(lore_host().with_regex_excluded(excluded));
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        assert_eq!(snapshot.root["moduleIntergration"], "D");
        assert_eq!(snapshot.preset["moduleIntergration"], " ns.c ");
        assert_eq!(admitted(&snapshot), Ok(()));
        let attempt = prepare_ollama_owned(&snapshot);
        assert_eq!(attempt.variables.assignments, ["B","A","C"].map(|id| (format!("__internal_ka_module-{id}"), json!("true"))));
        let turn = attempt.result.unwrap().turn();
        assert_eq!(turn.user_name, "Bound user");
        let messages = turn.messages.into_iter().map(|message| message.content).collect::<Vec<_>>().join("\n");
        let chain: Vec<_> = messages.lines().filter(|line| line.starts_with("CHAIN")).collect();
        assert_eq!(chain, vec![if excluded { "CHAIN|H" } else { "CHAIN|P|H|B|A|C" }], "{messages}");
        assert!(messages.contains("MODULE-C sees=true/PRESET."), "{messages}");
        assert!(!messages.contains("POISON"), "{messages}");
        assert_eq!(store.revision().unwrap(), intent.target.expected_revision);
        assert!(crate::native_generation::service::active_generations(&store).unwrap().is_empty());
    }
}

#[test]
fn selected_declarative_start_triggers_use_card_and_module_order_and_permissions() {
    use crate::native_generation::prepare::prepare_ollama_owned;
    let set_order = |value: &str| json!({"type":"setvar","var":"openOrder","value":value,"operator":"="});
    let trigger = |mode: &str, comment: &str, effects: Value| json!({"type":mode,"comment":comment,"conditions":[],"effect":effects});
    let first = trigger("start", "", json!([
        {"type":"v2RunLLM","value":"hi","valueType":"value","outputVar":"llm"},
        set_order("{{getvar::openOrder}}>first"),
        {"type":"v2RunTrigger","target":"card-manual","indent":0},
        {"type":"v2RunTrigger","target":"module-input","indent":0}
    ]));
    let mut second = trigger("start", "", json!([
        set_order("{{getvar::openOrder}}>second"),
        {"type":"v2ModifyChat","index":"0","indexType":"value","value":"Order: {{getvar::openOrder}}",
            "valueType":"value","indent":0}
    ]));
    second["conditions"] = json!([{"type":"var","var":"openOrder","value":"card>first>manual>input","operator":"="}]);
    let case = json!({
        "root":{"enabledModules":["second","first"],"modules":[
            {"id":"first","lowLevelAccess":false,"trigger":[first]},
            {"id":"second","trigger":[second, trigger("input", "module-input", json!([set_order("{{getvar::openOrder}}>input")]))]},
            {"id":"inactive","trigger":[trigger("start", "", json!([set_order("inactive")]))]}
        ]},
        "character":{"lowLevelAccess":true,"triggerscript":[
            trigger("start", "", json!([set_order("card")])),
            trigger("manual", "card-manual", json!([set_order("{{getvar::openOrder}}>manual")]))
        ]}
    });
    let (_directory, mut store, intent) = stored(&database(&case));
    let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
    assert_eq!(admitted(&snapshot), Ok(()));
    let attempt = prepare_ollama_owned(&snapshot);
    let expected = "Order: card>first>manual>input>second";
    let mut rows = snapshot.history.messages.clone();
    rows[0]["data"] = json!(expected);
    assert_eq!(messages_after(&snapshot.history.messages, &attempt.variables), rows);
    assert_eq!(stored_after(&snapshot.history.conversation, &attempt.variables).0,
        json!({"preserve":"value","$openOrder":"card>first>manual>input>second"}));
    let turn = attempt.result.unwrap().turn();
    assert!(turn.messages.iter().any(|row| row.content == expected));
}

#[test]
fn a_module_manual_target_is_screened_with_the_lua_callees_permissions_before_reservation() {
    use crate::native_generation::service::{self, GenerationError};
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    for permitted in [false, true] {
        let case = json!({"root":{"enabledModules":["caller","lua"],"modules":[
            {"id":"caller","trigger":[{"type":"start","effect":[{"type":"v2RunTrigger","target":"generateImage","indent":0}]}]},
            {"id":"lua","lowLevelAccess":permitted,"trigger":[{"type":"start","effect":[
                {"type":"triggerlua","code":"function onStart(id) end"}]}]}
        ]},"character":{"lowLevelAccess":true}});
        let (_directory, mut store, mut intent) = stored(&database(&case));
        intent.host = Some(lore_host());
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        if permitted {
            let refusal = PreparationError::Unsupported("lua-host:generateImage".into());
            assert_eq!(admitted(&snapshot), Err(refusal.clone()));
            assert!(matches!(service::reserve_ollama(&mut store, &intent), Err(GenerationError::Preparation(error)) if error == refusal));
            assert!(service::active_generations(&store).unwrap().is_empty());
        } else {
            assert!(service::reserve_ollama(&mut store, &intent).is_ok());
        }
        assert_eq!(store.revision().unwrap(), intent.target.expected_revision);
    }
}

#[test]
fn selected_unsupported_module_contributions_refuse_before_reservation_and_unselected_records_stay_dormant() {
    use crate::native_generation::{prepare::admit_ollama, service::{self, GenerationError}};
    for (contribution, reason) in [
        (json!({"trigger":[{"type":"start","effect":[{"type":"triggerlua","code":""},{"type":"v2StopTrigger"}]}]}), "modules"),
        (json!({"trigger":[{"type":"start","effect":[{"type":"v2StopTrigger"},{"type":"triggerlua","code":""}]}]}), "modules"),
        (json!({"trigger":[{"type":"input","effect":[
            {"type":"v2SetVar","var":"late","value":"bad","operator":"="},{"type":"triggercode","code":"synthetic"}]}]}), "modules"),
        (json!({"trigger":[unsupported_output_cut()]}), "triggers"),
        (json!({"lowLevelAccess":true,"trigger":[{"type":"start","effect":[
            {"type":"v2SetVar","var":"early","value":"bad","operator":"="},{"type":"v2RunLLM","value":"hi","valueType":"value","model":"unknown","outputVar":"llm"}]}]}), "model"),
        (json!({"trigger":[{"type":"start","effect":[{"type":"triggerlua","code":"listenEdit('editOutput', function(id, value) setChatRole(id, 0, 'user') return value end)"}]}]}),
            "lua-output"),
        (json!({"trigger":[{"type":"output","effect":[{"type":"triggerlua","code":"function onOutput(id) setFullChat(id, {}) end"}]}]}),
            "lua-output"),
        (json!({"trigger":[{"type":"start","effect":[{"type":"triggerlua","code":"listenEdit('edit' .. 'Output', function(id, value) return value end)"}]}]}),
            "lua-edit-request"),
        (json!({"trigger":[{"type":"output","effect":[{"type":"triggerlua","code":"_G['onOutput'] = function(id) end"}]}]}),
            "lua-host:_G"),
        (json!({"lowLevelAccess":true,"trigger":[{"type":"start","effect":[
            {"type":"triggerlua","code":"onStart = async(function(id) LLM(id, {{role='user',content='hi'}}) end)"}]}]}), "lua-host:LLMMain"),
        // `mcp.startsWith` throws on a truthy URL that is not text.
        (json!({"mcp":{"url":5}}), "modules"),
    ] {
        for selected in [false, true] {
            let mut module = contribution.clone();
            module["id"] = json!("selected");
            let case = json!({"root":{"modules":[module],"enabledModules":if selected {json!(["selected"])}else{json!([])}},
                "preset":{"moduleIntergration":""}});
            let (_directory, mut store, mut intent) = stored(&lore_database(&case));
            intent.host = Some(lore_host());
            let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
            if selected {
                let refused = PreparationError::Unsupported(reason.into());
                assert_eq!(admitted(&snapshot), Err(refused.clone()), "{contribution}");
                assert!(matches!(service::reserve_ollama(&mut store, &intent), Err(GenerationError::Preparation(error)) if error == refused),
                    "{contribution}");
            } else {
                assert!(admit_ollama(&snapshot).is_ok(), "{contribution}");
                assert!(service::reserve_ollama(&mut store, &intent).is_ok());
            }
            assert_eq!(store.revision().unwrap(), intent.target.expected_revision);
            if selected { assert!(service::active_generations(&store).unwrap().is_empty()); }
        }
    }
    for module in [
        json!({"id":"selected","assets":[["synthetic","asset","bin"]]}),
        json!({"id":"selected","trigger":[],"assets":[],"customModuleToggle":false,"mcp":{}}),
        json!({"id":"selected","trigger":null,"assets":null,"customModuleToggle":null,"mcp":null}),
        // A send reads module toggles only for `promptInfo`.
        json!({"id":"selected","customModuleToggle":"synthetic-toggle"}),
    ] {
        let (_directory, mut store, mut intent) = stored(&lore_database(&json!({
            "root":{"modules":[module],"enabledModules":["selected"]},"preset":{"moduleIntergration":""}
        })));
        intent.host = Some(lore_host());
        assert!(admit_ollama(&store.generation_preparation_snapshot(&intent).unwrap()).is_ok());
    }
    for malformed in [json!({"regex":7}), json!({"lorebook":7})] {
        let mut module = malformed.clone();
        module["id"] = json!("selected");
        let (_directory, mut store, mut intent) = stored(&lore_database(&json!({
            "root":{"modules":[module],"enabledModules":["selected"]},"preset":{"moduleIntergration":""}
        })));
        intent.host = Some(lore_host());
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        assert!(admit_ollama(&snapshot).is_ok(), "{malformed}");
        assert!(service::reserve_ollama(&mut store, &intent).is_ok(), "{malformed}");
        assert_eq!(store.revision().unwrap(), intent.target.expected_revision);
    }
    let (_directory, mut store, mut intent) = stored(&lore_database(&json!({
        "root":{"modules":[{"id":"selected","lorebook":lore_entry("single", "@@keep_activate_after_match\nSINGLE_MODULE_ENTRY")}],
            "enabledModules":["selected"]},"preset":{"moduleIntergration":""}
    })));
    intent.host = Some(lore_host());
    let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
    let attempt = crate::native_generation::prepare::prepare_ollama_owned(&snapshot);
    assert!(attempt.variables.assignments.is_empty());
    assert!(!attempt.result.unwrap().turn().messages.iter().any(|message| message.content.contains("SINGLE_MODULE_ENTRY")));
    let (_directory, mut store, mut intent) = stored(&lore_database(&json!({
        "root":{"modules":[{"id":"selected","regex":7}],"enabledModules":["selected"]},
        "preset":{"moduleIntergration":""},"character":{"customscript":[{"type":"editprocess","in":"First question\\.","out":"CHARACTER_ONLY"}]}
    })));
    intent.host = Some(lore_host().with_regex_excluded(true));
    let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
    assert!(admit_ollama(&snapshot).is_ok());
    let messages = prepare_ollama(&snapshot).unwrap().messages.into_iter().map(|message| message.content).collect::<Vec<_>>().join("\n");
    assert!(messages.contains("CHARACTER_ONLY"), "{messages}");
}

#[test]
fn selected_tools_require_a_supported_delivery_mode() {
    use crate::native_generation::service::{self, GenerationError};
    for (model, format, streaming, escape, supported) in [
        ("gpt-5.5", 0, false, false, true),
        ("gpt-5.5", 0, true, false, true),
        ("gpt-5.5", 0, true, true, true),
        ("gpt-5.5-response-api", 0, false, false, true),
        ("gpt-5.5-response-api", 0, true, false, true),
        ("claude-sonnet-4-6", 0, false, false, true),
        ("claude-sonnet-4-6", 0, true, false, false),
        ("gemini-flash-latest", 0, false, false, true),
        ("gemini-flash-latest", 0, true, false, true),
        ("gemini-2.5-flash-image", 0, true, false, true),
        ("mistral-small-latest", 0, false, false, false),
        ("ollama-cloud", 0, false, false, true),
        ("ollama-cloud", 0, true, false, true),
        ("ollama-cloud", 18, false, false, true),
        ("ollama-cloud", 18, true, false, true),
        ("ollama-cloud", 2, false, false, true),
        ("ollama-cloud", 2, true, false, false),
        ("ollama-cloud", 15, false, false, false),
    ] {
        // A multiple-choice conflict depends on the tools actually listed after reservation.
        let card = database(&json!({
            "root":{"modules":[{"id":"tool","mcp":{"url":"internal:dice"}}],"enabledModules":["tool"],
                "useStreaming":streaming,"genTime":2,"ollamaRequestFormat":format,"ollamaCloudModel":"synthetic-cloud",
                "ollamaApiKey":"synthetic-cloud-key","openAIKey":"synthetic-openai-key","mistralKey":"synthetic-mistral-key",
                "claudeAPIKey":"synthetic-claude-key","google":{"accessToken":"synthetic-gemini-key","projectId":""}},
            "preset":{"aiModel":model},"character":{"escapeOutput":escape}
        }));
        let (_directory, mut store, intent) = stored(&card);
        let case = format!("{model} format={format} streaming={streaming} escape={escape}");
        let refusal = PreparationError::Unsupported("tools.loop".into());
        assert!(matches!(store.generation_preview_snapshot(&intent, true), Err(GenerationError::Preparation(error)) if error == refusal),
            "preview must decline: {case}");
        let reserved = service::reserve_ollama(&mut store, &intent);
        if supported {
            assert!(reserved.is_ok(), "send: {case} {reserved:?}");
        } else {
            assert!(matches!(reserved, Err(GenerationError::Preparation(error)) if error == refusal), "{case}");
            assert!(service::active_generations(&store).unwrap().is_empty(), "{case}");
        }
        assert_eq!(store.revision().unwrap(), intent.target.expected_revision, "{case}");
    }

    // Only the buffered Claude fallback needs implicit RisuAccess when no tool is selected.
    for (streaming, listed) in [(false, false), (true, false), (true, true)] {
        let mut card = database(&json!({
            "root":{"useStreaming":streaming,"openAIKey":"synthetic-openai-key","claudeAPIKey":"synthetic-claude-key"},
            "preset":{"aiModel":"gpt-5.5","fallbackModels":{"model":["","claude-sonnet-4-6"]}}
        }));
        if listed {
            card["modules"] = json!([{"id":"tool","mcp":{"url":"internal:dice"}}]);
            card["enabledModules"] = json!(["tool"]);
        }
        let (_directory, mut store, mut intent) = stored(&card);
        let mut host = lore_host();
        host.page_calls = true;
        intent.host = Some(host);
        let reserved = store.generation_reserve_ollama(&intent, None);
        if listed {
            assert!(matches!(reserved, Err(GenerationError::Preparation(PreparationError::Unsupported(name))) if name == "tools.loop"),
                "streamed Claude fallback must decline selected tools");
            assert!(service::active_generations(&store).unwrap().is_empty());
        } else {
            let (_, _, _, page_calls, ..) = reserved.unwrap();
            assert_eq!(page_calls, !streaming, "implicit RisuAccess for Claude fallback, streaming={streaming}");
        }
    }
}

#[test]
fn graphmem_admission_by_embedding_model() {
    let card = database(&json!({
        "root":{"modules":[{"id":"graph","mcp":{"url":"internal:graphmem"}}],"enabledModules":["graph"],"useStreaming":false,
            "ollamaRequestFormat":0,"ollamaCloudModel":"synthetic-cloud","ollamaApiKey":"synthetic-cloud-key"},
        "preset":{"aiModel":"ollama-cloud","moduleIntergration":""}
    }));
    let (_directory, mut store, intent) = stored(&card);
    let mut snapshot = store.generation_preparation_snapshot(&intent).unwrap();
    let refused = Err(PreparationError::Unsupported("tools.graphmem".into()));
    for page in [false, true] {
        let mut host = lore_host();
        host.page_calls = page;
        snapshot.host = Some(host);
        for model in ["ada", "openai3small", "openai3large", "custom", "voyageContext3", "voyageContext4"] {
            snapshot.root["hypaModel"] = json!(model);
            assert_eq!(admitted(&snapshot), Ok(()), "{model} page={page}");
        }
        for model in [None, Some(""), Some("MiniLM"), Some("MiniLMGPU"), Some("nomic"), Some("nomicGPU"),
            Some("bgeSmallEn"), Some("bgeSmallEnGPU"), Some("bgem3"), Some("bgem3GPU"), Some("multiMiniLM"),
            Some("multiMiniLMGPU"), Some("bgeM3Ko"), Some("bgeM3KoGPU")] {
            snapshot.root["hypaModel"] = json!(model);
            assert_eq!(admitted(&snapshot), if page { Ok(()) } else { refused.clone() }, "{model:?} page={page}");
        }
        snapshot.root["hypaModel"] = json!("unsupported");
        assert_eq!(admitted(&snapshot), refused, "unsupported model page={page}");
    }
}

#[test]
fn each_selected_tool_entry_kind_refuses_under_its_name_before_reservation() {
    use crate::native_generation::{cbs::PluginCapture, prepare::{admit_ollama, prepare_ollama_owned}, service::{self, GenerationError}};
    let report = |id: &str| Some(PluginCapture { settled: true, mcp_ids: vec![id.into()], ..Default::default() });
    for (url, plugins, refusal) in [
        (json!("https://mcp.example.invalid/mcp"), None, Some("tools.loop")),
        (json!("stdio:{\"url\":\"http://127.0.0.1:9/mcp\"}"), None, Some("tools.loop")),
        (json!("stdio:{\"command\":\"node\",\"args\":[\"server.js\"]}"), None, Some(if cfg!(mobile) { "tools.stdio" } else { "tools.loop" })),
        (json!("stdio:not json"), None, Some(if cfg!(mobile) { "tools.stdio" } else { "tools.loop" })),
        (json!("plugin:synthetic"), report("plugin:synthetic"), Some("tools.plugin")),
        (json!("plugin:synthetic"), None, Some("tools.plugin")),
        (json!("internal:fs"), None, Some("tools.fs")),
        (json!("internal:risuai"), None, Some("tools.risuai")),
        (json!("internal:aiaccess"), None, Some("tools.aiaccess")),
        (json!("internal:googlesearch"), None, Some("tools.loop")),
        (json!("internal:graphmem"), None, Some("tools.graphmem")),
        (json!("internal:dice"), None, Some("tools.loop")),
        (json!("internal:synthetic"), None, Some("tools.internal")),
        // Entries `initializeMCPs` skips without an effect.
        (json!("plugin:synthetic"), report("plugin:other"), None),
        (json!("synthetic"), None, None),
        (json!("stdio:{\"url\":\"ws://mcp.example.invalid\"}"), None, None),
        (json!(""), None, None),
    ] {
        let (_directory, mut store, mut intent) = stored(&lore_database(&json!({
            "root":{"modules":[{"id":"tool","mcp":{"url":url}}],"enabledModules":["tool"]},"preset":{"moduleIntergration":""}
        })));
        let mut host = lore_host();
        host.plugins = plugins;
        intent.host = Some(host);
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        if let Some(name) = refusal {
            let refused = PreparationError::Unsupported(name.into());
            assert_eq!(admitted(&snapshot), Err(refused.clone()), "{url}");
            assert_eq!(prepare_ollama_owned(&snapshot).result.map(|_| ()), Err(refused.clone()), "{url}");
            assert!(matches!(service::reserve_ollama(&mut store, &intent), Err(GenerationError::Preparation(error)) if error == refused),
                "{url}");
            assert!(service::active_generations(&store).unwrap().is_empty(), "{url}");
        } else {
            assert!(admit_ollama(&snapshot).is_ok(), "{url}");
            assert!(service::reserve_ollama(&mut store, &intent).is_ok(), "{url}");
        }
        assert_eq!(store.revision().unwrap(), intent.target.expected_revision, "{url}");
    }
}


#[test]
fn author_note_presets_feed_prompt_cbs_and_trigger_reads_without_changing_the_snapshot() {
    use crate::native_generation::prepare::prepare_ollama_owned;
    let link = json!({"id":"p","fingerprint":"2:cb31c4b8"});
    let preset = |text: &str| json!({"id":"p","name":"Synthetic preset","text":text});
    let copy = "\u{1f600}";
    for (id, note, link, presets, expected) in [
        ("valid", copy, link.clone(), json!([preset(copy)]), copy),
        ("changed", copy, link.clone(), json!([preset("Current note.")]), "Current note."),
        ("deleted", copy, link.clone(), json!([]), ""),
        ("manual", "Manual note.", link.clone(), json!([preset("Current note.")]), "Manual note."),
        ("detached-invalid-list", "Manual note.", link.clone(), json!({}), "Manual note."),
        ("broken-link", copy, json!({"id":"p","fingerprint":7}), json!([preset("Current note.")]), copy),
        ("collision", "macallums", json!({"id":"p","fingerprint":"9:e20e47d2"}), json!([preset("Collision linked.")]), "Collision linked."),
        ("broken-preset", copy, link.clone(), json!([{"id":"p","text":"Invalid"}]), ""),
        ("duplicate", copy, link.clone(), json!([{"id":"p","text":"Invalid"},preset("First valid."),preset("Later.")]), "First valid."),
    ] {
        let case = json!({"root":{"authorNotePresets":presets},"conversation":{"note":note,"authorNotePreset":link},
            "preset":{"mainPrompt":"CBS [{{authornote}}]","promptTemplate":[
                {"type":"plain","type2":"main","text":"CBS [{{authornote}}]","role":"system"},
                {"type":"chat","rangeStart":0,"rangeEnd":"end"},{"type":"authornote"}]},
            "character":{"triggerscript":[{"comment":"","type":"start","conditions":[],"effect":[
                {"type":"v2GetAuthorNote","outputVar":"read","indent":0}]}]}});
        let (_directory, mut store, intent) = stored(&database(&case));
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        let raw = snapshot.history.conversation.clone();
        let attempt = prepare_ollama_owned(&snapshot);
        let turn = attempt.result.unwrap().turn();
        assert_eq!(attempt.variables.assignments, [("read".into(), json!(expected))], "{id}");
        assert!(turn.messages.iter().any(|message| message.content == format!("CBS [{expected}]")), "{id}: {:?}", turn.messages);
        assert_eq!(turn.messages.iter().any(|message| message.content == expected), !expected.is_empty(), "{id}: {:?}", turn.messages);
        assert_eq!(snapshot.history.conversation, raw, "{id}");
        assert_eq!(store.read_conversation("character", "conversation", None).unwrap().unwrap().value["note"], note, "{id}");
        assert!(attempt.variables.note.is_none(), "{id}");
    }
}

#[test]
fn author_note_trigger_assignments_reevaluate_links_for_each_getter_and_cbs_read() {
    use crate::native_generation::prepare::prepare_ollama_owned;
    let mut effects = Vec::new();
    for (index, value) in [None, Some("\u{1f600}"), Some("Manual note."), Some("\u{1f600}")].into_iter().enumerate() {
        if let Some(value) = value { effects.push(json!({"type":"v2SetAuthorNote","valueType":"value","value":value,"indent":0})); }
        effects.push(json!({"type":"v2GetAuthorNote","outputVar":format!("read{index}"),"indent":0}));
        effects.push(json!({"type":"v2SetVar","operator":"=","var":format!("cbs{index}"),"valueType":"value","value":"{{authornote}}","indent":0}));
    }
    let case = json!({"root":{"authorNotePresets":[{"id":"p","name":"Synthetic preset","text":"Current note."}]},
        "conversation":{"note":"\u{1f600}","authorNotePreset":{"id":"p","fingerprint":"2:cb31c4b8"}},
        "character":{"triggerscript":[{"comment":"","type":"start","conditions":[],"effect":effects}]}});
    let (_directory, mut store, intent) = stored(&database(&case));
    let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
    let attempt = prepare_ollama_owned(&snapshot);
    attempt.result.unwrap();
    let expected: Vec<_> = ["Current note.","Current note.","Manual note.","Current note."].into_iter().enumerate()
        .flat_map(|(index, value)| [(format!("read{index}"), json!(value)),(format!("cbs{index}"), json!(value))]).collect();
    assert_eq!(attempt.variables.assignments, expected);
    let planned = attempt.variables.note.unwrap();
    assert_eq!((planned.value, planned.original), (json!("\u{1f600}"), Some(json!("\u{1f600}"))));
}


#[test]
fn deleted_author_note_presets_keep_distinct_prompt_and_cbs_defaults() {
    let case = json!({"root":{"authorNotePresets":[]},
        "conversation":{"note":"\u{1f600}","authorNotePreset":{"id":"deleted","fingerprint":"2:cb31c4b8"}},
        "preset":{"mainPrompt":"CBS [{{authornote}}]","promptTemplate":[
            {"type":"plain","type2":"main","text":"CBS [{{authornote}}]","role":"system"},
            {"type":"chat","rangeStart":0,"rangeEnd":"end"},
            {"type":"authornote","defaultText":""},{"type":"authornote","defaultText":"CBS default."}]}});
    let (_directory, mut store, intent) = stored(&database(&case));
    let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
    let prepared = serde_json::to_value(prepare_ollama(&snapshot).unwrap()).unwrap();
    let messages = prepared["messages"].as_array().unwrap();
    assert!(messages.iter().any(|message| message["content"] == "CBS [CBS default.]"), "{prepared}");
    assert!(!messages.iter().any(|message| message["content"] == "CBS default." || message["content"] == "\u{1f600}"), "{prepared}");
}


#[test]
fn malformed_author_note_preset_lists_are_read_as_deleted() {
    use crate::native_generation::prepare::prepare_ollama_owned;
    for presets in [json!({}), json!(false), json!("invalid")] {
        let (_directory, mut store, intent) = stored(&database(&json!({"root":{"authorNotePresets":presets},
            "conversation":{"note":"\u{1f600}","authorNotePreset":{"id":"p","fingerprint":"2:cb31c4b8"}}})));
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        let attempt = prepare_ollama_owned(&snapshot);
        let prepared = attempt.result.unwrap().turn();
        assert!(!prepared.messages.iter().any(|message| message.content.contains('\u{1f600}')));
        assert!(attempt.variables.assignments.is_empty() && attempt.variables.note.is_none());
    }
}

fn probe_assets(name: &str, count: usize) -> Value {
    (0..count).map(|index| json!([format!("{name}_{index:06}"), format!("assets/{index:064x}.png"), "png"])).collect()
}

// Throwaway probe. Never merged.
#[test]
fn bounds_probe_send_assets() {
    let run = |character: usize, emotions: usize, module: usize, text: &str| {
        let mut data = database(&json!({"preset": {"mainPrompt": text}}));
        data["characters"][0]["additionalAssets"] = probe_assets("asset", character);
        data["characters"][0]["emotionImages"] = probe_assets("emotion", emotions);
        data["modules"] = json!([{"id": "probe", "name": "Probe", "description": "", "namespace": "probe", "assets": probe_assets("module", module)}]);
        data["enabledModules"] = json!(["probe"]);
        let (_directory, mut store, intent) = stored(&data);
        let started = std::time::Instant::now();
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        let read = started.elapsed();
        let result = prepare_ollama_with(&snapshot, &Draws::Fresh).result.map(|_| ()).map_err(|error| format!("{error:?}"));
        (result, read, started.elapsed())
    };
    for text in ["Main {{char}}", "{{moduleassetlist::probe}}"] {
        for (character, emotions, module) in [(5_000, 0, 0), (50_000, 0, 0), (100_000, 0, 0), (200_000, 0, 0), (400_000, 0, 0), (0, 100_000, 0), (0, 0, 100_000), (0, 0, 400_000)] {
            println!("BOUNDS send {text} {character} {emotions} {module}: {:?}", run(character, emotions, module, text));
        }
    }
}
