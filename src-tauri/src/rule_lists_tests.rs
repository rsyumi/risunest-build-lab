use super::*;
use crate::asset_lists::tests::{budget, replace};
use crate::persistent_store::generation::preparation_tests::stored;
use crate::render_display_cbs::history::{shared, Conversations, History, StoreAccess, StoredConversation};
use crate::render_display_cbs::{DisplayHost, DisplayReadError, DisplayTarget};
use crate::render_display_regex::{tests::on_stack, DisplayPass, DisplayScriptHost, DisplayScriptRow};
use risunest_ir::{stage::Step, Limits, Text};
use serde_json::json;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Weak};
use std::thread;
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

const FIRST: DisplayTarget<'_> = DisplayTarget { character_id: "first", conversation_id: "conversation", preset_id: Some("preset") };

fn open(store: &StoreAccess, conversations: &Conversations, character_id: &str, revision: i64) -> Arc<StoredConversation> {
    conversations.open(store, &DisplayTarget { character_id, ..FIRST }, revision, None, &budget()).unwrap()
}

/// A budget that ends once the flag is set.
fn cancelled_by(cancel: &Arc<AtomicBool>) -> Budget {
    Budget::new(Limits { max_owned_bytes: 1 << 28, max_json_bytes: 1 << 24, max_text_units: 1 << 22, max_values: 1 << 20, max_depth: 128,
        max_work: 1 << 31 }, cancel.clone()).unwrap()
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
    [module, character].map(|list| list.prepared(ScriptMode::EditDisplay, &budget()).unwrap())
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
        let kept = Conversations::default();
        // The second round reads them again, and the last lets go of them at once.
        for (conversations, leaves) in [(&conversations, false), (&conversations, false), (&kept, true)] {
            let open = open(&access, conversations, "first", revision);
            assert_eq!(row(&open), "Ada grins");
            let held: Vec<Weak<_>> = prepared(&open).iter().map(Arc::downgrade).collect();
            if leaves {
                kept.release();
                assert_eq!(row(&open), "Ada grins", "a display that runs keeps its rules");
            }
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
fn a_display_holds_only_the_rules_it_can_run() {
    on_stack(|| {
        let mut library = library("grins", "waves", "Ada");
        let other = |kind: &str| json!({"comment": "", "in": "Aster", "out": "never shown", "type": kind, "ableFlag": false});
        for rules in ["editprocess", "editoutput", "editinput"] { library["characters"][0]["customscript"].as_array_mut().unwrap().insert(0, other(rules)); }
        let persona = |id: &str, out: &str| json!({"id": id, "name": id, "icon": "", "personaPrompt": "",
            "embeddedModule": {"id": format!("of-{id}"), "name": id, "description": "", "regex": [rule("grins", out)]}});
        library["personas"] = json!([persona("other", "frowns"), persona("bound", "beams")]);
        library["characters"][0]["chats"][0]["bindedPersona"] = "bound".into();
        let (_directory, store, _) = stored(&library);
        let revision = store.revision().unwrap();
        let (_store, access) = shared(store);
        let open = open(&access, &Conversations::default(), "first", revision);
        assert_eq!(row(&open), "Ada beams");
        let rules: Vec<_> = open.rules().iter().map(|list| list.prepared(ScriptMode::EditDisplay, &budget()).unwrap().len()).collect();
        assert_eq!(rules, [1, 1, 1], "the rules of the module, the bound persona and the character");
    });
}

/// Cancels the displays of a test that failed, which would wait for good otherwise.
struct Leave(Vec<Arc<AtomicBool>>);

impl Drop for Leave {
    fn drop(&mut self) { for cancel in &self.0 { cancel.store(true, Ordering::Relaxed); } }
}

fn ended<T>(display: thread::ScopedJoinHandle<'_, T>) -> thread::Result<T> {
    let until = Instant::now() + Duration::from_secs(30);
    while !display.is_finished() {
        assert!(Instant::now() < until, "the display still waits");
        thread::sleep(Duration::from_millis(1));
    }
    display.join()
}

/// How the read of the first display ends.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Ends { Read, Failed, Panicked, Stale }

#[test]
fn the_displays_that_start_together_read_and_prepare_the_rules_once() {
    for ends in [Ends::Read, Ends::Failed, Ends::Panicked, Ends::Stale] {
        let (_directory, store, _) = stored(&library("grins", "waves", "Ada"));
        let old = store.revision().unwrap();
        let (store, access) = shared(store);
        let (entered, reads) = mpsc::channel();
        let (go, wait) = mpsc::channel::<()>();
        let first = Mutex::new(Some(wait));
        let access: StoreAccess = Arc::new(move |read| {
            let wait = first.lock().unwrap().take();
            if let Some(wait) = wait {
                entered.send(()).unwrap();
                wait.recv().unwrap();
                match ends {
                    Ends::Read | Ends::Stale => {}
                    Ends::Failed => return Err(DisplayReadError::Missing("synthetic")),
                    Ends::Panicked => panic!("a synthetic end of a read"),
                }
            }
            access(read)
        });
        let conversations = Conversations::default();
        thread::scope(|scope| {
            let display = |revision, cancel: &Arc<AtomicBool>| {
                let (budget, access, conversations) = (cancelled_by(cancel), &access, &conversations);
                scope.spawn(move || {
                    let open = conversations.open(access, &FIRST, revision, None, &budget)?;
                    let rules = prepared(&open);
                    Ok::<_, DisplayReadError>((open, rules))
                })
            };
            // Both go when the test fails, so that no display is left waiting.
            let (go, runs, leaves) = (go, Arc::default(), Arc::default());
            let _leave = Leave(vec![Arc::clone(&runs), Arc::clone(&leaves)]);
            let reader = display(old, &runs);
            reads.recv().unwrap();
            // One leaves at once and one while it waits. Neither needs the read to end.
            let left = Arc::new(AtomicBool::new(true));
            let waiting = display(old, &leaves);
            assert!(matches!(ended(display(old, &left)).unwrap(), Err(DisplayReadError::Stage(StageError::Cancelled))), "{ends:?}");
            leaves.store(true, Ordering::Relaxed);
            assert!(matches!(ended(waiting).unwrap(), Err(DisplayReadError::Stage(StageError::Cancelled))), "{ends:?}");

            let current = if ends == Ends::Stale { replace(&store, &library("nods", "waves", "Ada")) } else { old };
            let others = [old, current, current, current].map(|revision| display(revision, &runs));
            go.send(()).unwrap();
            let read = ended(reader);
            match ends {
                Ends::Panicked => assert!(read.is_err()),
                Ends::Failed => assert!(matches!(read.unwrap(), Err(DisplayReadError::Missing("synthetic")))),
                Ends::Stale => assert!(matches!(read.unwrap(), Err(DisplayReadError::Missing("display-stale")))),
                Ends::Read => { read.unwrap().unwrap(); }
            }
            let mut others = others.map(|display| ended(display).unwrap()).into_iter();
            if ends == Ends::Stale { assert!(matches!(others.next(), Some(Err(DisplayReadError::Missing("display-stale"))))); }
            let shown: Vec<_> = others.map(Result::unwrap).collect();
            let (open, rules) = &shown[0];
            assert_eq!(open.revision(), current);
            assert!(shown.iter().all(|(_, others)| others.iter().zip(rules).all(|(other, rules)| Arc::ptr_eq(other, rules))), "{ends:?}");
        });
    }
}

#[test]
fn a_text_waits_for_the_rules_that_another_prepares_no_longer_than_it_runs() {
    let mode = ScriptMode::EditDisplay;
    let list = RuleList { content: [0; 32], rules: Mutex::new(Rules::Preparing), prepared: Condvar::new() };
    let running = budget();
    thread::scope(|scope| {
        let waiting = scope.spawn(|| list.prepared(mode, &running));
        let left = list.prepared(mode, &cancelled_by(&Arc::new(AtomicBool::new(true))));
        assert_eq!(left.unwrap_err(), StageError::Cancelled);
        let preparing = Preparing { list: &list, mode, rules: None };
        assert!(scope.spawn(move || { let _preparing = preparing; panic!("a synthetic end of a preparation") }).join().is_err());
        assert_eq!(waiting.join().unwrap().unwrap_err(), invalid());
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
