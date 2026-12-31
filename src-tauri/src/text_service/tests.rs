use super::cbs::{evaluate, EvaluatedText, TextCbsReply, TextCbsRequest};
use super::display::TextDisplayRequest;
use super::limits;
use super::lore::{TextLoreReply, TextLoreRequest};
use super::markdown::TextMarkdownRequest;
use super::scripts::{TextScriptsReply, TextScriptsRequest};
use super::*;
use crate::persistent_store::{generation::preparation_tests::stored, tests::damage_field};
use crate::persistent_store::PersistentStore;
use crate::render_display_cbs::history::{shared, StoreAccess};
use risunest_ir::rng::Tape;
use serde_json::{json, Value as Json};
use std::sync::{atomic::{AtomicUsize, Ordering}, Mutex};

/// `database` in a store that the evaluations read as the app does.
fn opened(database: &Json) -> (tempfile::TempDir, Arc<Mutex<PersistentStore>>, StoreAccess) {
    let (directory, store, _) = stored(database);
    let (store, access) = shared(store);
    (directory, store, access)
}

// The CBS engine recurses deeply in debug builds.
pub(super) fn on_stack(test: impl FnOnce() + Send + 'static) {
    let handle = std::thread::Builder::new().stack_size(STACK_BYTES).spawn(test).unwrap();
    if let Err(panic) = handle.join() { std::panic::resume_unwind(panic) }
}

fn database() -> Json {
    json!({
        "username": "Root name",
        "personas": [{"id": "persona", "name": "Mina", "icon": "", "personaPrompt": "Prompt of {{user}}", "note": ""},
            {"id": "bound", "name": "Bound", "icon": "", "personaPrompt": "Bound prompt", "note": ""}],
        "selectedPersona": "persona",
        "botPresets": [{"id": "preset", "name": "Preset", "mainPrompt": "Main {{char}}", "maxContext": 1234, "aiModel": "gpt-4o",
            "customPromptTemplateToggle": "b=Unset"}],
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

fn host() -> Json {
    json!({"viewportWidth": 800, "viewportHeight": 600, "browserLanguage": "en-US", "appVersion": "1.0.0", "currentTime": 10000.0,
        "timeZone": {"transitions": [[-1000, 0]], "end": 100000}})
}

fn request(target: Json, texts: Json) -> TextCbsRequest {
    serde_json::from_value(json!({"target": target, "texts": texts, "host": host()})).unwrap()
}

fn target() -> Json { json!({"characterId": "character", "conversationId": "conversation", "presetId": "preset"}) }

fn unsaved(values: Json) -> Json {
    let mut target = target();
    target["unsaved"] = json!(values.to_string());
    target
}

fn run(store: &StoreAccess, request: &TextCbsRequest, draws: Vec<f64>) -> Result<TextCbsReply, TextFailure> {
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
        let (_directory, _, store) = opened(&database());
        let text = json!([{"text": "{{user}}|{{char}}|{{mainprompt}}|{{maxcontext}}|{{persona}}|{{getvar::level}}|{{getvar::mood}}|{{getglobalvar::toggle_a}}"}]);
        assert_eq!(strings(run(&store, &request(target(), text.clone()), vec![])),
            ["Mina|Aster|Main Aster|1234|Prompt of Mina|3|quiet|on"]);
        let edited = unsaved(json!({
            "settings": {"username": "Typed", "mainPrompt": "Edited", "maxContext": 9, "globalChatVariables": {"toggle_a": "off"}},
            "character": {"nickname": "Nick"}, "conversation": {"scriptstate": {"$level": 4, "$mood": "loud"}},
        }));
        assert_eq!(strings(run(&store, &request(edited, text.clone()), vec![])), ["Typed|Nick|Edited|9|Prompt of Typed|4|loud|off"]);
        let toggles = json!([{"text": "{{getglobalvar::toggle_b}}|{{getglobalvar::toggle_c}}|{{getglobalvar::toggle_d}}"}]);
        assert_eq!(strings(run(&store, &request(target(), toggles.clone()), vec![])), ["0|null|null"]);
        let defined = unsaved(json!({"settings": {"customPromptTemplateToggle": "c=Typed"}, "character": {"customModuleToggle": "d=Own=select=x,y"}}));
        assert_eq!(strings(run(&store, &request(defined, toggles), vec![])), ["null|0|0"]);
        // A bound persona wins over the unsaved root name, and a persona the page chose wins over both.
        let bound = json!({"settings": {"username": "Typed"}, "conversation": {"bindedPersona": "bound"}});
        assert_eq!(strings(run(&store, &request(unsaved(bound.clone()), json!([{"text": "{{user}} {{persona}}"}])), vec![])), ["Bound Bound prompt"]);
        let mut chosen = bound;
        chosen["userName"] = json!("Chosen");
        assert_eq!(strings(run(&store, &request(unsaved(chosen), json!([{"text": "{{user}} {{persona}}"}])), vec![])), ["Chosen Bound prompt"]);
    });
}

#[test]
fn an_evaluation_reads_no_field_that_its_engine_does_not_use() {
    on_stack(|| {
        let mut library = database();
        let large = json!("x".repeat(32 * 1024));
        for record in ["", "/botPresets/0", "/characters/0"] { library.pointer_mut(record).unwrap()["unnamed"] = large.clone(); }
        library["characters"][0]["chats"][0]["hypaV3Data"] = json!({"summaries": [{"text": "Kept."}]});
        library["characters"][0]["globalLore"] = json!([{"key": "third", "comment": "", "content": "Lore {{getvar::level}}", "mode": "normal",
            "insertorder": 1, "alwaysActive": true, "secondkey": "", "selective": false}]);
        let (_directory, damaged, store) = opened(&library);
        let damage = |field| damage_field(&damaged.lock().unwrap(), field);
        assert_eq!((damage("unnamed"), damage("hypaV3Data")), (3, 1), "each has a row of its own");
        assert_eq!(strings(run(&store, &request(target(), json!([{"text": "{{getvar::level}} {{lastmessage}}"}])), vec![])), ["3 third"]);
        let scripted = run_scripts(&store, json!([script("dog", "{{getvar::level}}")]), "a dog", 1);
        assert!(matches!(&scripted, Ok(TextScriptsReply::Text { text: WireText::Text(text), .. }) if text == "a 3"), "{scripted:?}");
        let lore = run_lore(&store, target(), json!(null), vec![]);
        assert!(matches!(&lore, Ok(TextLoreReply::Count { count, .. }) if count.len() == 1), "{lore:?}");
    });
}

#[test]
fn a_text_without_a_character_reads_settings_only() {
    on_stack(|| {
        let (_directory, _, store) = opened(&database());
        let texts = json!([{"text": "{{user}} {{char}}", "charaName": "Named"}]);
        assert_eq!(strings(run(&store, &request(json!({}), texts), vec![])), ["Mina Named"]);
    });
}

#[test]
fn texts_that_read_messages_draw_each_value_once() {
    on_stack(|| {
        let (_directory, _, store) = opened(&database());
        let texts = json!([{"text": "{{random::a::b}}{{lastmessage}}"}, {"text": "{{random::a::b}} {{previoususerchat}}", "index": 1}, {"text": "{{random::a::b}}"}]);
        assert_eq!(strings(run(&store, &request(target(), texts), vec![0.0, 0.9, 0.1])), ["athird", "b first", "a"]);
    });
}

#[test]
fn writes_come_back_in_order_and_reach_later_texts_but_not_the_store() {
    on_stack(|| {
        let (_directory, _, store) = opened(&database());
        let texts_in = json!([{"text": "{{setvar::a::1}}{{addvar::level::2}}", "runVar": true}, {"text": "{{getvar::a}}{{getvar::level}}"}]);
        let evaluated = texts(run(&store, &request(target(), texts_in), vec![]));
        let wire = |text: &str| WireText::Text(text.to_owned());
        assert_eq!(evaluated[0].writes, [(wire("a"), Some(wire("1"))), (wire("level"), Some(wire("5")))]);
        assert_eq!((&evaluated[1].text, &evaluated[1].writes[..], &evaluated[1].reads[..], evaluated[1].untracked),
            (&wire("15"), &[][..], &[wire("a"), wire("level")][..], false));
        assert_eq!(strings(run(&store, &request(target(), json!([{"text": "{{getvar::a}}"}])), vec![])), ["null"]);
    });
}

#[test]
fn a_locale_time_asks_the_page_for_its_strings() {
    on_stack(|| {
        let (_directory, _, store) = opened(&database());
        let asked = run(&store, &request(target(), json!([{"text": "x"}, {"text": "{{messagetime}}", "index": 1}])), vec![]);
        assert_eq!(asked, Ok(TextCbsReply::MessageTimes { message_times: vec![(1, 2000.0)] }));
        let texts = json!([{"text": "{{messagetime}} {{messagedate}}", "index": 1, "messageTime": {"timestamp": 2000.0, "date": "D", "time": "T"}}]);
        assert_eq!(strings(run(&store, &request(target(), texts), vec![])), ["T D"]);
    });
}

#[test]
fn a_pinned_revision_the_store_has_left_or_a_busy_store_is_stale() {
    on_stack(|| {
        let (_directory, opened, store) = opened(&database());
        let mut pinned = target();
        pinned["revision"] = json!(opened.lock().unwrap().revision().unwrap() - 1);
        let failure = |target: Json, store: &StoreAccess| run(store, &request(target, json!([{"text": "{{user}}"}])), vec![]).unwrap_err();
        assert_eq!(failure(pinned, &store).code, "stale");
        // The store is held from the first read on, or from the one of the messages on.
        for free in [0, 1] {
            let (open, reads) = (store.clone(), AtomicUsize::new(0));
            let held: StoreAccess = Arc::new(move |read| {
                if reads.fetch_add(1, Ordering::Relaxed) < free { open(read) } else { Err(DisplayReadError::Store(StoreError::CommitBusy)) }
            });
            assert_eq!(run(&held, &request(target(), json!([{"text": "{{lastmessage}}"}])), vec![]).unwrap_err().code, "stale");
        }
        assert_eq!(failure(json!({"characterId": "absent"}), &store), TextFailure { code: "missing", name: Some("character".into()) });
    });
}

#[test]
fn an_evaluation_starts_again_when_the_store_drops_the_revision_under_it() {
    on_stack(|| {
        let (_directory, opened, store) = opened(&database());
        let revision = opened.lock().unwrap().revision().unwrap();
        // The second read of the store is the one of the messages.
        let dropping = |store: &StoreAccess| -> StoreAccess {
            let (store, reads) = (store.clone(), AtomicUsize::new(0));
            Arc::new(move |read| store(&mut |store| {
                if reads.fetch_add(1, Ordering::Relaxed) == 1 { store.release_all_revision_leases()?; }
                read(store)
            }))
        };
        let texts = json!([{"text": "{{lastmessage}}"}]);
        assert_eq!(strings(run(&dropping(&store), &request(target(), texts.clone()), vec![])), ["third"]);
        let mut pinned = target();
        pinned["revision"] = json!(revision);
        assert_eq!(run(&dropping(&store), &request(pinned, texts), vec![]).unwrap_err().code, "stale");
        // A rule that reads a message then is not left out as one that fails.
        let mut data = database();
        data["characters"][0]["customscript"] = json!([script("dog", "{{lastmessage}}")]);
        let (_directory, _, store) = self::opened(&data);
        let store = dropping(&store);
        let scripts: TextScriptsRequest = serde_json::from_value(json!({"target": target(), "host": host(), "text": "a dog", "index": 2})).unwrap();
        let reply = attempt(false, |budget| scripts::run(&store, &scripts, Tape::new(vec![]), budget)).unwrap();
        assert!(matches!(reply, TextScriptsReply::Text { text: WireText::Text(ref text), .. } if text == "a third"), "{reply:?}");
    });
}

/// A text that names one message costs the same however long the conversation is and wherever the message is in it.
#[test]
fn an_evaluation_loads_the_messages_it_names() {
    on_stack(|| {
        let peaks = |messages: usize| -> Vec<usize> {
            let mut data = database();
            data["characters"][0]["globalLore"] = json!([{"key": "message", "secondkey": "", "comment": "", "content": "Lore", "mode": "normal",
                "insertorder": 1, "alwaysActive": false, "selective": false}]);
            data["characters"][0]["customscript"] = json!([script("dog", "{{previouscharchat}}{{previouschatlog::30}}"), script("absent", "@@repeat_back end")]);
            data["characters"][0]["chats"][0]["message"] = (0..messages).map(|index| json!({
                "role": if index % 2 == 0 { "user" } else { "char" }, "data": format!("message {index:06} {}", "x".repeat(200)), "chatId": format!("m{index:06}"),
            })).collect();
            let (_directory, _, store) = opened(&data);
            let last = messages as i64 - 1;
            let peak = |read: &dyn Fn(&Budget) -> String, expected: usize| {
                let budget = Budget::new(limits(), Arc::default()).unwrap();
                let found = read(&budget);
                assert!(found.contains(&format!("message {expected:06}")) || found.contains("Lore"), "{found}");
                budget.peak_bytes()
            };
            let cbs = request(target(), json!([{"text": "{{previoususerchat}}", "index": last}, {"text": "{{previoususerchat}}", "index": last - 100},
                {"text": "{{previouschatlog::30}}", "index": last}]));
            let scripts: TextScriptsRequest = serde_json::from_value(json!({"target": target(), "host": host(), "text": "a dog", "index": last})).unwrap();
            let lore: TextLoreRequest = serde_json::from_value(json!({"target": target(), "host": host()})).unwrap();
            vec![
                peak(&|budget| format!("{:?}", evaluate(&store, &cbs, Tape::new(vec![]), budget)), messages - 2),
                peak(&|budget| format!("{:?}", scripts::run(&store, &scripts, Tape::new(vec![]), budget)), messages - 3),
                peak(&|budget| format!("{:?}", lore::run(&store, &lore, Tape::new(vec![]), budget)), messages),
            ]
        };
        assert_eq!(peaks(300), peaks(600));
    });
}

#[test]
fn texts_read_a_long_conversation_as_often_as_they_name_it() {
    on_stack(|| {
        let mut data = database();
        data["characters"][0]["chats"][0]["message"][0]["extra"] = json!(vec![0; 100_000]);
        let (_directory, _, store) = opened(&data);
        let all = json!(vec![json!({"text": "{{arraylength::{{history}}}}"}); 12]);
        assert_eq!(strings(run(&store, &request(target(), all), vec![])), ["4"; 12]);
    });
}

/// The lists of a library as the store has them, or as the page sends them with its unsaved changes. A text that lists
/// no asset costs the same however long they are.
#[test]
fn long_asset_lists_are_read_from_the_store_and_the_page_only_by_a_text_that_lists_them() {
    on_stack(|| {
        let numbered = |name: &str, count: usize| -> Json {
            (0..count).map(|at| json!([format!("{name} {at:06}"), format!("{name}/{at:06}.png"), "png"])).collect()
        };
        let peaks = |count: usize, given: bool| -> Vec<usize> {
            let modules = |assets: Json| json!([{"id": "module", "name": "Module", "description": "", "namespace": "space", "assets": assets}]);
            let mut emotions = numbered("emotion", count);
            emotions[5] = json!(["Emotion 000009", "other case", "png"]);
            emotions[11] = json!(["emotion 000009", "later", "png"]);
            let (stored_count, mut target) = if given { (1, unsaved(json!({
                "settings": {"modules": modules(numbered("module", count))},
                "character": {"additionalAssets": numbered("asset", count), "emotionImages": emotions},
            }))) } else { (count, target()) };
            let mut data = database();
            data["modules"] = modules(numbered("module", stored_count));
            data["enabledModules"] = json!(["module"]);
            data["characters"][0]["additionalAssets"] = numbered("asset", stored_count);
            data["characters"][0]["emotionImages"] = if given { numbered("emotion", 1) } else { emotions };
            data["characters"][0]["customscript"] = json!([script("dog", "@@emo emotion 000009"), script("dog", "@@emo absent")]);
            let (_directory, _, store) = opened(&data);
            target["presetId"] = Json::Null;
            let measure = |read: &dyn Fn(&Budget) -> String| {
                let budget = Budget::new(limits(), Arc::default()).unwrap();
                (read(&budget), budget.peak_bytes())
            };
            let lists = request(target.clone(), json!([{"text": "{{assetlist}}"}, {"text": "{{emotionlist}}"}, {"text": "{{moduleassetlist::space}}"}]));
            let listed = strings(run(&store, &lists, vec![]));
            for (list, (first, last)) in listed.iter().zip([("asset 000000", "asset"), ("emotion 000000", "emotion"), ("module 000000", "module")]) {
                let names: Vec<String> = serde_json::from_str(list).unwrap();
                assert_eq!((names.len(), names[0].as_str(), names[count - 1].clone()), (count, first, format!("{last} {:06}", count - 1)));
            }
            let cbs = request(target.clone(), json!([{"text": "{{user}} {{char}}"}]));
            let scripts: TextScriptsRequest = serde_json::from_value(json!({"target": target.clone(), "host": host(), "text": "a dog", "index": 2})).unwrap();
            let lore: TextLoreRequest = serde_json::from_value(json!({"target": target, "host": host()})).unwrap();
            let (_, cbs) = measure(&|budget| format!("{:?}", evaluate(&store, &cbs, Tape::new(vec![]), budget).unwrap()));
            let (scripted, scripts) = measure(&|budget| serde_json::to_string(&scripts::run(&store, &scripts, Tape::new(vec![]), budget).unwrap()).unwrap());
            // `@@emo` takes the first image of exactly that name.
            assert!(scripted.contains(r#""emotions":[["emotion 000009","emotion/000009.png"]]"#), "{scripted}");
            let (_, lore) = measure(&|budget| format!("{:?}", lore::run(&store, &lore, Tape::new(vec![]), budget).unwrap()));
            vec![cbs, scripts, lore]
        };
        for given in [false, true] { assert_eq!(peaks(400, given), peaks(800, given), "given {given}"); }
    });
}

#[test]
fn unsaved_message_edits_apply_in_order_over_the_stored_messages() {
    on_stack(|| {
        let (_directory, _, store) = opened(&database());
        let texts = json!([{"text": "{{lastmessage}} {{lastmessageid}}"}, {"text": "{{previoususerchat}}", "index": 1}]);
        let row = |role: &str, data: &str| json!({"role": role, "data": data});
        let edited = |messages: Json| strings(run(&store, &request(unsaved(json!({"messages": messages})), texts.clone()), vec![]));
        assert_eq!(edited(json!([
            {"start": 0, "deleteCount": 1, "messages": [row("user", "changed")]}, {"start": 3, "deleteCount": 0, "messages": [row("char", "new")]},
        ])), ["new 3", "changed"]);
        // The second edit counts from the messages the first one left.
        assert_eq!(edited(json!([
            {"start": 1, "deleteCount": 2, "messages": []}, {"start": 1, "deleteCount": 0, "messages": [row("char", "added")]},
        ])), ["added 1", "first"]);
        assert_eq!(edited(json!([{"start": 0, "deleteCount": null, "messages": [row("user", "a"), row("char", "b")]}])), ["b 1", "a"]);
    });
}

fn script(find: &str, replacement: &str) -> Json { json!({"comment": "", "in": find, "out": replacement, "type": "editprocess"}) }

fn run_scripts(store: &StoreAccess, scripts: Json, text: &str, index: i64) -> Result<TextScriptsReply, TextFailure> {
    let request: TextScriptsRequest = serde_json::from_value(json!({
        "target": unsaved(json!({"character": {"customscript": scripts, "emotionImages": [["happy", "image"]]}})),
        "host": host(), "text": text, "index": index,
    })).unwrap();
    attempt(false, |budget| scripts::run(store, &request, Tape::new(vec![]), budget))
}

#[test]
fn process_scripts_return_the_text_with_the_edits_and_emotions_of_their_actions() {
    on_stack(|| {
        let (_directory, _, store) = opened(&database());
        let wire = |text: &str| WireText::Text(text.to_owned());
        let rules = json!([script("cat", "{{char}}"), script("smile", "@@emo happy"), script("!", "@@inject"), script("ir", "@@repeat_back end")]);
        let reply = run_scripts(&store, rules, "cat smile!", 2);
        let Ok(TextScriptsReply::Text { text, edits, emotions, skipped, .. }) = reply else { panic!("{reply:?}") };
        assert_eq!((text, edits, emotions, skipped),
            (wire("Aster smileir"), vec![(2, wire("Aster smile!"))], vec![(wire("happy"), wire("image"))], false));
        // The first user message has none before it, so the greeting is searched.
        let reply = run_scripts(&store, json!([script("H\\w+", "@@repeat_back start")]), "x", 0);
        assert!(matches!(&reply, Ok(TextScriptsReply::Text { text, .. }) if *text == wire("Hellox")), "{reply:?}");
    });
}

#[test]
fn rules_past_the_memory_of_an_evaluation_apply_from_the_store_and_the_page() {
    on_stack(|| {
        let rules = |pattern: &str, out: &str| json!([script("no cat", &"x".repeat(2 << 20)), script(pattern, out)]);
        let mut data = database();
        data["botPresets"][0]["regex"] = rules("cat", "dog");
        data["characters"][0]["customscript"] = rules("dog", "bird");
        let (_directory, _, store) = opened(&data);
        let run = |target: Json| {
            let request: TextScriptsRequest = serde_json::from_value(json!({"target": target, "host": host(), "text": "cat"})).unwrap();
            let budget = Budget::new(risunest_ir::Limits { max_owned_bytes: 1 << 20, ..limits() }, Arc::default()).unwrap();
            let reply = scripts::run(&store, &request, Tape::new(vec![]), &budget).map_err(TextFailure::from);
            let Ok(TextScriptsReply::Text { text: WireText::Text(text), .. }) = &reply else { panic!("{reply:?}") };
            text.clone()
        };
        assert_eq!(run(target()), "bird");
        assert_eq!(run(unsaved(json!({"character": {"customscript": rules("dog", "fish")}}))), "fish");
        assert_eq!(run(unsaved(json!({"settings": {"presetRegex": rules("cat", "frog")}}))), "frog");
    });
}

#[test]
fn the_page_can_run_the_triggers_and_the_scripts_of_a_text_without_a_message_apart() {
    on_stack(|| {
        let mut data = database();
        data["botPresets"][0]["regex"] = json!([{"comment": "", "in": "shown|hook", "out": "{{getvar::mood}}", "type": "editdisplay"}]);
        data["characters"][0]["customscript"] = json!([{"comment": "", "in": "a", "out": "never", "type": "editdisplay"}]);
        data["characters"][0]["triggerscript"] = json!([{"comment": "", "type": "display", "conditions": [],
            // A pattern past the search limits fails like one that JavaScript rejects.
            "effect": [{"type": "v2RegexTest", "value": "x", "valueType": "value", "regex": format!("{}x{}", "(?:".repeat(300), ")".repeat(300)),
                "regexType": "value", "flags": "", "flagsType": "value", "outputVar": "found", "indent": 0},
                {"type": "v2SetDisplayState", "value": "a shown {{lastmessage}} {{trigger_id}}", "valueType": "value", "indent": 0}]}]);
        let (_directory, _, store) = opened(&data);
        let mut host = host();
        host["triggerId"] = json!("before");
        let part = |target: Json, text: &str, display: &str| {
            let request: TextScriptsRequest = serde_json::from_value(json!({"target": target, "host": host, "text": text, "display": display})).unwrap();
            let reply = attempt(false, |budget| scripts::run(&store, &request, Tape::new(vec![]), budget));
            let Ok(TextScriptsReply::Text { text: WireText::Text(text), .. }) = &reply else { panic!("{reply:?}") };
            text.clone()
        };
        assert_eq!(part(target(), "x", "triggers"), "a shown third before");
        assert_eq!(part(target(), "a hook", "scripts"), "a quiet");
        assert_eq!(part(target(), "x", "all"), "a quiet third before");
        // No character is selected, so no trigger runs and no variable is set.
        assert_eq!(part(json!({"presetId": "preset"}), "a hook", "all"), "a null");
    });
}

#[test]
fn display_scripts_wait_for_the_plugin_listeners_of_the_page() {
    on_stack(|| {
        let mut data = database();
        data["characters"][0]["customscript"] = json!([{"comment": "", "in": "cat", "out": "{{getvar::level}} {{getvar::mood}} {{role}} {{trigger_id}}", "type": "editdisplay"}]);
        let (_directory, store, _) = stored(&data);
        let (sessions, store) = (RenderDisplaySessions::default(), shared(store).1);
        let mut host = host();
        host["tauri"] = json!(true);
        let request: TextDisplayRequest = serde_json::from_value(json!({
            "context": {"characterId": "character", "conversationId": "conversation", "presetId": "preset", "totalMessages": 3, "index": 1},
            "host": host, "text": "a dog", "live": true, "scriptstate": {"$level": "9"}, "previousId": "before",
            "scripts": {"regexExcluded": false, "displayRecovery": false, "pluginEditDisplay": 1},
        })).unwrap();
        let first = display::start(&sessions, &store, &request).unwrap();
        assert_eq!(serde_json::to_value(&first.step).unwrap(), json!({"kind": "plugin", "text": "a dog"}));
        let answer = || serde_json::from_value(json!({"kind": "plugin", "text": "a cat", "variables": [["mood", "bright"]]})).unwrap();
        let done = display::resume(&sessions, first.session.unwrap(), answer()).unwrap();
        let step = serde_json::to_value(&done.step).unwrap();
        assert_eq!((done.session, &step["kind"], &step["text"]), (None, &json!("done"), &json!("a 9 bright char before")));
        assert!(matches!(display::resume(&sessions, first.session.unwrap(), answer()), Err(DisplayReadError::Missing("session"))));
    });
}

#[test]
fn a_text_of_a_row_whose_history_rust_reads_runs_the_lua_listeners_here() {
    on_stack(|| {
        let mut data = database();
        data["characters"][0]["customscript"] = json!([{"comment": "", "in": "cat", "out": "{{getvar::mood}} {{lastmessage}}", "type": "editdisplay"}]);
        data["characters"][0]["triggerscript"] = json!([{"comment": "", "type": "start", "conditions": [], "lowLevelAccess": false, "effect": [{"type": "triggerlua",
            "code": "listenEdit('editDisplay', function(id, value, meta) setChatVar(id, 'mood', 'heard') return value .. ' ' .. meta.index end)"}]}]);
        let (_directory, store, _) = stored(&data);
        let revision = store.revision().unwrap();
        let (sessions, store) = (RenderDisplaySessions::default(), shared(store).1);
        let mut host = host();
        host["tauri"] = json!(true);
        let start = |revision: i64| {
            let request: TextDisplayRequest = serde_json::from_value(json!({
                "context": {"characterId": "character", "conversationId": "conversation", "presetId": "preset", "revision": revision, "totalMessages": 3, "index": 1,
                    "chatId": "m1", "nativeHistory": {"edits": [{"start": 2, "deleteCount": 1, "messages": [{"role": "user", "data": "not saved", "chatId": "m2", "time": 3000}]}]}},
                "host": host, "text": "a dog", "live": true, "scriptstate": {"$mood": "calm"},
                "scripts": {"regexExcluded": false, "displayRecovery": false, "pluginEditDisplay": 1},
            })).unwrap();
            display::start(&sessions, &store, &request).map_err(TextFailure::from)
        };
        let answer = || serde_json::from_value(json!({"kind": "plugin", "text": "a cat"})).unwrap();
        let first = start(revision).unwrap();
        assert_eq!(serde_json::to_value(&first.step).unwrap(),
            json!({"kind": "plugin", "text": "a dog 1", "variables": [{"name": "mood", "value": "heard"}]}));
        let done = serde_json::to_value(display::resume(&sessions, first.session.unwrap(), answer()).unwrap()).unwrap();
        assert_eq!((&done["step"]["text"], done["step"].get("variables")), (&json!("a heard not saved"), None), "{done}");
        // The plugin read the conversation, so the page displays the text again after any change of it.
        assert_eq!(done["step"]["history"], json!({"all": true}));
        // A waiting pass keeps the revision readable, so a page that loads again must not leave one.
        let left = start(revision).unwrap();
        sessions.reset_renderer_session();
        assert!(matches!(display::resume(&sessions, left.session.unwrap(), answer()), Err(DisplayReadError::Missing("session"))));
        assert_eq!(start(revision + 1).unwrap_err().code, "stale");
    });
}

#[test]
fn a_text_whose_page_loads_again_while_it_runs_does_not_wait_for_an_answer() {
    on_stack(|| {
        let (_directory, store, _) = stored(&database());
        let sessions = RenderDisplaySessions::default();
        let (page, store) = (sessions.clone(), shared(store).1);
        let store: StoreAccess = Arc::new(move |read| {
            page.reset_renderer_session();
            store(read)
        });
        let mut host = host();
        host["tauri"] = json!(true);
        let request: TextDisplayRequest = serde_json::from_value(json!({
            "context": {"characterId": "character", "conversationId": "conversation", "presetId": "preset", "totalMessages": 3, "index": 1},
            "host": host, "text": "a dog", "live": true, "scripts": {"regexExcluded": false, "displayRecovery": false, "pluginEditDisplay": 1},
        })).unwrap();
        let result = display::start(&sessions, &store, &request);
        assert!(matches!(result, Err(DisplayReadError::Stage(StageError::Cancelled))), "{result:?}");
    });
}

/// The first step of a text display, as the command answers it.
pub(crate) fn display_text(sessions: &RenderDisplaySessions, store: &StoreAccess, request: Json) -> Json {
    let request: TextDisplayRequest = serde_json::from_value(request).unwrap();
    serde_json::to_value(display::start(sessions, store, &request).map_err(TextFailure::from).unwrap()).unwrap()
}

fn run_lore(store: &StoreAccess, target: Json, counted: Json, draws: Vec<f64>) -> Result<TextLoreReply, TextFailure> {
    let request: TextLoreRequest = serde_json::from_value(json!({"target": target, "host": host(), "counted": counted})).unwrap();
    attempt(request.target.revision.is_some(), |budget| lore::run(store, &request, Tape::new(draws.clone()), budget))
}

#[test]
fn lore_activates_once_the_page_has_counted_its_texts() {
    on_stack(|| {
        let (_directory, _, store) = opened(&database());
        let entry = |key: &str, content: &str, always: bool| json!({"key": key, "secondkey": "", "comment": key, "content": content, "mode": "normal",
            "insertorder": 100, "alwaysActive": always, "selective": false, "id": key});
        let mut lore = json!([entry("third", "@@keep_activate_after_match\n@@probability 50\nMatched {{user}}", false), entry("absent", "Unmatched", false), entry("always", "Always", true)]);
        // The other entries run on when a key is past the search limits.
        lore[1]["useRegex"] = json!(true);
        lore[1]["key"] = json!(format!("/{}third{}/", "(?:".repeat(300), ")".repeat(300)));
        let mut target = unsaved(json!({"character": {"globalLore": lore}, "settings": {"loreBookDepth": 5, "loreBookToken": 100}}));
        let first = run_lore(&store, target.clone(), Json::Null, vec![0.1; 8]);
        let Ok(TextLoreReply::Count { revision, count, draws }) = first else { panic!("{first:?}") };
        assert!(!count.is_empty() && !draws.is_empty());
        target["revision"] = json!(revision);
        let tokens = vec![7; count.len()];
        let second = run_lore(&store, target.clone(), json!({"tokens": tokens, "draws": draws}), vec![]);
        let Ok(TextLoreReply::Lore { actives, writes, skipped: true, .. }) = second else { panic!("{second:?}") };
        let mut prompts: Vec<_> = actives.iter().map(|active| serde_json::to_value(&active.prompt).unwrap()).collect();
        prompts.sort_by_key(|prompt| prompt.to_string());
        assert_eq!(prompts, [json!("Always"), json!("Matched {{user}}")]);
        assert_eq!(writes, [(WireText::Text("__internal_ka_third".into()), Some(WireText::Text("true".into())))]);
        let short = run_lore(&store, target, json!({"tokens": [], "draws": draws}), vec![]);
        assert_eq!(short, Err(TextFailure { code: "failed", name: Some("lore-count".into()) }));
    });
}

#[test]
fn a_lore_key_past_a_search_limit_matches_nothing() {
    on_stack(|| {
        let (_directory, _, store) = opened(&database());
        let entry = |key: &str, content: &str| json!({"key": key, "secondkey": "", "comment": content, "content": content, "mode": "normal",
            "insertorder": 100, "alwaysActive": false, "selective": false, "useRegex": true, "id": content});
        let lore = json!([entry(&format!("/{}/", crate::native_generation::stuck_pattern()), "Stuck"), entry("/!/", "Kept")]);
        let messages = json!([{"start": 0, "deleteCount": null, "messages": [{"role": "user", "data": format!("{}!", "a".repeat(3000))}]}]);
        let reply = run_lore(&store, unsaved(json!({"messages": messages, "character": {"globalLore": lore},
            "settings": {"loreBookDepth": 5, "loreBookToken": 100}})), Json::Null, vec![0.1; 8]);
        let Ok(TextLoreReply::Count { count, .. }) = reply else { panic!("{reply:?}") };
        let counted = serde_json::to_string(&count).unwrap();
        assert!(counted.contains("Kept") && !counted.contains("Stuck"), "{counted}");
    });
}

#[test]
fn a_search_that_ran_out_of_time_before_is_left_out_of_the_same_text() {
    use crate::{native_generation::stopped_search, render_display_regex::run_limits};
    on_stack(|| {
        let (_directory, _, store) = opened(&database());
        let entry = |key: &str, content: &str| json!({"key": key, "secondkey": "", "comment": content, "content": content, "mode": "normal",
            "insertorder": 100, "alwaysActive": false, "selective": false, "useRegex": true, "id": content});
        // The call that asks for the strings of a time and the call that asks for the counts tell nothing, the call after them does.
        let scripts = |rule: &Json| {
            let mut request = json!({"target": unsaved(json!({"character": {"customscript": [rule, script("d", "{{messagetime}}")]}})),
                "host": host(), "text": "abcd", "index": 1});
            let run = |request: &Json| {
                let request: TextScriptsRequest = serde_json::from_value(request.clone()).unwrap();
                attempt(false, |budget| scripts::run(&store, &request, Tape::new(vec![]), budget))
            };
            let reply = run(&request);
            let Ok(TextScriptsReply::MessageTimes { .. }) = reply else { panic!("{reply:?}") };
            request["messageTime"] = json!({"timestamp": 2000.0, "date": "D", "time": "T"});
            let reply = run(&request);
            let Ok(TextScriptsReply::Text { text: WireText::Text(text), skipped, .. }) = reply else { panic!("{reply:?}") };
            (text, skipped)
        };
        let lore = |pattern: &str| {
            let mut target = unsaved(json!({"messages": [{"start": 0, "deleteCount": null, "messages": [{"role": "user", "data": "abcd"}]}],
                "character": {"globalLore": [entry(&format!("/{pattern}/"), "Stopped"), entry("/(?=a)a/", "Kept")]}, "settings": {"loreBookDepth": 5, "loreBookToken": 100}}));
            let reply = run_lore(&store, target.clone(), Json::Null, vec![0.1; 8]);
            let Ok(TextLoreReply::Count { revision, count, draws }) = reply else { panic!("{reply:?}") };
            let counted = serde_json::to_string(&count).unwrap();
            target["revision"] = json!(revision);
            let reply = run_lore(&store, target, json!({"tokens": vec![1; count.len()], "draws": draws}), vec![]);
            let Ok(TextLoreReply::Lore { skipped, .. }) = reply else { panic!("{reply:?}") };
            (counted.contains("Stopped"), counted.contains("Kept"), skipped)
        };
        let left_out = |attempt: usize| {
            let pattern = format!("(?=abcd)a|#{attempt}");
            let rule = script(&pattern, "X");
            stopped_search::rule(run_limits(None), &rule, "abcd");
            let texts = [scripts(&rule), scripts(&rule)];
            stopped_search::pattern(run_limits(None), &pattern, "", "abcd", 0);
            (texts, [lore(&pattern), lore(&pattern)])
        };
        let expected = ([true, false].map(|told| ("abcT".to_owned(), told)), [true, false].map(|told| (false, true, told)));
        // A page that another test loads in between empties the memory.
        let mut seen = Vec::new();
        assert!((0..3).any(|attempt| { seen.push(left_out(attempt)); seen.last() == Some(&expected) }), "{seen:?}");
    });
}

/// The lore tool and a text get the same from lorebooks that stay out of the records, stored or typed on the page.
#[test]
fn a_text_and_the_lore_tool_read_long_lorebooks() {
    on_stack(|| {
        let entry = |comment: &str, content: &str, always: bool| json!({"key": "", "secondkey": "", "comment": comment, "content": content, "mode": "normal",
            "insertorder": 100, "alwaysActive": always, "selective": false, "bookVersion": 2});
        let list = |name: &str, filler: usize| json!([entry(name, &format!("From {name}"), true), entry("filler", &"x".repeat(filler), false)]);
        for (filler, typed) in [(1, false), (20 << 10, false), (1, true), (20 << 10, true)] {
            let mut library = database();
            let module = json!([{"id": "module", "name": "Module", "description": "", "lorebook": list("module", filler)}]);
            let mut target = target();
            if typed {
                target = unsaved(json!({"settings": {"modules": module, "enabledModules": ["module"]}, "character": {"globalLore": list("character", filler)},
                    "conversation": {"localLore": list("chat", filler)}}));
            } else {
                (library["modules"], library["enabledModules"]) = (module, json!(["module"]));
                library["characters"][0]["globalLore"] = list("character", filler);
                library["characters"][0]["chats"][0]["localLore"] = list("chat", filler);
            }
            let (_directory, _, store) = opened(&library);
            let shown = strings(run(&store, &request(target.clone(), json!([{"text": "{{lorebook}}"}])), vec![]));
            let entries: Vec<String> = serde_json::from_str(&shown[0]).unwrap();
            assert_eq!(entries.iter().map(|entry| serde_json::from_str::<Json>(entry).unwrap()).collect::<Vec<_>>(),
                ["character", "chat", "module"].iter().flat_map(|name| list(name, filler).as_array().unwrap().clone()).collect::<Vec<_>>(), "{filler} {typed}");
            let Ok(TextLoreReply::Count { revision, count, draws }) = run_lore(&store, target.clone(), Json::Null, vec![0.1; 8]) else { panic!("{filler} {typed}") };
            target["revision"] = json!(revision);
            let Ok(TextLoreReply::Lore { actives, .. }) = run_lore(&store, target, json!({"tokens": vec![1; count.len()], "draws": draws}), vec![])
                else { panic!("{filler} {typed}") };
            let mut prompts: Vec<_> = actives.iter().map(|active| serde_json::to_value(&active.prompt).unwrap().as_str().unwrap().to_owned()).collect();
            prompts.sort();
            assert_eq!(prompts, ["From character", "From chat", "From module"], "{filler} {typed}");
        }
    });
}

fn render_markdown(texts: Json, option: &str) -> Result<Vec<Json>, TextFailure> {
    let request: TextMarkdownRequest = serde_json::from_value(json!({
        "texts": texts, option: true, "error": "Error",
        "quotes": {"customQuotes": false, "customQuotesData": null, "unformatQuotes": false, "blockquoteStyling": false},
        "js": {"caseUnicode": null, "segmenter": null},
    })).unwrap();
    markdown_of(&request)
        .map(|replies| replies.iter().map(|reply| serde_json::to_value(reply).unwrap()).collect())
}

#[test]
fn markdown_asks_the_page_for_formulas_and_highlighted_code() {
    on_stack(|| {
        let code = "$$x$$\n\n```js\nlet a\n```";
        let replies = render_markdown(json!([{"text": "**b**"}, {"text": code}]), "highlight").unwrap();
        assert_eq!((&replies[0]["kind"], &replies[1]), (&json!("html"), &json!({"kind": "math", "tex": ["x"]})));
        assert!(replies[0]["html"].as_str().unwrap().contains("<strong>b</strong>"), "{}", replies[0]);
        let asked = render_markdown(json!([{"text": code, "math": ["<math>x</math>"]}]), "highlight").unwrap();
        assert_eq!((&asked[0]["kind"], asked[0]["blocks"].as_array().map(Vec::len)), (&json!("highlights"), Some(1)));
        let done = render_markdown(json!([{"text": code, "math": ["<math>x</math>"], "highlights": ["<b>let</b> a"]}]), "highlight").unwrap();
        let html = done[0]["html"].as_str().unwrap();
        assert!(html.contains("<math>x</math>") && html.contains("<b>let</b> a"), "{html}");
        assert_eq!(render_markdown(json!([{"text": code, "math": ["x"], "highlights": []}]), "highlight"),
            Err(TextFailure { code: "failed", name: Some("markdown-highlights".into()) }));
        let notes = render_markdown(json!([{"text": "# \"$$x$$\"\n\n<b>1</b>"}]), "releaseNotes").unwrap();
        assert_eq!(notes, [json!({"kind": "html", "html": "<h1>&quot;$$x$$&quot;</h1>\n<p>&lt;b&gt;1&lt;/b&gt;</p>\n"})]);
        let inline = render_markdown(json!([{"text": "one *two*"}, {"text": "- $$x$$"}, {"text": "- $$x$$", "math": ["<math>x</math>"]}]), "inline").unwrap();
        assert_eq!(inline, [json!({"kind": "html", "html": "one <em>two</em>"}), json!({"kind": "math", "tex": ["x"]}),
            json!({"kind": "html", "html": "- <math>x</math>"})]);
    });
}

/// The data of an image is only copied, so a message keeps its paragraphs and formulas up to the longest one.
#[test]
fn markdown_renders_a_text_with_a_large_image() {
    on_stack(|| {
        let shown = |option: &str, source: &str, data: &str| {
            let mut text = json!({"text": source.replace("DATA", data)});
            let mut asked = Vec::new();
            loop {
                let reply = render_markdown(json!([text]), option).unwrap().remove(0);
                let (field, answers) = match reply["kind"].as_str().unwrap() {
                    "html" => return (asked, reply["html"].as_str().unwrap().to_owned()),
                    "math" => ("math", reply["tex"].clone()),
                    _ => ("highlights", reply["blocks"].as_array().unwrap().iter().map(|block| block["code"].clone()).collect()),
                };
                asked.push(answers.to_string());
                text[field] = answers;
            }
        };
        let image = "**b** <img src=\"data:image/png;base64,DATA==\"> \"q\"\n\n$$x$$\n\n```js\nlet a\n```";
        // The page sends a style as hex, two characters for each of its own.
        let style = "<risu-style>DATA</risu-style>\n\n**b**";
        let everywhere = " <b>DATA</b> \n$$DATA$$ [DATA](DATA)\n\n```js\nDATA\n```\n\n`DATA`";
        // Data in short pieces is read whole by every step.
        let encoded = "**b** <img src=\"data:image/svg+xml,DATA\"> \"q\"";
        let small = "Ab+9/".repeat(200);
        for (option, source, piece, length) in [("highlight", everywhere, "xY/0+Zk", 5000), ("postTranslation", everywhere, "xY/0+Zk", 5000),
            ("inline", everywhere, "xY/0+Zk", 5000), ("highlight", image, "xY/0+Zk", 4 << 20), ("highlight", style, "xY/0+Zk", 17 << 20),
            ("highlight", encoded, "%3Cpath%20d%3D%22M1%22%2F%3E", 6 << 20)] {
            let large = piece.repeat(length / piece.len());
            let (asked, html) = shown(option, source, &small);
            let expected = (asked.iter().map(|asked| asked.replace(&small, &large)).collect::<Vec<_>>(), html.replace(&small, &large));
            assert!(expected.1.len() > length, "{option} {length}: {html}");
            assert!(shown(option, source, &large) == expected, "{option} {length}: {html}");
        }
    });
}
