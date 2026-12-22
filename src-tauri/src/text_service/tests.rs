use super::cbs::{evaluate, EvaluatedText, TextCbsReply, TextCbsRequest};
use super::records::Stored;
use super::*;
use crate::persistent_store::generation::preparation_tests::stored;
use crate::persistent_store::PersistentStore;
use risunest_ir::rng::Tape;
use serde_json::{json, Value as Json};

impl Stored for PersistentStore {
    fn read<T>(&mut self, read: impl FnOnce(&mut PersistentStore) -> Result<T, DisplayReadError>) -> Result<T, DisplayReadError> {
        read(self)
    }
}

// The CBS engine recurses deeply in debug builds.
fn on_stack(test: impl FnOnce() + Send + 'static) {
    let handle = std::thread::Builder::new().stack_size(STACK_BYTES).spawn(test).unwrap();
    if let Err(panic) = handle.join() { std::panic::resume_unwind(panic) }
}

fn database() -> Json {
    json!({
        "username": "Root name",
        "personas": [{"id": "persona", "name": "Mina", "icon": "", "personaPrompt": "Prompt of {{user}}", "note": ""},
            {"id": "bound", "name": "Bound", "icon": "", "personaPrompt": "Bound prompt", "note": ""}],
        "selectedPersona": "persona",
        "botPresets": [{"id": "preset", "name": "Preset", "mainPrompt": "Main {{char}}", "maxContext": 1234, "aiModel": "gpt-4o"}],
        "botPresetsId": "preset",
        "globalChatVariables": {"toggle_a": "on"},
        "modules": [],
        "characters": [{
            "type": "character", "chaId": "character", "name": "Aster", "firstMessage": "Hello {{user}}", "desc": "Calm",
            "defaultVariables": "mood=quiet", "chatPage": 0,
            "chats": [{
                "id": "conversation", "name": "Chat", "note": "", "localLore": [], "scriptstate": {"$level": "3"},
                "message": [
                    {"role": "user", "data": "first", "chatId": "m0", "time": 1000},
                    {"role": "char", "data": "second", "chatId": "m1", "time": 2000},
                    {"role": "user", "data": "third", "chatId": "m2", "time": 3000},
                ],
            }],
        }],
    })
}

fn request(target: Json, texts: Json) -> TextCbsRequest {
    serde_json::from_value(json!({
        "target": target, "texts": texts,
        "host": {"viewportWidth": 800, "viewportHeight": 600, "browserLanguage": "en-US", "appVersion": "1.0.0", "currentTime": 10000.0,
            "timeZone": {"transitions": [[-1000, 0]], "end": 100000}},
    })).unwrap()
}

fn target() -> Json { json!({"characterId": "character", "conversationId": "conversation", "presetId": "preset"}) }

fn unsaved(values: Json) -> Json {
    let mut target = target();
    target["unsaved"] = json!(values.to_string());
    target
}

fn run(store: &mut PersistentStore, request: &TextCbsRequest, draws: Vec<f64>) -> Result<TextCbsReply, TextFailure> {
    attempt(request.target.revision.is_some(), |budget| evaluate(store, request, Tape::new(draws.clone()), budget))
}

fn texts(reply: Result<TextCbsReply, TextFailure>) -> Vec<EvaluatedText> {
    match reply { Ok(TextCbsReply::Texts { texts, .. }) => texts, other => panic!("{other:?}") }
}

fn strings(reply: Result<TextCbsReply, TextFailure>) -> Vec<String> {
    texts(reply).into_iter().map(|text| match text.text { WireText::Text(text) => text, units => panic!("{units:?}") }).collect()
}

#[test]
fn a_text_reads_stored_records_and_unsaved_values_replace_them() {
    on_stack(|| {
        let (_directory, mut store, _) = stored(&database());
        let text = json!([{"text": "{{user}}|{{char}}|{{mainprompt}}|{{maxcontext}}|{{persona}}|{{getvar::level}}|{{getvar::mood}}|{{getglobalvar::toggle_a}}"}]);
        assert_eq!(strings(run(&mut store, &request(target(), text.clone()), vec![])),
            ["Mina|Aster|Main Aster|1234|Prompt of Mina|3|quiet|on"]);
        let edited = unsaved(json!({
            "settings": {"username": "Typed", "mainPrompt": "Edited", "maxContext": 9, "globalChatVariables": {"toggle_a": "off"}},
            "character": {"nickname": "Nick"}, "conversation": {"scriptstate": {"$level": 4, "$mood": "loud"}},
        }));
        assert_eq!(strings(run(&mut store, &request(edited, text.clone()), vec![])), ["Typed|Nick|Edited|9|Prompt of Typed|4|loud|off"]);
        // A bound persona wins over the unsaved root name, and a persona the page chose wins over both.
        let bound = json!({"settings": {"username": "Typed"}, "conversation": {"bindedPersona": "bound"}});
        assert_eq!(strings(run(&mut store, &request(unsaved(bound.clone()), json!([{"text": "{{user}} {{persona}}"}])), vec![])), ["Bound Bound prompt"]);
        let mut chosen = bound;
        chosen["userName"] = json!("Chosen");
        assert_eq!(strings(run(&mut store, &request(unsaved(chosen), json!([{"text": "{{user}} {{persona}}"}])), vec![])), ["Chosen Bound prompt"]);
    });
}

#[test]
fn a_text_without_a_character_reads_settings_only() {
    on_stack(|| {
        let (_directory, mut store, _) = stored(&database());
        let texts = json!([{"text": "{{user}} {{char}}", "charaName": "Named"}]);
        assert_eq!(strings(run(&mut store, &request(json!({}), texts), vec![])), ["Mina Named"]);
    });
}

#[test]
fn history_beyond_the_read_rows_is_loaded_and_repeats_the_same_draws() {
    on_stack(|| {
        let (_directory, mut store, _) = stored(&database());
        let texts = json!([{"text": "{{random::a::b}}{{lastmessage}}"}, {"text": "{{random::a::b}} {{previoususerchat}}", "index": 1}, {"text": "{{random::a::b}}"}]);
        assert_eq!(strings(run(&mut store, &request(target(), texts), vec![0.0, 0.9, 0.1])), ["athird", "b first", "a"]);
        let appended = unsaved(json!({"messages": [[0, {"role": "user", "data": "changed"}], [3, {"role": "char", "data": "new"}]]}));
        let texts = json!([{"text": "{{lastmessage}} {{lastmessageid}}"}, {"text": "{{previoususerchat}}", "index": 1}]);
        assert_eq!(strings(run(&mut store, &request(appended, texts), vec![])), ["new 3", "changed"]);
    });
}

#[test]
fn writes_come_back_in_order_and_reach_later_texts_but_not_the_store() {
    on_stack(|| {
        let (_directory, mut store, _) = stored(&database());
        let texts_in = json!([{"text": "{{setvar::a::1}}{{addvar::level::2}}", "runVar": true}, {"text": "{{getvar::a}}{{getvar::level}}"}]);
        let evaluated = texts(run(&mut store, &request(target(), texts_in), vec![]));
        let wire = |text: &str| WireText::Text(text.to_owned());
        assert_eq!(evaluated[0].writes, [(wire("a"), Some(wire("1"))), (wire("level"), Some(wire("5")))]);
        assert_eq!((&evaluated[1].text, &evaluated[1].writes[..], &evaluated[1].reads[..], evaluated[1].untracked),
            (&wire("15"), &[][..], &[wire("a"), wire("level")][..], false));
        assert_eq!(strings(run(&mut store, &request(target(), json!([{"text": "{{getvar::a}}"}])), vec![])), ["null"]);
    });
}

#[test]
fn a_locale_time_asks_the_page_for_its_strings() {
    on_stack(|| {
        let (_directory, mut store, _) = stored(&database());
        let asked = run(&mut store, &request(target(), json!([{"text": "x"}, {"text": "{{messagetime}}", "index": 1}])), vec![]);
        assert_eq!(asked, Ok(TextCbsReply::MessageTimes { message_times: vec![(1, 2000.0)] }));
        let texts = json!([{"text": "{{messagetime}} {{messagedate}}", "index": 1, "messageTime": {"timestamp": 2000.0, "date": "D", "time": "T"}}]);
        assert_eq!(strings(run(&mut store, &request(target(), texts), vec![])), ["T D"]);
    });
}

#[test]
fn a_pinned_revision_the_store_has_left_is_stale() {
    on_stack(|| {
        let (_directory, mut store, _) = stored(&database());
        let mut pinned = target();
        pinned["revision"] = json!(store.revision().unwrap() - 1);
        let failure = |target: Json, store: &mut PersistentStore| run(store, &request(target, json!([{"text": "{{user}}"}])), vec![]).unwrap_err();
        assert_eq!(failure(pinned, &mut store).code, "stale");
        assert_eq!(failure(json!({"characterId": "absent"}), &mut store), TextFailure { code: "missing", name: Some("character".into()) });
    });
}
