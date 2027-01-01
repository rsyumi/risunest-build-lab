use super::*;
use crate::persistent_store::generation::preparation_tests::stored;
use crate::render_display_cbs::{history::opened, read_display_records, DisplayTarget};
use risunest_ir::chat::MessageRole;
use risunest_ir::json::parse_json;
use risunest_ir::rng::Tape;
use risunest_ir::stage::{LuaMode, LuaReply, LuaTrigger, MessageEdit, PluginHookKind};
use serde_json::{json, Value as Json};
use sha2::{Digest, Sha256};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

const CASES: &[u8] = include_bytes!("../../tests/fixtures/rust-core/render/display-regex.cases.json");
const EXPECTED: &[u8] = include_bytes!("../../tests/fixtures/rust-core/render/display-regex.expected.json");

const TARGET: DisplayTarget<'static> = DisplayTarget { character_id: "character", conversation_id: "conversation", preset_id: Some("preset-a") };

fn budget() -> Budget {
    Budget::new(risunest_ir::Limits {
        max_owned_bytes: 1 << 28, max_json_bytes: 1 << 24, max_text_units: 1 << 22, max_values: 1 << 20, max_depth: 128, max_work: 1 << 28,
    }, Arc::new(AtomicBool::new(false))).unwrap()
}

// The CBS engine recurses deeply in debug builds.
pub(crate) fn on_stack(test: impl FnOnce() + Send + 'static) {
    let handle = std::thread::Builder::new().stack_size(8 << 20).spawn(test).unwrap();
    if let Err(panic) = handle.join() { std::panic::resume_unwind(panic) }
}

fn string(text: &Text) -> String { String::from_utf16_lossy(&text.units().collect::<Vec<_>>()) }

pub(crate) fn cases() -> Json { serde_json::from_slice(CASES).unwrap() }

pub(crate) fn expected() -> Json { serde_json::from_slice(EXPECTED).unwrap() }

// `{...base, ...fields}`: each base key in its place, then the new keys.
fn merged(base: &Json, fields: Option<&Json>) -> Json {
    let mut out = base.clone();
    if let (Some(object), Some(Json::Object(fields))) = (out.as_object_mut(), fields) {
        for (key, value) in fields { object.insert(key.clone(), value.clone()); }
    }
    out
}

// The stored database of a case, as `databaseFor` in the oracle builds it: the case's text in place of its row's or of
// the selected greeting's, and nothing for a transient reply, which is not stored.
pub(crate) fn database(file: &Json, case: &Json) -> Json {
    let base = &file["base"];
    let mut conversation = merged(&base["conversation"], case.get("conversation"));
    let mut messages = case.get("messages").unwrap_or(&base["messages"]).clone();
    let mut character = merged(&base["character"], case.get("character"));
    let text = case["text"].clone();
    if case.get("transient").is_none() {
        match (usize::try_from(case["index"].as_i64().unwrap()).ok(), conversation.get("fmIndex").and_then(Json::as_i64).unwrap_or(-1)) {
            (Some(index), _) => messages[index]["data"] = text,
            (None, -1) => character["firstMessage"] = text,
            (None, greeting) => character["alternateGreetings"][usize::try_from(greeting).unwrap()] = text,
        }
    }
    conversation["message"] = messages;
    character["chats"] = json!([conversation]);
    let mut root = merged(&base["root"], case.get("root"));
    root["botPresets"] = json!([merged(&base["preset"], case.get("preset"))]);
    root["characters"] = json!([character]);
    root
}

// The device state of a case: its startup exclusions, its display recovery mark and its plugin hooks.
pub(crate) fn scripts_host(case: &Json) -> DisplayScriptHost {
    DisplayScriptHost {
        regex_excluded: case.get("startupExclusions").and_then(Json::as_array).is_some_and(|list| list.iter().any(|name| name == "regex")),
        display_recovery: case.get("recovery").and_then(Json::as_bool).unwrap_or(false),
        plugin_edit_display: case.get("plugins").and_then(Json::as_u64).map_or(0, |count| count as usize),
    }
}

// The host TS sampled for the first bounded case; a complete projection records none.
fn base_host() -> DisplayHost {
    let expected = expected();
    let first = expected["cases"].as_array().unwrap().iter().find(|case| case["result"]["kind"] == "bounded").unwrap();
    serde_json::from_value(first["result"]["host"].clone()).unwrap()
}

// One case against what TS recorded; each difference as a line.
fn replay(file: &Json, case: &Json, expected: &Json, base: &DisplayHost, on_demand: bool) -> Vec<String> {
    let budget = budget();
    let (_directory, store, _) = stored(&database(file, case));
    let records = if on_demand { opened(store, &TARGET, &budget) } else { read_display_records(&store, &TARGET, None, &budget) };
    let records = match records {
        Ok(records) => records,
        Err(error) => return vec![format!("read: {error:?}")],
    };
    let host: DisplayHost = expected.get("host").map_or_else(|| base.clone(), |host| serde_json::from_value(host.clone()).unwrap());
    let random = case.get("random").and_then(Json::as_array).map_or_else(Vec::new, |values| values.iter().map(|value| value.as_f64().unwrap()).collect());
    if expected["kind"] == "complete" {
        return replay_live(file, case, expected, records, &host, Tape::new(random), &budget)
            .err().into_iter().collect();
    }
    let mut scripts = match DisplayScripts::new(&records, &host, &scripts_host(case), Tape::new(random), &budget) {
        Ok(scripts) => scripts,
        Err(error) => return vec![format!("scripts: {error:?}")],
    };
    let mut found = Vec::new();
    if json!(scripts.live_dependencies()) != expected["dependencies"] {
        found.push(format!("dependencies {:?} != {}", scripts.live_dependencies(), expected["dependencies"]));
    }
    let index = case["index"].as_i64().unwrap();
    let message = case.get("transient").map(|transient| {
        let mut message = transient.clone();
        message["data"] = case["text"].clone();
        parse_json(&message.to_string(), &budget).unwrap()
    });
    let row = match (&message, usize::try_from(index)) {
        (Some(message), _) => DisplayScriptRow::Transient(message),
        (None, Ok(index)) => DisplayScriptRow::Stored(index),
        (None, Err(_)) => DisplayScriptRow::Greeting,
    };
    let text = Text::from_str(case["text"].as_str().unwrap(), &budget).unwrap();
    let result = scripts.run(row, &text, &budget);
    if expected["projection"]["chatID"].as_i64() != Some(index) { found.push(format!("chatID {} != {index}", expected["projection"]["chatID"])); }
    let output = match result {
        Ok(output) => output,
        Err(error) => { found.push(format!("{error:?}")); return found; }
    };
    let main = string(&output.text);
    if expected["main"].as_str() != Some(main.as_str()) { found.push(format!("main {main:?} != {}", expected["main"])); }
    // `recordScriptEmotion` keeps the last five entries of the character.
    let emotions: Vec<[String; 2]> = output.emotions.iter().map(|(name, image)| [string(name), string(image)]).collect();
    let kept = &emotions[emotions.len().saturating_sub(5)..];
    if json!(kept) != expected["emotions"] { found.push(format!("emotions {kept:?} != {}", expected["emotions"])); }
    // The history of the pass reads the reply row as it came, whatever `@@inject` matched. TS writes the rule input to
    // the row of the forked context's character (`injected`), which no read of the pass makes.
    if message.is_some() && expected["transient"] != case["text"] { found.push(format!("TS changed the reply row to {}", expected["transient"])); }
    let draws = scripts.cbs().rng().consumed();
    if expected["draws"].as_u64() != u64::try_from(draws).ok() { found.push(format!("draws {draws} != {}", expected["draws"])); }
    found
}

#[derive(Clone)]
struct SharedTape(Arc<Mutex<Tape>>);

impl Rng for SharedTape {
    fn random(&mut self) -> Result<f64, risunest_ir::Error> { self.0.lock().unwrap().random() }
}

fn lua_effects(lua: &Json, budget: &Budget) -> Vec<Effect> {
    let mut effects = Vec::new();
    if let Some(write) = lua.get("setChat") {
        effects.push(Effect::Message(MessageEdit::SetData {
            index: write[0].as_f64().unwrap(), data: parse_json(&write[1].to_string(), budget).unwrap(),
        }));
    }
    if let Some(data) = lua.get("append") {
        effects.push(Effect::Message(MessageEdit::Append { role: MessageRole::Char, data: parse_json(&data.to_string(), budget).unwrap(),
            chat_id: Text::from_str("added", budget).unwrap() }));
    }
    if let Some(write) = lua.get("setVar") {
        effects.push(Effect::ChatVariable {
            name: Text::from_str(write[0].as_str().unwrap(), budget).unwrap(), value: parse_json(&write[1].to_string(), budget).unwrap(),
        });
    }
    effects
}

// Check requests against the actual input seen by each callback. Only its reply and Lua writes come from the tape.
fn replay_live(file: &Json, case: &Json, expected: &Json, records: DisplayRecords, host: &DisplayHost, tape: Tape, budget: &Budget)
    -> Result<(), String> {
    let id = case["id"].as_str().unwrap();
    let previous_id = case["previousTriggerId"].as_str().map(|id| Text::from_str(id, budget).unwrap());
    let mut scripts = LiveDisplayScripts::new(records, host, &scripts_host(case), previous_id, SharedTape(Arc::new(Mutex::new(tape))), budget)
        .map_err(|error| format!("scripts: {error:?}"))?;
    assert_eq!(json!(scripts.live_dependencies()), expected["dependencies"], "{id}");
    let index = case["index"].as_i64().unwrap();
    let row = usize::try_from(index).map_or(DisplayScriptRow::Greeting, DisplayScriptRow::Stored);
    let text = Text::from_str(case["text"].as_str().unwrap(), budget).unwrap();
    let chat = &database(file, case)["characters"][0]["chats"][0];
    let mut published = parse_json(&chat.to_string(), budget).unwrap();
    let mut emotions = Vec::new();
    let runs = expected["runs"].as_array().unwrap();
    assert_eq!(runs.len(), if case["repeat"] == true { 2 } else { 1 }, "{id}");
    for run in runs {
        let mut calls = run["calls"].as_array().unwrap().iter();
        let mut plugin = 0;
        let mut step = scripts.start(row, &text, budget);
        let output = loop {
            let request = match step {
                Ok(Step::Done(output)) => break Some(output),
                Err(StageError::Host(message)) if run.get("error").is_some() => {
                    assert_eq!(String::from_utf16_lossy(&message), run["error"], "{id}");
                    break None;
                }
                Ok(Step::NeedsHost(request)) => request,
                Err(error) => return Err(format!("live pass: {error:?}")),
            };
            let call = calls.next().ok_or_else(|| format!("unexpected host request {request:?}"))?;
            let value = || Value::Text(Text::from_str(call["reply"].as_str().unwrap(), budget).unwrap());
            let (kind, at, data, reply) = match request {
                HostRequest::Lua { trigger: LuaTrigger::Edit { index: Some(index) }, mode: LuaMode::Script(ScriptMode::EditDisplay),
                    payload: Value::Text(data), .. } => ("lua", index, data,
                    HostReply::Lua(LuaReply { value: value(), effects: lua_effects(&case["lua"], budget), stop_sending: false })),
                HostRequest::PluginHook { kind: PluginHookKind::Script(ScriptMode::EditDisplay), payload: Value::Text(data) } => {
                    plugin += 1;
                    let reply = match call["error"].as_str() {
                        Some(error) => HostReply::Failed { message: Text::from_str(error, budget).unwrap() },
                        None => HostReply::Value(value()),
                    };
                    ("plugin", plugin - 1, data, reply)
                }
                other => return Err(format!("unexpected host request {other:?}")),
            };
            assert_eq!((kind, at, string(&data)), (call["kind"].as_str().unwrap(), call["index"].as_i64().unwrap(),
                call["data"].as_str().unwrap().to_owned()), "{id}");
            if let HostReply::Lua(lua) = &reply {
                for effect in &lua.effects { apply_conversation_effect(&mut published, effect, budget).unwrap(); }
            }
            step = scripts.resume(reply, budget);
        };
        assert_eq!(calls.len(), 0, "{id}");
        if let Some(output) = output {
            assert_eq!(string(&output.text), run["data"], "{id}");
            assert_eq!(json!(!output.emotions.is_empty()), run["emoChanged"], "{id}");
            emotions.extend(output.emotions.iter().map(|(name, image)| [string(name), string(image)]));
            for effect in &output.effects { apply_conversation_effect(&mut published, effect, budget).unwrap(); }
        }
        assert_eq!(json!(&emotions[emotions.len().saturating_sub(5)..]), run["emotions"], "{id}");
        let json = risunest_ir::json::stringify(&published, budget).unwrap().unwrap();
        let current: Json = serde_json::from_str(&string(&json)).unwrap();
        let messages: Vec<_> = current["message"].as_array().unwrap().iter().map(|row| &row["data"]).collect();
        assert_eq!(json!(messages), run["messages"], "{id}");
        assert_eq!(current["scriptstate"]["$mood"], run["mood"], "{id}");
        assert_eq!(case["previousTriggerId"], run["triggerId"], "{id}");
    }
    let draws = scripts.cbs().rng().0.lock().unwrap().consumed();
    assert_eq!(json!(draws), expected["draws"], "{id}");
    Ok(())
}

/// The same stored records drive the bounded, detached and live passes as the real processScriptFull oracle.
#[test]
fn display_regex_replays_the_typescript_display() {
    on_stack(|| {
        let expected = expected();
        assert_eq!(expected["fixtureSha256"].as_str(), Some(hex::encode(Sha256::digest(CASES)).as_str()), "the expected file is stale");
        let file = cases();
        let base = base_host();
        let (cases, results) = (file["cases"].as_array().unwrap(), expected["cases"].as_array().unwrap());
        assert_eq!(cases.len(), results.len());
        let (mut bounded, mut transient, mut live, mut mismatches) = (0, 0, 0, Vec::new());
        for (case, result) in cases.iter().zip(results) {
            assert_eq!(case["id"], result["id"]);
            let result = &result["result"];
            match (result["kind"].as_str(), case.get("transient")) {
                (Some("complete"), _) => live += 1,
                (_, Some(_)) => transient += 1,
                _ => bounded += 1,
            }
            // A listener that runs here writes variables only, so no tape adds a message to a history Rust reads.
            let on_demand = if case["lua"].get("append").is_some() { &[false][..] } else { &[false, true] };
            for &on_demand in on_demand {
                mismatches.extend(replay(&file, case, result, &base, on_demand).into_iter()
                    .map(|line| format!("{} on demand {on_demand}: {line}", case["id"])));
            }
        }
        assert!(mismatches.is_empty(), "{} of {} cases differ:\n{}", mismatches.len(), cases.len(), mismatches.join("\n"));
        assert_eq!((bounded, transient, live), (84, 29, 29));
    });
}

fn single(case: Json) -> (tempfile::TempDir, DisplayRecords) {
    let budget = budget();
    let (directory, store, _) = stored(&database(&cases(), &case));
    (directory, read_display_records(&store, &TARGET, None, &budget).unwrap())
}

const PLAIN: DisplayScriptHost = DisplayScriptHost { regex_excluded: false, display_recovery: false, plugin_edit_display: 0 };

// Serve the stored row's display request with the selected module listeners on the native Lua thread.
pub(crate) fn stored_module_display(store: &crate::persistent_store::PersistentStore, recovery: bool) -> String {
    use crate::native_script::lua_thread::{LuaJob, LuaThread, LuaThreadConfig};

    let budget = budget();
    let records = read_display_records(store, &TARGET, None, &budget).unwrap();
    let index = records.messages.len() - 1;
    let text = records.messages[index].get(b"data", &budget).unwrap().unwrap().stored_text(&budget).unwrap().unwrap();
    let modules = script_records::selected_modules(&records.input, &budget).unwrap();
    let listeners = risunest_prompt::machine::admit_selected_modules(&modules, &budget).unwrap();
    let host = DisplayScriptHost { display_recovery: recovery, ..PLAIN };
    let rng = SharedTape(Arc::new(Mutex::new(Tape::new(Vec::new()))));
    let mut scripts = LiveDisplayScripts::new(records, &base_host(), &host, None, rng, &budget).unwrap();
    let request = match scripts.start(DisplayScriptRow::Stored(index), &text, &budget).unwrap() {
        Step::Done(output) => return string(&output.text),
        Step::NeedsHost(request @ HostRequest::Lua { mode: LuaMode::Script(ScriptMode::EditDisplay), .. }) => request,
        other => panic!("unexpected display step: {other:?}"),
    };
    let thread = LuaThread::spawn(LuaThreadConfig { limits: Default::default(), deadlines: Default::default(), capacity: 1 }).unwrap();
    let job = LuaJob {
        request, owner: "character".into(), triggers: listeners.lua.as_slice().iter().map(|(code, _)| string(code)).collect(),
        snapshot: Default::default(), processor: None, budget: budget.clone(), request_listener_notice: None,
        record_writes: false, interactions: false, output_waits: false, reread: false, calls: None, stopped: None,
    };
    let reply = thread.submit(job).ok().unwrap().recv().unwrap().unwrap();
    let Step::Done(output) = scripts.resume(reply, &budget).unwrap() else { panic!("unexpected second display callback") };
    string(&output.text)
}

#[test]
fn live_display_calculation_reads_global_variables() {
    on_stack(|| {
        let budget = budget();
        let (_directory, records) = single(json!({"index": 1, "text": "original",
            "root": {"globalChatVariables": {"rate": "40"}},
            "character": {"triggerscript": [{"comment": "", "type": "display", "conditions": [], "effect": [
                {"type": "v2Calculate", "expression": "@rate+2", "expressionType": "value", "outputVar": "total", "indent": 0},
                {"type": "v2SetDisplayState", "value": "total", "valueType": "var", "indent": 0}
            ]}]}}));
        let rng = SharedTape(Arc::new(Mutex::new(Tape::new(Vec::new()))));
        let mut scripts = LiveDisplayScripts::new(records, &base_host(), &PLAIN, None, rng, &budget).unwrap();
        let text = Text::from_str("original", &budget).unwrap();
        let Step::Done(output) = scripts.start(DisplayScriptRow::Stored(1), &text, &budget).unwrap() else {
            panic!("display calculation requested a host call")
        };
        assert_eq!(string(&output.text), "42");
    });
}

/// `dynamicAssets` with `dynamicAssetsEditDisplay` sends the pass's output through the asset embedding matcher, which
/// the pass declines; display recovery runs no script, so it reaches no matcher.
#[test]
fn dynamic_assets_of_the_display_pass_decline() {
    on_stack(|| {
        let budget = budget();
        let (_directory, records) = single(json!({"index": 1, "text": "Hi, traveler.",
            "root": {"dynamicAssets": true, "dynamicAssetsEditDisplay": true},
            "character": {"customscript": [{"comment": "", "in": "traveler", "out": "x", "type": "editdisplay", "ableFlag": false}]}}));
        let text = Text::from_str("Hi, traveler.", &budget).unwrap();
        let mut scripts = DisplayScripts::new(&records, &base_host(), &PLAIN, Tape::new(Vec::new()), &budget).unwrap();
        assert_eq!(scripts.run(DisplayScriptRow::Stored(1), &text, &budget).unwrap_err(), StageError::Unsupported("dynamicAssets".into()));
        let recovery = DisplayScriptHost { display_recovery: true, ..PLAIN };
        let mut scripts = DisplayScripts::new(&records, &base_host(), &recovery, Tape::new(Vec::new()), &budget).unwrap();
        assert_eq!(string(&scripts.run(DisplayScriptRow::Stored(1), &text, &budget).unwrap().text), "Hi, traveler.");
    });
}

#[test]
fn display_greeting_follows_the_normalized_index() {
    on_stack(|| {
        let budget = budget();
        for (selected, expected) in [(None, "0|Hi7"), (Some(-1), "-1|Hi1"), (Some(0), "0|Hi7")] {
            let mut file = cases();
            let conversation = file["base"]["conversation"].as_object_mut().unwrap();
            conversation.remove("fmIndex");
            if let Some(index) = selected { conversation.insert("fmIndex".into(), json!(index)); }
            let database = database(&file, &json!({
                "index": 1, "text": "Hi", "character": {
                    "firstMsgIndex": 0, "firstMessage": "First1", "alternateGreetings": ["Alt7"],
                    "customscript": [{"comment":"","in":"[17]","out":"@@repeat_back end","type":"editdisplay","ableFlag":false}]
                }
            }));
            let (_directory, store, _) = stored(&database);
            let records = read_display_records(&store, &TARGET, None, &budget).unwrap();
            let mut scripts = DisplayScripts::new(&records, &base_host(), &PLAIN, OsEntropy, &budget).unwrap();
            let row = DisplayRow { index: Some(1), role: Some("char"), first_message: false };
            let index = scripts.cbs().run(&Text::from_str("{{firstmsgindex}}", &budget).unwrap(), &row,
                Some(complete_history(&records.messages, &budget).unwrap()), &budget).unwrap();
            let text = Text::from_str("Hi", &budget).unwrap();
            let mut live = LiveDisplayScripts::new(records, &base_host(), &PLAIN, None, OsEntropy, &budget).unwrap();
            let Step::Done(result) = live.start(DisplayScriptRow::Stored(1), &text, &budget).unwrap() else { panic!("host request") };
            assert_eq!(format!("{}|{}", string(&index.text), string(&result.text)), expected, "{selected:?}");
        }
    });
}

/// A transient reply is a row only during its own pass: a stored row rendered after it reads the stored history, and a
/// row past the stored ones is not a stored row.
#[test]
fn a_transient_reply_is_a_row_only_for_its_pass() {
    on_stack(|| {
        let budget = budget();
        let (_directory, records) = single(json!({"index": 1, "text": "Hi, traveler.",
            "character": {"customscript": [{"comment": "", "in": "Mark", "out": "{{lastmessage}}", "type": "editdisplay", "ableFlag": false}]}}));
        let mut scripts = DisplayScripts::new(&records, &base_host(), &PLAIN, Tape::new(Vec::new()), &budget).unwrap();
        let reply = parse_json(r#"{"role":"char","chatId":"live","data":"Mark live"}"#, &budget).unwrap();
        let text = Text::from_str("Mark live", &budget).unwrap();
        assert_eq!(string(&scripts.run(DisplayScriptRow::Transient(&reply), &text, &budget).unwrap().text), "Mark live live");
        let text = Text::from_str("Mark", &budget).unwrap();
        assert_eq!(string(&scripts.run(DisplayScriptRow::Stored(1), &text, &budget).unwrap().text), "Good to hear.");
        assert_eq!(scripts.run(DisplayScriptRow::Stored(5), &text, &budget).unwrap_err(), StageError::Invalid("display-row".into()));

        let (_directory, records) = single(json!({"index": 1, "text": "Hi", "character": {
            "triggerscript": [{"comment":"", "type":"display", "conditions":[
                {"type":"exists", "value":"streaming", "type2":"strict", "depth":1}
            ], "effect":[{"type":"v2SetDisplayState", "value":"pass secret", "valueType":"value", "indent":0}]}],
            "customscript": [{"comment":"", "in":" secret", "out":"@@inject", "type":"editdisplay", "ableFlag":false}]
        }}));
        let mut pass = DisplayPass::new(records, &base_host(), &PLAIN, None, false, &budget).unwrap();
        let message = parse_json(r#"{"role":"char","chatId":"live","data":"streaming reply"}"#, &budget).unwrap();
        let text = Text::from_str("streaming reply", &budget).unwrap();
        let Step::Done(output) = pass.start(DisplayScriptRow::Transient(&message), &text, &budget).unwrap() else { panic!("host request") };
        assert_eq!(string(&output.text), "pass", "detached trigger reads the transient reply");
        assert!(output.effects.is_empty());
    });
}
