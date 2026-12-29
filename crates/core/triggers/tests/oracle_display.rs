//! Replays `tests/fixtures/rust-core/triggers/display.*.json`, recorded from real display and request triggers by
//! `benchmarks/rust-core-oracles/triggers-display.oracle.test.ts`.
//!
//! A `live` or `request` case runs over the selected chat. Request cases compare the complete formatted JSON.
//! A `transient` case is the live streaming row: the input is detached with
//! `TriggerInput::detach_display` and the CBS processor reads the projected messages. The processor's database holds
//! no `scriptstate`, so every chat variable the CBS reads comes through the run's scope. The run must make no host
//! request and emit no effect, so the stored chat stays as it was. The caller shows `display`, or keeps its own data
//! when the run returns none or fails; a TS display that is not text is carried as none (the display rule, [`shown`]).
//! A finished run returns `tempVars` as TS left them in place. A case marked `native: "unsupported-<name>"` must be
//! declined with that name in admission.

mod support;

use risunest_ir::json::{parse_json, stringify};
use risunest_ir::stage::{StageError, TriggerCbsVariables, TriggerMode, TriggerRequest, TriggerRunner};
use risunest_ir::text::Text;
use risunest_ir::value::Value;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use support::*;

const CASES: &[u8] = include_bytes!("../../../../tests/fixtures/rust-core/triggers/display.cases.json");
const EXPECTED: &[u8] = include_bytes!("../../../../tests/fixtures/rust-core/triggers/display.expected.json");

#[derive(Deserialize)]
struct ExpectedFile {
    schema: u32,
    #[serde(rename = "fixtureSha256")]
    fixture_sha256: String,
    node: String,
    unicode: String,
    cases: Vec<ExpectedCase>,
}

#[derive(Deserialize)]
struct ExpectedCase { id: String, result: Recorded }

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Recorded {
    returned: String,
    /// `d?.displayData ?? data`, or the caller's data after a throw.
    shown: serde_json::Value,
    #[serde(rename = "tempVars")]
    temp_vars: Option<Vec<(String, serde_json::Value)>>,
    scriptstate: Vec<(String, serde_json::Value)>,
    /// `[role, data, chatId]` per stored message.
    messages: Vec<(serde_json::Value, serde_json::Value, String)>,
    #[serde(rename = "triggerId")]
    trigger_id: Option<String>,
    random: usize,
    console: Vec<Vec<String>>,
    hosts: Vec<serde_json::Value>,
    #[serde(default)]
    error: Option<Thrown>,
}

#[derive(Deserialize)]
struct Thrown { name: String, message: String }

fn json(value: &Value, budget: &risunest_ir::budget::Budget) -> serde_json::Value {
    let mut text = String::new();
    write_json(value, &mut text, budget);
    serde_json::from_str(&text).unwrap()
}

/// What a run that returned a result carries as its display, by the recorded `shown`.
enum Shown { Text(String), Nothing, NotText }

/// The display rule. TS's `displayData` as text is carried as it is. A value that is neither text nor nullish (a
/// number, boolean, array or object), which TS passes on and fails on later in `containsCbs`, is carried as `None`, so
/// the caller keeps its data, as after a failed run.
fn shown(recorded: &serde_json::Value) -> Shown {
    match recorded {
        serde_json::Value::String(text) => Shown::Text(text.clone()),
        serde_json::Value::Null => Shown::Nothing,
        _ => Shown::NotText,
    }
}

/// The CBS processor's database: the owner's root with the chat's `scriptstate` removed and, for the live streaming
/// row, the projected messages in place of the stored ones.
fn processor_database(root: &Value, messages: Option<&Value>, budget: &risunest_ir::budget::Budget) -> Value {
    let mut database = json(root, budget);
    let chat = database["characters"][0]["chats"][0].as_object_mut().unwrap();
    chat.remove("scriptstate");
    if let Some(messages) = messages { chat.insert("message".into(), json(messages, budget)); }
    parse_json(&database.to_string(), budget).unwrap()
}

#[test]
fn replays_the_typescript_display_trigger_oracle() {
    let expected: ExpectedFile = serde_json::from_str(std::str::from_utf8(EXPECTED).unwrap()).unwrap();
    let digest: String = Sha256::digest(CASES).iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(expected.fixture_sha256, digest, "the expected file was recorded from other cases");
    assert_eq!(expected.schema, 1);
    assert!(!CASES.contains(&b'\r'));

    let file_budget = budget();
    let file = parse_json(std::str::from_utf8(CASES).unwrap(), &file_budget).unwrap();
    let base = field(&file, "base", &file_budget).unwrap();
    let cases = field(&file, "cases", &file_budget).and_then(Value::array).unwrap();
    assert_eq!(cases.len(), expected.cases.len());

    let mut mismatches = Vec::new();
    let (mut compared, mut transient_cases, mut returned_early, mut failures, mut with_temp, mut not_text) = (0, 0, 0, 0, 0, 0);
    let mut declined = Vec::new();
    let mut request_cases = 0;
    for (case, recorded) in cases.iter().zip(&expected.cases) {
        let budget = case_budget();
        let id = text_field(case, "id", &budget).unwrap();
        assert_eq!(id, recorded.id);
        let result = &recorded.result;
        let mut differ = |what: &str, detail: String| mismatches.push(format!("{id}: {what}: {detail}"));
        let random: Vec<f64> = field(case, "random", &budget).and_then(Value::array).unwrap_or(&[]).iter()
            .map(|value| if let Value::Number(value) = value { *value } else { panic!("tape values are numbers") }).collect();
        let database = parse_json(&database_text(base, case, &budget), &budget).unwrap();
        let stored = conversation(character(&database, &budget), &budget);
        let (root, mut input) = owner_input(&database, &budget);
        input.history_start = match field(case, "historyStart", &budget) { Some(Value::Number(start)) => *start as usize, _ => 0 };
        let previous = text_field(case, "previousTriggerId", &budget);
        input.previous_trigger_id = previous.as_deref().map(|id| Text::from_str(id, &budget).unwrap());
        let (mode, processor_root) = match text_field(case, "variant", &budget).as_deref() {
            Some("live") => (TriggerMode::Display, processor_database(&root, None, &budget)),
            Some("request") => (TriggerMode::Request, processor_database(&root, None, &budget)),
            Some("transient") => {
                transient_cases += 1;
                let reply = copy(field(case, "reply", &budget).unwrap(), &budget);
                let full_history = matches!(field(case, "fullHistory", &budget), Some(Value::Bool(true)));
                input.detach_display(reply, full_history, &budget).unwrap();
                (TriggerMode::Display, processor_database(&root, Some(&input.messages), &budget))
            }
            other => panic!("{id}: variant {other:?}"),
        };
        // TS passes the messages of a request as JSON.
        let display = text_field(case, "display", &budget).map(|text| match mode {
            TriggerMode::Request => parse_json(&text, &budget).unwrap(),
            _ => Value::Text(Text::from_str(&text, &budget).unwrap()),
        });
        let request = TriggerRequest {
            mode, display, manual_name: None,
            display_mode: true, temp_vars: field(case, "tempVars", &budget).map(|value| copy(value, &budget)), trigger_id: None,
            cbs_variables: TriggerCbsVariables::Conversation,
        };
        let tape = SharedTape::new(random);
        let mut run = runner(&processor_root, input, &tape, &budget);
        let admission = run.admit(&request, &budget);
        // `drive` fails the test on any host request other than a token count, and the run must make none of those either.
        let driven = drive(&mut run, request, &budget);
        if !driven.tokenizer.is_empty() || !driven.hosts.is_empty() { differ("hosts", format!("{} token counts, {} requests", driven.tokenizer.len(), driven.hosts.len())); }
        if !driven.effects.is_empty() { differ("effects", format!("{} effects", driven.effects.len())); }
        if !result.hosts.is_empty() { differ("hosts", format!("ts reached {:?}", result.hosts)); }

        if let Some(native) = text_field(case, "native", &budget) {
            let name = native.strip_prefix("unsupported-").expect("native names a decline");
            if !matches!(&admission, Err(StageError::Unsupported(declined)) if declined == name) { differ("admission", format!("{admission:?}")); }
            if !matches!(&driven.result, Err(StageError::Unsupported(declined)) if declined == name) { differ("native", format!("{:?}", driven.result.as_ref().err())); }
            declined.push(id.clone());
            continue;
        }
        if admission.is_err() { differ("admission", format!("{admission:?}")); }

        // The stored chat is left as the case wrote it.
        let scriptstate: Vec<(String, serde_json::Value)> = field(stored, "scriptstate", &budget).and_then(Value::object).unwrap_or(&[]).iter()
            .map(|(key, value)| (string(key), json(value, &budget))).collect();
        if scriptstate != result.scriptstate { differ("scriptstate", format!("ts {:?}\n rust {scriptstate:?}", result.scriptstate)); }
        let messages: Vec<(serde_json::Value, serde_json::Value, String)> = field(stored, "message", &budget).and_then(Value::array).unwrap().iter()
            .map(|row| (json(field(row, "role", &budget).unwrap(), &budget), json(field(row, "data", &budget).unwrap(), &budget),
                text_field(row, "chatId", &budget).unwrap())).collect();
        if messages != result.messages { differ("messages", format!("ts {:?}\n rust {messages:?}", result.messages)); }
        if tape.consumed() != result.random { differ("random", format!("ts {} rust {}", result.random, tape.consumed())); }
        let console: Vec<Vec<String>> = driven.console.iter().map(|line| vec![line.clone()]).collect();
        if console != result.console { differ("console", format!("ts {:?} rust {console:?}", result.console)); }

        match (&driven.result, &result.error) {
            (Ok(output), None) => {
                // A result carries `displayData` by the display rule; `undefined` (an early return) and `null` (no
                // triggers) carry nothing, so the caller keeps its data.
                let carried = output.display.as_ref().map(|display| match display {
                    Value::Text(text) => string(text),
                    rows => string(&stringify(rows, &budget).unwrap().unwrap()),
                });
                let wanted = match (result.returned.as_str(), shown(&result.shown)) {
                    ("result", Shown::Text(text)) => Some(text),
                    ("result", Shown::NotText) => { not_text += 1; None }
                    ("result", Shown::Nothing) | ("null", _) => None,
                    ("undefined", _) => {
                        if mode == TriggerMode::Display { returned_early += 1; }
                        None
                    }
                    (returned, _) => { differ("returned", format!("ts {returned}")); continue }
                };
                if carried != wanted { differ("display", format!("ts {} showing {}, rust {carried:?}", result.returned, result.shown)); }
                let temp_vars = output.temp_vars.as_ref().map(|object| object.object().expect("tempVars is an object").iter()
                    .map(|(key, value)| (string(key), json(value, &budget))).collect::<Vec<_>>());
                if temp_vars != result.temp_vars { differ("tempVars", format!("ts {:?}\n rust {temp_vars:?}", result.temp_vars)); }
                if temp_vars.is_some() { with_temp += 1; }
                let trigger_id = output.current_trigger_id.as_ref().map(string);
                if trigger_id != result.trigger_id { differ("triggerId", format!("ts {:?} rust {trigger_id:?}", result.trigger_id)); }
            }
            (Err(error), Some(thrown)) => {
                // A TS throw is `Invalid`, and the run emitted nothing (checked above). The caller keeps its data and
                // its trigger ID whatever the run held, and an error ending returns no `tempVars`.
                if !(matches!(error, StageError::Invalid(_)) && thrown.name == "TypeError") {
                    differ("error", format!("ts {}: {} rust {error:?}", thrown.name, thrown.message));
                }
                if mode == TriggerMode::Display { failures += 1; }
            }
            (Ok(_), Some(thrown)) => { differ("error", format!("ts threw {}: {}, rust finished", thrown.name, thrown.message)); continue }
            (Err(error), None) => { differ("error", format!("rust failed with {error:?}")); continue }
        }
        if mode == TriggerMode::Request { request_cases += 1; } else { compared += 1; }
    }
    println!("trigger oracle: {compared} display ({transient_cases} transient, {returned_early} returned early, {failures} errors, \
        {with_temp} with tempVars, {not_text} not text), {request_cases} request, declined {declined:?}; {} mismatches", mismatches.len());
    assert!(mismatches.is_empty(), "{} mismatches against Node {} (Unicode {}):\n{}", mismatches.len(), expected.node, expected.unicode,
        mismatches.join("\n"));
    assert!(request_cases > 0, "no request trigger cases compared");
    assert!(compared >= 60 && transient_cases >= 8, "{compared} compared, {transient_cases} transient");
    assert!(returned_early >= 3 && failures >= 2 && with_temp >= 5 && not_text >= 3,
        "{returned_early} early returns, {failures} errors, {with_temp} with tempVars, {not_text} not text");
    assert!(declined.is_empty(), "{declined:?}");
}
