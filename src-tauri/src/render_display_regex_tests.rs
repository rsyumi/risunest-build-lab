use super::*;
use crate::persistent_store::generation::preparation_tests::stored;
use crate::render_display_cbs::{read_display_records, DisplayTarget};
use risunest_ir::json::parse_json;
use risunest_ir::rng::Tape;
use serde_json::{json, Value as Json};
use sha2::{Digest, Sha256};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

const CASES: &[u8] = include_bytes!("../../tests/fixtures/rust-core/render/display-regex.cases.json");
const EXPECTED: &[u8] = include_bytes!("../../tests/fixtures/rust-core/render/display-regex.expected.json");

const TARGET: DisplayTarget<'static> = DisplayTarget { character_id: "character", conversation_id: "conversation", preset_id: Some("preset-a") };

fn budget() -> Budget {
    Budget::new(risunest_ir::Limits {
        max_owned_bytes: 1 << 28, max_json_bytes: 1 << 24, max_text_units: 1 << 22, max_values: 1 << 20, max_depth: 128, max_work: 1 << 28,
    }, Arc::new(AtomicBool::new(false))).unwrap()
}

// The CBS engine recurses deeply in debug builds.
fn on_stack(test: impl FnOnce() + Send + 'static) {
    let handle = std::thread::Builder::new().stack_size(8 << 20).spawn(test).unwrap();
    if let Err(panic) = handle.join() { std::panic::resume_unwind(panic) }
}

fn string(text: &Text) -> String { String::from_utf16_lossy(&text.units().collect::<Vec<_>>()) }

fn cases() -> Json { serde_json::from_slice(CASES).unwrap() }

fn expected() -> Json { serde_json::from_slice(EXPECTED).unwrap() }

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
fn database(file: &Json, case: &Json) -> Json {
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
fn scripts_host(case: &Json) -> DisplayScriptHost {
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
fn replay(file: &Json, case: &Json, expected: &Json, base: &DisplayHost) -> Vec<String> {
    let budget = budget();
    let (_directory, store, _) = stored(&database(file, case));
    let records = match read_display_records(&store, &TARGET, None, &budget) {
        Ok(records) => records,
        Err(error) => return vec![format!("read: {error:?}")],
    };
    let host: DisplayHost = expected.get("host").map_or_else(|| base.clone(), |host| serde_json::from_value(host.clone()).unwrap());
    let random = case.get("random").and_then(Json::as_array).map_or_else(Vec::new, |values| values.iter().map(|value| value.as_f64().unwrap()).collect());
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
    if expected["kind"] == "complete" {
        match result {
            Err(StageError::Unsupported(name)) if name == LIVE => {}
            Err(error) => found.push(format!("expected the decline {LIVE}, got {error:?}")),
            Ok(_) => found.push(format!("expected the decline {LIVE}, got a result")),
        }
        return found;
    }
    if expected["projection"]["chatID"].as_i64() != Some(index) { found.push(format!("chatID {} != {index}", expected["projection"]["chatID"])); }
    if let Some(decline) = case.get("rustDecline").and_then(Json::as_str) {
        match result {
            Err(StageError::Unsupported(name)) if name == decline => {}
            Err(error) => found.push(format!("expected the decline {decline}, got {error:?}")),
            Ok(_) => found.push(format!("expected the decline {decline}, got a result")),
        }
        return found;
    }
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

/// Every case the TS display regex oracle recorded: the text, the `@@emo` matches and the draws of each bounded
/// projection, the dependencies the static check finds, and the decline of each row TS renders through the live branch.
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
            mismatches.extend(replay(&file, case, result, &base).into_iter().map(|line| format!("{}: {line}", case["id"])));
        }
        assert!(mismatches.is_empty(), "{} of {} cases differ:\n{}", mismatches.len(), cases.len(), mismatches.join("\n"));
        assert_eq!((bounded, transient, live), (72, 28, 11));
    });
}

fn single(case: Json) -> (tempfile::TempDir, DisplayRecords) {
    let budget = budget();
    let (directory, store, _) = stored(&database(&cases(), &case));
    (directory, read_display_records(&store, &TARGET, None, &budget).unwrap())
}

const PLAIN: DisplayScriptHost = DisplayScriptHost { regex_excluded: false, display_recovery: false, plugin_edit_display: 0 };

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
    });
}
