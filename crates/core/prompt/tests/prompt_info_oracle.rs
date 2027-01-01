//! Replays `tests/fixtures/rust-core/prompt-info/send.*.json`, the `promptInfo` real `sendChat` hands to the stored reply,
//! recorded by `benchmarks/rust-core-oracles/prompt-info.oracle.test.ts`.
//!
//! Each case's records are the Ollama baseline with the case merged in, as the generator builds them, under the preset
//! TS recorded as effective. TS records `{}` while the setting is off, where the port returns `None`. A case that switches
//! records while the request is pending must also differ from what the switched records give, so it shows the value from
//! the start of the send.

use risunest_ir::budget::{Budget, Limits};
use risunest_ir::json::{parse_json, stringify};
use risunest_ir::value::Value;
use risunest_prompt::machine::{prompt_info, PromptInput};
use risunest_records::modules::{ModuleSources, SelectedModules};
use risunest_records::preset::Preset;
use risunest_records::root::Root;
use risunest_records::settings::Settings;
use serde_json::{json, Map, Value as Json};
use sha2::{Digest, Sha256};
use std::sync::{atomic::AtomicBool, Arc};

const CASES: &[u8] = include_bytes!("../../../../tests/fixtures/rust-core/prompt-info/send.cases.json");
const EXPECTED: &[u8] = include_bytes!("../../../../tests/fixtures/rust-core/prompt-info/send.expected.json");
const BASE: &str = include_str!("../../../../tests/fixtures/native-generation/ollama-text.json");

fn budget() -> Budget {
    let limits = Limits {
        max_owned_bytes: 1 << 30, max_json_bytes: 1 << 24, max_text_units: 1 << 24, max_values: 1 << 22, max_depth: 64, max_work: 1 << 30,
    };
    Budget::new(limits, Arc::new(AtomicBool::new(false))).expect("limits")
}

// `{ ...base, ...patch }`.
fn merged(base: &Json, patch: &Json) -> Json {
    let mut object = base.as_object().cloned().unwrap_or_default();
    for (key, value) in patch.as_object().into_iter().flatten() { object.insert(key.clone(), value.clone()); }
    Json::Object(object)
}

fn ir(value: &Json, budget: &Budget) -> Value { parse_json(&value.to_string(), budget).expect("record") }

// The `promptInfo` of `root` with the case's other records, as stored JSON; `{}` while the setting is off.
fn replay(root: &Json, preset: &Json, case: &Json, base: &Json) -> Json {
    let budget = budget();
    let input = PromptInput {
        assets: Default::default(),
        history: None,
        root: ir(root, &budget),
        preset: Some(ir(preset, &budget)),
        character: ir(&merged(&base["character"], &case["character"]), &budget),
        conversation: ir(&merged(&base["conversation"], &case["conversation"]), &budget),
        history_start: None,
        history_ended_at_all_before: false,
        continue_instruction: false,
    };
    let settings = Settings::derive(Root::new(&input.root).unwrap(), input.preset.as_ref().map(Preset::new).transpose().unwrap(), &budget).unwrap();
    let sources = ModuleSources::for_conversation(&input.root, &input.character, &input.conversation, &budget).unwrap();
    let modules = SelectedModules::capture(&sources, settings.get("moduleIntergration", &budget).unwrap(), &budget).unwrap();
    match prompt_info(&input, &modules, &budget).unwrap() {
        None => json!({}),
        Some(info) => {
            let text = stringify(&info, &budget).unwrap().expect("an object");
            serde_json::from_str(&String::from_utf16(&text.units().collect::<Vec<_>>()).unwrap()).unwrap()
        }
    }
}

#[test]
fn replays_the_prompt_info_oracle() {
    let cases: Json = serde_json::from_slice(CASES).unwrap();
    let expected: Json = serde_json::from_slice(EXPECTED).unwrap();
    let base: Json = serde_json::from_str(BASE).unwrap();
    assert_eq!(expected["schema"], cases["schema"]);
    let digest: String = Sha256::digest(CASES).iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(expected["fixtureSha256"], digest, "regenerate the expected file");
    let (cases, recorded) = (cases["cases"].as_array().unwrap(), expected["cases"].as_array().unwrap());
    assert_eq!(cases.len(), 18);
    assert_eq!(recorded.len(), cases.len());
    let mut failures = Vec::new();
    let mut switched = 0;
    for (case, recorded) in cases.iter().zip(recorded) {
        let id = case["id"].as_str().unwrap();
        assert_eq!(recorded["id"], id);
        let (preset_id, want) = (&recorded["result"]["presetId"], &recorded["result"]["promptInfo"]);
        let preset = case["presets"].as_array().unwrap().iter().find(|preset| preset["id"] == *preset_id).expect("the effective preset");
        let preset = merged(&base["preset"], preset);
        let mut root = merged(&base["root"], &case["root"]);
        root["promptInfoInsideChat"] = json!(case.get("promptInfoInsideChat").unwrap_or(&json!(true)));
        let got = replay(&root, &preset, case, &base);
        if got != *want { failures.push(format!("{id}:\n  rust {got}\n  ts   {want}")); }
        if let Some(switch) = case.get("switch") {
            switched += 1;
            let mut fields: Map<String, Json> = root.as_object().unwrap().clone();
            fields.extend(switch.as_object().unwrap().clone());
            let later = replay(&Json::Object(fields), &preset, case, &base);
            if later == *want { failures.push(format!("{id}: the switched records give the recorded value {want}")); }
        }
    }
    assert!(failures.is_empty(), "{} of {} cases differ:\n{}", failures.len(), cases.len(), failures.join("\n"));
    assert_eq!(switched, 2);
}
