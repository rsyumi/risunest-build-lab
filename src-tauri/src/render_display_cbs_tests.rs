use super::*;
use crate::persistent_store::generation::preparation_tests::stored;
use risunest_ir::rng::Tape;
use risunest_render::{encode_style, StyleOutcome};
use serde_json::{json, Value as Json};
use sha2::{Digest, Sha256};
use std::sync::atomic::AtomicBool;

const CASES: &[u8] = include_bytes!("../../tests/fixtures/rust-core/render/display-cbs.cases.json");
const EXPECTED: &[u8] = include_bytes!("../../tests/fixtures/rust-core/render/display-cbs.expected.json");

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

// `{...base, ...fields}`: each base key in its place, then the new keys.
fn merged(base: &Json, fields: Option<&Json>) -> Json {
    let mut out = base.clone();
    if let (Some(object), Some(Json::Object(fields))) = (out.as_object_mut(), fields) {
        for (key, value) in fields { object.insert(key.clone(), value.clone()); }
    }
    out
}

// The stored database of a case, as `databaseFor` in the oracle builds it: the case's text in place of its row's, or of
// the selected greeting's.
fn database(file: &Json, case: &Json) -> Json {
    let base = &file["base"];
    let mut conversation = merged(&base["conversation"], case.get("conversation"));
    let mut messages = case.get("messages").unwrap_or(&base["messages"]).clone();
    let mut character = merged(&base["character"], case.get("character"));
    let text = case["text"].clone();
    match (usize::try_from(case["index"].as_i64().unwrap()).ok(), conversation.get("fmIndex").and_then(Json::as_i64).unwrap_or(-1)) {
        (Some(index), _) => messages[index]["data"] = text,
        (None, -1) => character["firstMessage"] = text,
        (None, greeting) => character["alternateGreetings"][usize::try_from(greeting).unwrap()] = text,
    }
    conversation["message"] = messages;
    character["chats"] = json!([conversation]);
    let mut root = merged(&base["root"], case.get("root"));
    root["botPresets"] = json!([merged(&base["preset"], case.get("preset"))]);
    root["characters"] = json!([character]);
    root
}

// The innerHTML of the text node a style fallback leaves.
fn escape_text(text: &str) -> String {
    text.replace('&', "&amp;").replace('\u{a0}', "&nbsp;").replace('<', "&lt;").replace('>', "&gt;")
}

// `encoded.matchAll(/<risu-style>([0-9a-f]*)<\/risu-style>/g)`.
fn style_payloads(encoded: &str) -> Vec<&str> {
    let mut payloads = Vec::new();
    let mut rest = encoded;
    while let Some(start) = rest.find("<risu-style>") {
        let after = &rest[start + "<risu-style>".len()..];
        let hex = after.bytes().take_while(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')).count();
        if after[hex..].starts_with("</risu-style>") {
            payloads.push(&after[..hex]);
            rest = &after[hex + "</risu-style>".len()..];
        } else {
            rest = after;
        }
    }
    payloads
}

struct Passes { output: TextOutput, styles: Vec<StyleOutcome> }

// Without `messages` the context loads what it reads.
fn passes(cbs: &mut DisplayCbs<Tape>, text: &Text, row: &DisplayRow<'_>, messages: Option<&[Value]>, return_css_error: bool,
    budget: &Budget) -> Result<Passes, StageError> {
    let history = || messages.map(|messages| complete_history(messages, budget)).transpose();
    let output = cbs.run(text, row, history()?, budget)?;
    let encoded = string(&encode_style(&output.text, budget)?);
    let payloads = style_payloads(&encoded).into_iter().map(|payload| Text::from_str(payload, budget)).collect::<Result<Vec<_>, _>>()?;
    let styles = cbs.styles(&payloads, row, return_css_error, history, budget)?;
    Ok(Passes { output, styles })
}

// One bounded case against what TS recorded; each difference as a line.
fn replay(file: &Json, case: &Json, expected: &Json, on_demand: bool) -> Vec<String> {
    let budget = budget();
    let database = database(file, case);
    let (_directory, store, _) = stored(&database);
    let records = if on_demand { history::opened(store, &TARGET, &budget) } else { read_display_records(&store, &TARGET, None, &budget) };
    let records = match records {
        Ok(records) => records,
        Err(error) => return vec![format!("read: {error:?}")],
    };
    let host: DisplayHost = serde_json::from_value(expected["host"].clone()).unwrap();
    let random = case.get("random").and_then(Json::as_array).map_or_else(Vec::new, |values| values.iter().map(|value| value.as_f64().unwrap()).collect());
    let mut cbs = match DisplayCbs::new(&records, &host, Tape::new(random), &budget) {
        Ok(cbs) => cbs,
        Err(error) => return vec![format!("context: {error:?}")],
    };
    let index = case["index"].as_i64().unwrap();
    let row = match usize::try_from(index) {
        Ok(index) => DisplayRow { index: Some(index), role: database["characters"][0]["chats"][0]["message"][index]["role"].as_str(), first_message: false },
        Err(_) => DisplayRow { index: None, role: Some("char"), first_message: true },
    };
    if let Some(history) = &records.history { cbs.set_history(history.clone(), row.index); }
    let mut found = Vec::new();
    let projection = match row.index {
        Some(_) => json!({"chatID": index, "projectedChatID": 0, "historyOffset": index}),
        None => json!({"chatID": -1, "projectedChatID": -1, "historyOffset": null}),
    };
    if expected["projection"] != projection { found.push(format!("projection {} != {projection}", expected["projection"])); }
    let text = Text::from_str(case["text"].as_str().unwrap(), &budget).unwrap();
    let result = passes(&mut cbs, &text, &row, (!on_demand).then_some(&records.messages[..]), database["returnCSSError"] == true, &budget);
    if let Some(decline) = case.get("rustDecline").and_then(Json::as_str).filter(|name| !matches!(*name, "style-duplicate" | "model-info")) {
        match result {
            Err(StageError::Unsupported(name)) if name == decline => {}
            Err(error) => found.push(format!("expected the decline {decline}, got {error:?}")),
            Ok(_) => found.push(format!("expected the decline {decline}, got a result")),
        }
        return found;
    }
    let Passes { output, styles } = match result {
        Ok(passes) => passes,
        Err(error) => { found.push(format!("{error:?}")); return found; }
    };
    if !output.effects.is_empty() { found.push(format!("effects {:?}", output.effects)); }
    let main = string(&output.text);
    if expected["main"].as_str() != Some(main.as_str()) { found.push(format!("main {main:?} != {}", expected["main"])); }
    let styles: Vec<String> = styles.iter().map(|outcome| match outcome {
        StyleOutcome::Style(css) => format!("<style>{}</style>", string(css)),
        StyleOutcome::Fallback(text) => escape_text(&string(text)),
    }).collect();
    if expected["styles"] != json!(styles) { found.push(format!("styles {styles:?} != {}", expected["styles"])); }
    let draws = cbs.rng().consumed();
    if expected["draws"].as_u64() != u64::try_from(draws).ok() { found.push(format!("draws {draws} != {}", expected["draws"])); }
    found
}

/// Every bounded case the TS display oracle recorded: the main pass, each `<risu-style>` in order and the draws. The
/// complete projections are left to the display routing.
#[test]
fn display_cbs_replays_the_typescript_display() {
    on_stack(|| {
        let expected: Json = serde_json::from_slice(EXPECTED).unwrap();
        assert_eq!(expected["fixtureSha256"].as_str(), Some(hex::encode(Sha256::digest(CASES)).as_str()), "the expected file is stale");
        let file = cases();
        let (cases, results) = (file["cases"].as_array().unwrap(), expected["cases"].as_array().unwrap());
        assert_eq!(cases.len(), results.len());
        let (mut bounded, mut complete, mut mismatches) = (0, 0, Vec::new());
        for (case, result) in cases.iter().zip(results) {
            assert_eq!(case["id"], result["id"]);
            let result = &result["result"];
            if result["kind"] == "complete" {
                complete += 1;
                continue;
            }
            bounded += 1;
            for on_demand in [false, true] {
                mismatches.extend(replay(&file, case, result, on_demand).into_iter().map(|line| format!("{} on demand {on_demand}: {line}", case["id"])));
            }
        }
        assert!(mismatches.is_empty(), "{} of {bounded} cases differ:\n{}", mismatches.len(), mismatches.join("\n"));
        assert_eq!((bounded, complete), (85, 5));
    });
}

fn base_records(store: &crate::persistent_store::PersistentStore, budget: &Budget) -> DisplayRecords {
    read_display_records(store, &TARGET, None, budget).unwrap()
}

fn base_host() -> DisplayHost {
    let expected: Json = serde_json::from_slice(EXPECTED).unwrap();
    serde_json::from_value(expected["cases"][0]["result"]["host"].clone()).unwrap()
}

#[test]
fn display_model_metadata_tracks_live_custom_and_page_registered_models() {
    on_stack(|| {
        let budget = budget();
        let file = cases();
        let mut host = base_host();
        let text = Text::from_str("{{metadata::modelname}}|{{metadata::modelinternalid}}|{{prefillsupported}}", &budget).unwrap();
        let row = DisplayRow { index: Some(1), role: Some("char"), first_message: false };
        for (model, live, expected) in [
            ("xcustom:::one", true, "Custom|custom-id|1"),
            ("xcustom:::one", false, "xcustom:::one|xcustom:::one|0"),
            ("pluginmodel:::registered", false, "Page|page-id|0"),
            ("dynamic_registered", false, "Page|page-id|0"),
            ("pluginmodel:::removed", true, "pluginmodel:::removed|pluginmodel:::removed|0"),
            ("hf:::local", false, "local|local|0"),
        ] {
            let case = json!({"index":1,"text":"Hello","preset":{"aiModel":model},"root":{"customModels":[{
                "id":"xcustom:::one","name":"Custom","internalId":"custom-id","format":2,"flags":[4],"tokenizer":6,
            }]}});
            let (_dir, store, _) = stored(&database(&file, &case));
            let records = base_records(&store, &budget);
            host.plugin_model = model.ends_with("registered").then(|| json!({
                "id":model, "name":"Page", "internalID":"page-id", "flags":[], "provider":4, "format":12, "tokenizer":1,
            }));
            let rng = Tape::new(Vec::new());
            let mut cbs = if live { DisplayCbs::live(&records.input, None, &host, rng, None, &budget) }
                else { DisplayCbs::new(&records, &host, rng, &budget) }.unwrap();
            let output = cbs.run(&text, &row, Some(complete_history(&records.messages, &budget).unwrap()), &budget).unwrap();
            assert_eq!(string(&output.text), expected, "{model} live={live}");
        }
    });
}

/// A display parse writes nothing: the writing tags keep their text in both passes, no effect comes back, and a later
/// call still reads the stored values.
#[test]
fn display_writes_stay_text_and_return_no_effects() {
    on_stack(|| {
        let budget = budget();
        let file = cases();
        let (_directory, store, _) = stored(&database(&file, &json!({"index": 1, "text": "Hi, traveler."})));
        let records = base_records(&store, &budget);
        let mut cbs = DisplayCbs::new(&records, &base_host(), Tape::new(Vec::new()), &budget).unwrap();
        let row = DisplayRow { index: Some(1), role: Some("char"), first_message: false };
        let history = || complete_history(&records.messages, &budget).map(Some);
        let text = Text::from_str(concat!("{{setvar::mood::changed}}|{{addvar::count::2}}|",
            "<style>{{#pure}}.w::after{content:\"{{setvar::mood::styled}}{{getvar::mood}}\"}{{/pure}}</style>"), &budget).unwrap();
        let output = cbs.run(&text, &row, history().unwrap(), &budget).unwrap();
        assert!(output.effects.is_empty(), "{:?}", output.effects);
        assert_eq!(string(&output.text), "{{setvar::mood::changed}}|{{addvar::count::2}}|<style>.w::after{content:\"{{setvar::mood::styled}}{{getvar::mood}}\"}</style>");
        let encoded = string(&encode_style(&output.text, &budget).unwrap());
        let payloads: Vec<Text> = style_payloads(&encoded).into_iter().map(|payload| Text::from_str(payload, &budget).unwrap()).collect();
        let styles = cbs.styles(&payloads, &row, true, history, &budget).unwrap();
        match &styles[0] {
            StyleOutcome::Style(css) => assert_eq!(string(css), ".chattext .x-risu-w::after{content:\"{{setvar::mood::styled}}scripted mood\";}"),
            StyleOutcome::Fallback(text) => panic!("fallback {:?}", string(text)),
        }
        let later = cbs.run(&Text::from_str("{{getvar::mood}}|{{getvar::count}}", &budget).unwrap(), &row, history().unwrap(), &budget).unwrap();
        assert_eq!(string(&later.text), "scripted mood|3");
    });
}

/// A dated row needs the page's local date and time. A missing capture must not invent a locale.
#[test]
fn row_message_times_decline_without_the_locale() {
    on_stack(|| {
        let budget = budget();
        let (_directory, store, _) = stored(&database(&cases(), &json!({"index": 1, "text": "Hi, traveler."})));
        let records = base_records(&store, &budget);
        let mut cbs = DisplayCbs::new(&records, &base_host(), Tape::new(Vec::new()), &budget).unwrap();
        let row = DisplayRow { index: Some(1), role: Some("char"), first_message: false };
        for source in ["{{messagetime}}", "{{messagedate}}"] {
            let text = Text::from_str(source, &budget).unwrap();
            let result = cbs.run(&text, &row, Some(complete_history(&records.messages, &budget).unwrap()), &budget);
            assert_eq!(result.unwrap_err(), StageError::Unsupported("locale-format".into()), "{source}");
        }
    });
}

#[test]
fn display_reads_name_the_missing_record() {
    let budget = budget();
    let (_directory, store, _) = stored(&database(&cases(), &json!({"index": 1, "text": "Hi, traveler."})));
    for (target, missing) in [
        (DisplayTarget { conversation_id: "absent", ..TARGET }, "conversation"),
        (DisplayTarget { character_id: "absent", ..TARGET }, "character"),
        (DisplayTarget { preset_id: Some("absent"), ..TARGET }, "preset"),
    ] {
        match read_display_records(&store, &target, None, &budget) {
            Err(DisplayReadError::Missing(name)) => assert_eq!(name, missing),
            Err(error) => panic!("{missing}: {error:?}"),
            Ok(_) => panic!("{missing}: read"),
        }
    }
    assert!(read_display_records(&store, &DisplayTarget { preset_id: None, ..TARGET }, None, &budget).is_ok());
}
