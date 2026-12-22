//! Throwaway probe of the resource limits of the text service. Never merged.

use super::cbs::{evaluate, TextCbsReply, TextCbsRequest};
use super::display::TextDisplayRequest;
use super::tests::on_stack;
use super::*;
use crate::persistent_store::generation::preparation_tests::stored;
use crate::persistent_store::PersistentStore;
use crate::render_display_cbs::history::shared;
use risunest_ir::rng::Tape;
use serde_json::{json, Value as Json};

fn assets(count: usize) -> Json {
    Json::Array((0..count).map(|index| json!([format!("asset_{index:06}"), format!("assets/{index:064x}.png"), "png"])).collect())
}

fn library(assets: Json, module_assets: Json, messages: Json) -> Json {
    json!({
        "username": "Root name", "personas": [{"id": "persona", "name": "Mina", "icon": "", "personaPrompt": "", "note": ""}],
        "selectedPersona": "persona", "botPresets": [{"id": "preset", "name": "Preset", "mainPrompt": "Main", "maxContext": 1234, "aiModel": "gpt-4o"}],
        "botPresetsId": "preset", "globalChatVariables": {}, "enabledModules": ["module"],
        "modules": [{"id": "module", "name": "Module", "description": "", "assets": module_assets}],
        "characters": [{"type": "character", "chaId": "character", "name": "Aster", "firstMessage": "Hello", "desc": "Calm", "chatPage": 0,
            "additionalAssets": assets,
            "chats": [{"id": "conversation", "name": "Chat", "note": "", "localLore": [], "message": messages}]}],
    })
}

fn rows(count: usize, size: usize) -> Json {
    Json::Array((0..count).map(|index| json!({"role": if index % 2 == 0 { "user" } else { "char" }, "data": "x".repeat(size),
        "chatId": format!("m{index}"), "time": 1000})).collect())
}

fn host() -> Json {
    json!({"viewportWidth": 800, "viewportHeight": 600, "browserLanguage": "en-US", "appVersion": "1.0.0", "currentTime": 10000.0,
        "timeZone": {"transitions": [[-1000, 0]], "end": 100000}})
}

fn target() -> Json { json!({"characterId": "character", "conversationId": "conversation", "presetId": "preset"}) }

fn cbs(store: &mut PersistentStore, target: Json, text: &str, index: i64) -> Result<(), TextFailure> {
    let request: TextCbsRequest = serde_json::from_value(json!({"target": target, "texts": [{"text": text, "index": index}], "host": host()})).unwrap();
    match attempt(false, |budget| evaluate(store, &request, Tape::new(vec![]), budget))? {
        TextCbsReply::Texts { .. } => Ok(()),
        other => panic!("{other:?}"),
    }
}

fn probe(name: &'static str, run: impl Fn(usize) -> Result<(), TextFailure> + Send + 'static, counts: &'static [usize]) {
    on_stack(move || {
        let outcomes: Vec<_> = counts.iter().map(|count| (*count, run(*count))).collect();
        println!("BOUNDS {name}: {outcomes:?}");
        assert!(outcomes.iter().all(|(_, outcome)| outcome.is_ok()), "{name}: {outcomes:?}");
    });
}

#[test]
fn bounds_probe_saved_character_assets() {
    probe("saved character assets", |count| {
        let (_directory, mut store, _) = stored(&library(assets(count), json!([]), rows(3, 10)));
        cbs(&mut store, target(), "{{char}}", 1)
    }, &[5_000, 20_000, 50_000, 100_000]);
}

#[test]
fn bounds_probe_unsaved_character_assets() {
    probe("unsaved character assets", |count| {
        let (_directory, mut store, _) = stored(&library(assets(count), json!([]), rows(3, 10)));
        let mut target = target();
        target["unsaved"] = json!(json!({"character": {"name": "Aster", "additionalAssets": assets(count)}}).to_string());
        cbs(&mut store, target, "{{char}}", 1)
    }, &[5_000, 20_000, 50_000, 100_000]);
}

#[test]
fn bounds_probe_module_assets() {
    probe("module assets", |count| {
        let (_directory, mut store, _) = stored(&library(json!([]), assets(count), rows(3, 10)));
        cbs(&mut store, target(), "{{char}}", 1)
    }, &[5_000, 20_000, 50_000, 100_000]);
}

#[test]
fn bounds_probe_history() {
    probe("history of 1000 characters a message", |count| {
        let (_directory, mut store, _) = stored(&library(json!([]), json!([]), rows(count, 1000)));
        cbs(&mut store, target(), "{{previoususerchat}}", count as i64 - 1)
    }, &[2_000, 10_000, 20_000, 40_000]);
}

fn display(index: usize, plugin: usize) -> TextDisplayRequest {
    let mut host = host();
    host["tauri"] = json!(true);
    serde_json::from_value(json!({
        "context": {"characterId": "character", "conversationId": "conversation", "presetId": "preset", "totalMessages": 12, "index": index},
        "host": host, "text": "a dog", "live": true, "scripts": {"regexExcluded": false, "displayRecovery": false, "pluginEditDisplay": plugin},
    })).unwrap()
}

#[test]
fn bounds_probe_display_assets() {
    probe("display pass, character assets", |count| {
        let (_directory, store, _) = stored(&library(assets(count), json!([]), rows(12, 10)));
        let (sessions, store) = (RenderDisplaySessions::default(), shared(store).1);
        display::start(&sessions, &store, &display(1, 0)).map(|_| ()).map_err(TextFailure::from)
    }, &[5_000, 20_000, 50_000, 100_000]);
}

#[test]
fn bounds_probe_twelve_rows_wait_for_a_plugin() {
    on_stack(|| {
        let (_directory, store, _) = stored(&library(json!([]), json!([]), rows(12, 10)));
        let (sessions, store) = (RenderDisplaySessions::default(), shared(store).1);
        let waiting: Vec<_> = (0..12).map(|index| display::start(&sessions, &store, &display(index, 1)).unwrap().session.unwrap()).collect();
        let outcomes: Vec<_> = waiting.iter().map(|session| {
            let answer = serde_json::from_value(json!({"kind": "plugin", "text": "a cat"})).unwrap();
            display::resume(&sessions, *session, answer).map(|_| ()).map_err(TextFailure::from)
        }).collect();
        println!("BOUNDS waiting rows: {outcomes:?}");
        assert!(outcomes.iter().all(Result::is_ok), "{outcomes:?}");
    });
}
