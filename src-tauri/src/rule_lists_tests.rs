use super::*;
use crate::asset_lists::tests::{budget, replace};
use crate::persistent_store::generation::preparation_tests::stored;
use crate::render_display_cbs::history::{shared, Conversations, History, StoreAccess, StoredConversation};
use crate::render_display_cbs::{DisplayHost, DisplayTarget};
use crate::render_display_regex::{tests::on_stack, DisplayPass, DisplayScriptHost, DisplayScriptRow};
use risunest_ir::{stage::Step, Text};
use serde_json::json;
use std::sync::Weak;
use std::time::{Duration, Instant};

fn rule(pattern: &str, out: &str) -> Json { json!({"comment": "", "in": pattern, "out": out, "type": "editdisplay", "ableFlag": false}) }

/// Two characters with one chat each, and one module.
fn library(first: &str, second: &str, module: &str) -> Json {
    let character = |id: &str, out: &str| json!({
        "type": "character", "chaId": id, "name": id, "chatPage": 0, "additionalAssets": [], "emotionImages": [], "globalLore": [],
        "customscript": [rule("smiles", out)],
        "chats": [{"id": "conversation", "name": "Chat", "note": "", "localLore": [], "message": [{"role": "char", "data": "Aster smiles", "chatId": "m0"}]}],
    });
    json!({
        "username": "User", "botPresets": [{"id": "preset", "name": "Preset"}], "botPresetsId": "preset",
        "modules": [{"id": "module", "name": "Module", "description": "", "regex": [rule("Aster", module)]}], "enabledModules": ["module"],
        "characters": [character("first", first), character("second", second)],
    })
}

fn open(store: &StoreAccess, conversations: &Conversations, character_id: &str, revision: i64) -> Arc<StoredConversation> {
    let target = DisplayTarget { character_id, conversation_id: "conversation", preset_id: Some("preset") };
    conversations.open(store, &target, revision, None).unwrap()
}

/// What the only row of the chat shows.
fn row(stored: &Arc<StoredConversation>) -> String {
    let budget = budget();
    let host: DisplayHost = serde_json::from_value(json!({"viewportWidth": 800, "viewportHeight": 600, "browserLanguage": "en-US",
        "appVersion": "1.0.0", "tauri": true, "currentTime": 10000.0, "timeZone": {"transitions": [[-1000, 0]], "end": 100000}})).unwrap();
    let records = stored.display(History::new(stored.clone(), 1, &[]).unwrap(), &budget).unwrap();
    let scripts = DisplayScriptHost { regex_excluded: false, display_recovery: false, plugin_edit_display: 0 };
    let mut pass = DisplayPass::new(records, &host, &scripts, None, true, &budget).unwrap();
    let text = Text::from_str("Aster smiles", &budget).unwrap();
    let Step::Done(output) = pass.start(DisplayScriptRow::Stored(0), &text, &budget).unwrap() else { panic!("a row asked its host") };
    output.text.as_unicode().unwrap().to_owned()
}

/// The prepared rules of the module and of the character.
fn prepared(stored: &StoredConversation) -> [Arc<PreparedScripts>; 2] {
    let [module, character] = stored.rules() else { panic!("two lists hold rules") };
    [module, character].map(|list| list.prepared(ScriptMode::EditDisplay).unwrap())
}

#[test]
fn a_list_is_prepared_again_only_when_its_rules_changed() {
    on_stack(|| {
        let (_directory, store, _) = stored(&library("grins", "waves", "Ada"));
        let revision = store.revision().unwrap();
        let (store, access) = shared(store);
        let conversations = Conversations::default();
        let first = open(&access, &conversations, "first", revision);
        assert_eq!(row(&first), "Ada grins");
        let [module, character] = prepared(&first);
        // The other chat has rules of its own beside those of the module.
        let second = open(&access, &conversations, "second", revision);
        assert_eq!(row(&second), "Ada waves");
        let [same, other] = prepared(&second);
        assert!(Arc::ptr_eq(&module, &same) && !Arc::ptr_eq(&character, &other));
        drop(second);
        assert_eq!(row(&open(&access, &conversations, "first", revision)), "Ada grins");

        let revision = replace(&store, &library("nods", "waves", "Ada"));
        let later = open(&access, &conversations, "first", revision);
        assert_eq!(row(&later), "Ada nods");
        assert!(Arc::ptr_eq(&prepared(&first)[1], &character), "the row that still runs keeps its rules");
        assert_eq!(row(&first), "Ada grins");
        let mut library = library("nods", "waves", "Bea");
        let changed = open(&access, &conversations, "first", replace(&store, &library));
        assert_eq!(row(&changed), "Bea nods");
        assert!(Arc::ptr_eq(&prepared(&later)[1], &prepared(&changed)[1]));
        library["enabledModules"] = json!([]);
        assert_eq!(row(&open(&access, &conversations, "first", replace(&store, &library))), "Aster nods");
    });
}

#[test]
fn the_rules_leave_memory_after_the_last_display_of_a_chat() {
    on_stack(|| {
        let (_directory, store, _) = stored(&library("grins", "waves", "Ada"));
        let revision = store.revision().unwrap();
        let (_store, access) = shared(store);
        let conversations = Conversations::kept_for(Duration::from_millis(100));
        // The second round reads them again.
        for _ in 0..2 {
            let open = open(&access, &conversations, "first", revision);
            assert_eq!(row(&open), "Ada grins");
            let held: Vec<Weak<_>> = prepared(&open).iter().map(Arc::downgrade).collect();
            drop(open);
            let deadline = Instant::now() + Duration::from_secs(30);
            while held.iter().any(|list| list.strong_count() > 0) {
                assert!(Instant::now() < deadline, "the rules are still held");
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    });
}

#[test]
fn a_list_past_the_shared_room_stays_in_its_record() {
    let (short, long) = (json!([rule("a", "b")]), json!([rule("a", &"b".repeat(200))]));
    let mut records = [short.clone(), long.clone(), short.clone(), json!({"ruleList": [false, 0]}), Json::Null];
    let mut found = Vec::new();
    apart(records.iter_mut().collect(), RuleOwner::Stored, &[], 2 * short.to_string().len(), &mut found).unwrap();
    let reference = |position| json!({"ruleList": [false, position]});
    assert_eq!(records, [reference(0), long, reference(1), json!([]), Json::Null]);
    assert_eq!(found.len(), 2);
}
