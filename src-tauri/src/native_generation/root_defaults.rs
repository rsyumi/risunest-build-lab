//! The settings a stored root lacks or holds in an older form, as the app reads them once it has loaded the library.
//! The load does not write them back, so a root restored from another app's backup or saved before a setting existed
//! stays as it is.

use super::{inputs::{array, truth}, preparation_effects::stored as saved, prepare::{ir_value, PREPARATION_LIMITS}};
use risunest_formats::{database_defaults::{normalize_database_defaults, Platform}, ids::RandomIds, persistence::check_new_format};
use risunest_ir::{clock::System, rng::OsEntropy, stage::StageError, Budget, Text, Value as Ir};
use serde_json::{json, Map, Value};
use std::sync::{atomic::AtomicBool, Arc, LazyLock};

/// Lists of stored records, for which a default entry would name a record the library does not hold, and the setting
/// whose default reads one of them.
const RECORDS: [&str; 5] = ["characters", "botPresets", "personas", "plugins", "enableRisuaiProTools"];

/// The stored settings a load still changes, with the settings those rules read. The mirrors of a preset that need this
/// are resolved with the preset.
const REBUILT: [&str; 21] = [
    "aiModel", "subModel", "ollamaModel", "ollamaModelName", "ollamaModelSource", "ollamaCloudModel", "ollamaCloudModelName",
    "antiClaudeOverload", "antiServerOverloads", "supaMemoryPrompt", "hypaV3Settings", "hypaV3Presets", "hypaCustomSettings",
    "fallbackModels", "google", "NAIImgConfig", "risunestInlayFormat", "risunestInlayWebpQuality", "risunestInlayMaxDimension",
    "risunestInlaySkipReencode", "risunestInlayAnimationMaxFps",
];

fn budget() -> Result<Budget, StageError> { Ok(Budget::new(PREPARATION_LIMITS, Arc::new(AtomicBool::new(false)))?) }

fn load<'a>(settings: impl Iterator<Item = (&'a str, &'a Value)>) -> Result<Ir, StageError> {
    let budget = budget()?;
    let mut root = Map::new();
    for list in &RECORDS[..4] { root.insert((*list).into(), Value::Array(Vec::new())); }
    let mut root = ir_value(&Value::Object(root), 0, &budget)?;
    for (key, value) in settings { root.define(Text::from_str(key, &budget)?, ir_value(value, 1, &budget)?, &budget)?; }
    normalize_database_defaults(&root, Platform::Tauri, &mut RandomIds(OsEntropy), &budget)
}

/// The token budget of the lorebook and the module lorebooks that `root` holds in the form of an older format version.
fn update(root: &mut Map<String, Value>) -> Result<(), StageError> {
    let older = |entry: &Value| entry["bookVersion"].as_f64().is_none_or(|version| version < 2.0);
    let modules = array(root.get("modules").unwrap_or(&Value::Null));
    let books: Vec<usize> = (0..modules.len()).filter(|index| array(&modules[*index]["lorebook"]).iter().any(older)).collect();
    let version = root.get("formatversion").filter(|version| truth(version)).cloned().unwrap_or(json!(2));
    if books.is_empty() && version.as_f64().is_some_and(|version| version >= 5.0) { return Ok(()); }
    let stored = json!({"formatversion": version, "loreBookToken": root.get("loreBookToken"), "characters": [], "personas": [],
        "modules": books.iter().map(|index| json!({"lorebook": modules[*index]["lorebook"]})).collect::<Vec<_>>()});
    let budget = budget()?;
    let loaded = check_new_format(&ir_value(&stored, 0, &budget)?, &System, &mut RandomIds(OsEntropy), &budget)?;
    let Some(mut loaded) = saved(&loaded) else { return Ok(()) };
    root.insert("loreBookToken".into(), loaded["loreBookToken"].take());
    for (place, index) in books.into_iter().enumerate() {
        root["modules"][index]["lorebook"] = loaded["modules"][place]["lorebook"].take();
    }
    Ok(())
}

pub(crate) fn fill(root: &mut Map<String, Value>) {
    let stored = REBUILT.into_iter().filter_map(|key| Some((key, root.get(key)?)));
    // A value the app cannot load stays as it is stored, and the other settings still get their defaults.
    let (loaded, rebuilt) = match load(stored) {
        Ok(loaded) => (loaded, REBUILT.as_slice()),
        Err(_) => match load(std::iter::empty()) { Ok(loaded) => (loaded, [].as_slice()), Err(_) => return },
    };
    for (key, value) in loaded.object().unwrap_or_default() {
        let Some(key) = key.as_unicode().filter(|key| !RECORDS.contains(key)) else { continue };
        if root.get(key).is_some_and(|value| !value.is_null()) && !rebuilt.contains(&key) { continue; }
        if let Some(value) = saved(value) { root.insert(key.into(), value); }
    }
    // The page asks what to do with a lorebook it cannot read, and until then uses the stored one.
    let _ = update(root);
}

/// The settings a load gives an empty root.
static DEFAULTS: LazyLock<Map<String, Value>> = LazyLock::new(|| match load(std::iter::empty()).ok().as_ref().and_then(saved) {
    Some(Value::Object(defaults)) => defaults,
    _ => Map::new(),
});

/// Reads the settings `names` with the values that `fill` gives them. `read` returns the stored ones of the names it gets.
/// The displays and texts read this often, so a load runs only for a setting that it rebuilds.
pub(crate) fn read_filled<E>(names: &[&str], read: impl FnOnce(&[&str]) -> Result<Value, E>) -> Result<Value, E> {
    let rebuilt = names.iter().any(|name| REBUILT.contains(name));
    let mut stored: Vec<_> = names.iter().copied().chain(["formatversion"]).collect();
    if rebuilt { stored.extend(REBUILT.iter().filter(|name| !names.contains(name))); }
    let mut root = read(&stored)?;
    let Some(fields) = root.as_object_mut() else { return Ok(root) };
    if rebuilt { fill(fields); } else {
        for name in names.iter().filter(|name| !RECORDS.contains(name)) {
            if fields.get(*name).is_some_and(|value| !value.is_null()) { continue; }
            if let Some(value) = DEFAULTS.get(*name) { fields.insert((*name).into(), value.clone()); }
        }
        let _ = update(fields);
    }
    fields.retain(|name, _| names.contains(&name.as_str()));
    Ok(root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_generation::{aux_request, cbs::PluginProvider, inputs::effective_settings};
    use crate::persistent_store::{generation::preparation_tests::{database, stored as library}, named_fields::FieldRecord};
    use crate::render_display_cbs::records::{PRESET_SETTINGS, ROOT_FIELDS as DISPLAY};

    const CASES: &str = include_str!("../../../tests/fixtures/rust-core/formats/prepare.cases.json");
    const EXPECTED: &str = include_str!("../../../tests/fixtures/rust-core/formats/prepare.expected.json");

    /// The cases of `kind` that the app loads, with the recorded result. A case is read by itself, because some hold text
    /// that no stored record can hold.
    fn recorded(kind: &str) -> Vec<(String, Value, Value)> {
        #[derive(serde::Deserialize)]
        struct File { cases: Vec<Box<serde_json::value::RawValue>> }
        let read = |text: &str| -> Vec<Value> {
            serde_json::from_str::<File>(text).unwrap().cases.iter().filter_map(|case| serde_json::from_str(case.get()).ok()).collect()
        };
        let expected = read(EXPECTED);
        read(CASES).into_iter().filter(|case| case["kind"] == kind && case.get("decline").is_none() && case.get("oldPrompt").is_none())
            .filter_map(|case| {
                let result = expected.iter().find(|entry| entry["id"] == case["id"])?["result"]["ok"].as_str()?;
                Some((case["id"].as_str()?.to_owned(), case["database"].clone(), serde_json::from_str(result).ok()?))
            }).collect()
    }

    // The recorded values are what the app loads from the same root.
    #[test]
    fn a_request_reads_the_settings_that_a_load_gives_the_stored_root() {
        let (_directory, mut store, _) = library(&database(&json!({})));
        let (mut elsewhere, mut missing) = (std::collections::BTreeSet::new(), std::collections::BTreeSet::new());
        let mut compared = 0;
        // The store holds each of these records under a name of its own.
        let name = |root: &mut Value| for (list, field) in [("modules", "id"), ("loadouts", "id"), ("customModels", "id"), ("personas", "id"), ("plugins", "name")] {
            for (index, record) in root.get_mut(list).and_then(Value::as_array_mut).into_iter().flatten().enumerate() {
                record[field] = json!(format!("{list}-{index}"));
            }
        };
        for (id, mut root, mut recorded) in recorded("defaults") {
            for list in ["characters", "botPresets"] { root.as_object_mut().unwrap().remove(list); }
            name(&mut root);
            name(&mut recorded);
            // An older format raises the lorebook budget, which has its own cases.
            root["formatversion"] = json!(5);
            let stage = store.replace_begin().unwrap();
            store.replace_put_root(&stage.staging_id, &root).unwrap();
            let revision = store.revision().unwrap();
            store.replace_commit(&stage.staging_id, Some(revision)).unwrap();
            let lease = store.acquire_revision(store.revision().unwrap()).unwrap().lease;
            let read = store.generation_root_at_lease(false, &lease).unwrap();
            let stored = store.read_root(Some(&lease)).unwrap().value;
            // A reader of a few settings gets the same values.
            for names in [DISPLAY.to_vec(), [&DISPLAY[..], &PRESET_SETTINGS].concat()] {
                let named = read_filled(&names, |names| store.read_named_fields(FieldRecord::Root, names, Some(&lease))
                    .map(|fields| Value::Object(fields.unwrap()))).unwrap();
                let same: Map<_, _> = names.iter().filter_map(|name| Some(((*name).to_owned(), read.get(name)?.clone()))).collect();
                assert_eq!(named, Value::Object(same), "{id}");
            }
            for list in RECORDS { assert_eq!(read.get(list), stored.get(list).filter(|_| list != "plugins"), "{id} {list}"); }
            for (key, loaded) in recorded.as_object().unwrap() {
                // The web build clears `promptInfoInsideChat`.
                if RECORDS.contains(&key.as_str()) || key == "promptInfoInsideChat" { continue; }
                let kept = !root[key].is_null() && !REBUILT.contains(&key.as_str());
                if kept {
                    assert_eq!(read[key], stored[key], "{id} {key}");
                    if root[key] != *loaded { elsewhere.insert(key.clone()); }
                } else if read[key] != *loaded { missing.insert(key.clone()); }
                compared += 1;
            }
            store.release_revision(&lease).unwrap();
        }
        assert!(compared > 10_000, "{compared}");
        // The default of these comes from another stored setting. Only screens read them.
        assert_eq!(missing.iter().map(String::as_str).collect::<Vec<_>>(), ["customColorScheme", "translatorMaxResponse"]);
        // A load also changes these stored values. The mirrors are resolved with the preset, and only screens read the
        // others.
        let (mirrors, screens): (Vec<_>, Vec<_>) = elsewhere.iter().map(String::as_str)
            .partition(|key| risunest_records::preset::MIRRORS.iter().any(|(name, _)| name == key));
        assert_eq!(mirrors, ["NAIsettings", "formatingOrder", "localNetworkMode", "localNetworkTimeoutSec", "openrouterProvider",
            "promptSettings", "promptTemplate", "seperateParameters", "top_p"]);
        assert_eq!(screens, ["chatLoadAdditionalPages", "chatLoadInitialPages", "customTextTheme", "hotkeys", "loreBookPage",
            "translatorMaxResponse", "translatorPresetId", "translatorPresets", "translatorPrompt"]);
    }

    #[test]
    fn a_root_of_an_older_format_reads_as_the_app_loads_it() {
        let mut compared = 0;
        for (id, mut root, recorded) in recorded("new-format") {
            let stored = root.clone();
            fill(root.as_object_mut().unwrap());
            let named = read_filled(&["loreBookToken", "modules"], |names| Ok::<_, ()>(names.iter()
                .filter_map(|name| Some(((*name).to_owned(), stored.get(name)?.clone()))).collect::<Map<_, _>>().into())).unwrap();
            assert_eq!((&named["loreBookToken"], &named["modules"]), (&root["loreBookToken"], &root["modules"]), "{id}");
            if recorded["loreBookToken"].is_number() { assert_eq!(root["loreBookToken"], recorded["loreBookToken"], "{id}"); }
            let modules: Vec<_> = array(&root["modules"]).iter().filter(|module| !module.is_null()).collect();
            assert_eq!(json!(modules), recorded["modules"], "{id}");
            compared += 1;
        }
        assert!(compared > 15, "{compared}");
    }

    // The preset names no model and no provider, and the root holds others.
    #[test]
    fn a_preset_without_models_takes_the_recorded_defaults() {
        let settings = |text: &str| -> Value {
            let cases: Value = serde_json::from_str(text).unwrap();
            cases["cases"].as_array().unwrap().iter().find(|case| case["id"] == "preset-without-models").unwrap().clone()
        };
        let case = settings(include_str!("../../../tests/fixtures/rust-core/prompt/settings.cases.json"));
        let recorded = settings(include_str!("../../../tests/fixtures/rust-core/prompt/settings.expected.json"));
        let mut database = database(&json!({"root": case["root"], "preset": case["preset"]}));
        database["botPresets"][0].as_object_mut().unwrap().remove("subModel");
        let (_directory, mut store, intent) = library(&database);
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        assert_eq!(snapshot.root["subModel"], "root-sub-model");
        let effective = &recorded["result"]["effective"];
        let db = effective_settings(&snapshot).unwrap();
        assert_eq!(aux_request::model_id("submodel", &snapshot, &db), &effective["subModel"]["value"]);
        assert_eq!(aux_request::model_id("model", &snapshot, &db), &effective["aiModel"]["value"]);
        assert_eq!(PluginProvider::current_name(&snapshot.preset), effective["currentPluginProvider"]["value"]);
    }

    // The first stored value cannot be loaded. TypeScript stops there, so only the settings beside it are checked.
    #[test]
    fn a_value_that_cannot_be_loaded_stays_and_the_other_settings_get_their_defaults() {
        let mut root = json!({"google": "text", "requestRetrys": 5});
        fill(root.as_object_mut().unwrap());
        assert_eq!((&root["google"], &root["requestRetrys"], &root["sdSteps"]), (&json!("text"), &json!(5), &json!(30)));
    }
}
