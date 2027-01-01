use super::*;
use crate::persistent_store::generation::preparation_tests::stored;
use crate::persistent_store::PersistentStore;
use crate::render_display_cbs::history::{shared, Conversations, History, StoreAccess, StoredConversation};
use crate::render_display_cbs::records::RecordTarget;
use crate::render_display_cbs::{DisplayHost, DisplayRecords, DisplayTarget};
use crate::render_display_context::{DisplayAssetSettings, DisplayAssets};
use crate::render_display_regex::{tests::on_stack, DisplayPass, DisplayScriptHost, DisplayScriptRow};
use risunest_ir::stage::Step;
use risunest_render::{AssetLookup, AssetTag};
use serde_json::{json, Value as Json};
use sha2::{Digest, Sha256};

const CASES: &[u8] = include_bytes!("../../tests/fixtures/rust-core/asset-lookup/lookups.cases.json");
const EXPECTED: &[u8] = include_bytes!("../../tests/fixtures/rust-core/asset-lookup/lookups.expected.json");
const TARGET: DisplayTarget<'static> = DisplayTarget { character_id: "character", conversation_id: "conversation", preset_id: Some("preset") };

pub(crate) fn budget() -> Budget {
    Budget::new(Limits { max_owned_bytes: 1 << 28, max_json_bytes: 1 << 24, max_text_units: 1 << 22, max_values: 1 << 20, max_depth: 128,
        max_work: 1 << 31 }, Arc::default()).unwrap()
}

fn database(character: &Json, emotions: &Json, modules: &[Json]) -> Json {
    let id = |at: usize| format!("module-{at}");
    json!({
        "username": "User", "botPresets": [{"id": "preset", "name": "Preset"}], "botPresetsId": "preset",
        "modules": modules.iter().enumerate().map(|(at, assets)| json!({"id": id(at), "name": id(at), "description": "", "assets": assets})).collect::<Vec<_>>(),
        "enabledModules": (0..modules.len()).map(id).collect::<Vec<_>>(),
        "characters": [{
            "type": "character", "chaId": "character", "name": "Aster", "chatPage": 0, "additionalAssets": character, "emotionImages": emotions,
            "globalLore": [],
            "customscript": [{"comment": "", "in": "smiles", "out": "@@emo emotion 000003", "type": "editdisplay"}],
            "chats": [{"id": "conversation", "name": "Chat", "note": "", "localLore": [], "message": [{"role": "char", "data": "Aster smiles", "chatId": "m0"}]}],
        }],
    })
}

/// The records of a display of the latest revision, on `budget`.
fn open(store: &StoreAccess, conversations: &Conversations, revision: i64, budget: &Budget) -> DisplayRecords {
    let open = conversations.open(store, &TARGET, revision, None, budget).unwrap();
    open.display(History::new(open.clone(), 1, &[]).unwrap(), budget).unwrap()
}

fn lists(records: &DisplayRecords) -> Option<AssetLists> { records.history.as_ref().map(History::lists) }

/// What `names` find in one display; a name after ':' is of an emotion.
fn find(records: &DisplayRecords, names: &[&str], budget: &Budget) -> Json {
    let lookups: Vec<_> = names.iter().map(|name| match name.strip_prefix(':') {
        Some(name) => AssetLookup { tag: AssetTag::Emotion, name: Text::from_str(name, budget).unwrap() },
        None => AssetLookup { tag: AssetTag::Asset, name: Text::from_str(name, budget).unwrap() },
    }).collect();
    let mut assets = DisplayAssets::new(&records.input, lists(records), DisplayAssetSettings::default(), budget).unwrap();
    // One lookup after another, as the passes of a text ask.
    lookups.iter().map(|lookup| {
        let found = assets.resolve(std::slice::from_ref(lookup), budget).unwrap().pop().unwrap();
        found.map_or(Json::Null, |found| {
            let mut out = json!({"srcPaths": found.src_paths.iter().map(|path| path.as_unicode().unwrap()).collect::<Vec<_>>()});
            if let Some(ext) = &found.ext { out["ext"] = json!(ext.as_unicode().unwrap()); }
            out
        })
    }).collect()
}

/// The TypeScript lookup, with each list in the record and with each kept out of it.
#[test]
fn names_find_what_the_recorded_lookups_found() {
    on_stack(|| {
        let cases: Json = serde_json::from_slice(CASES).unwrap();
        let expected: Json = serde_json::from_slice(EXPECTED).unwrap();
        assert_eq!(expected["fixtureSha256"].as_str().unwrap(), Sha256::digest(CASES).iter().map(|byte| format!("{byte:02x}")).collect::<String>());
        let (cases, expected) = (cases["cases"].as_array().unwrap(), expected["cases"].as_array().unwrap());
        assert_eq!(cases.len(), expected.len());
        for (case, expected) in cases.iter().zip(expected) {
            assert_eq!(case["id"], expected["id"]);
            for apart in [false, true] {
                // An entry without a name or a path is no asset, and this one makes its list too long for the record.
                let list = |list: &Json| {
                    let mut list = list.clone();
                    if apart { list.as_array_mut().unwrap().insert(0, json!([null, null, "x".repeat(INLINE_BYTES)])); }
                    list
                };
                let modules: Vec<Json> = case["modules"].as_array().unwrap().iter().map(list).collect();
                let mut library = database(&list(&case["character"]), &list(&case["emotions"]), &modules);
                library["assetMaxDifference"] = case["maxDifference"].clone();
                let (_directory, store, _) = stored(&library);
                let (revision, budget) = (store.revision().unwrap(), budget());
                let records = open(&shared(store).1, &Conversations::default(), revision, &budget);
                for field in [b"additionalAssets".as_slice(), b"emotionImages"] {
                    assert_eq!(AssetOwner::of(records.input.character.get(field, &budget).unwrap(), &budget).unwrap().is_some(), apart);
                }
                let names: Vec<&str> = case["names"].as_array().unwrap().iter().map(|name| name.as_str().unwrap()).collect();
                assert_eq!(find(&records, &names, &budget), expected["result"], "{} apart {apart}", case["id"]);
            }
        }
    });
}

fn numbered(name: &str, count: usize) -> Json {
    (0..count).map(|at| json!([format!("{name} {at:06}"), format!("{name}/{at:06}.png"), "png"])).collect()
}

#[test]
fn pinned_send_indexes_are_metered_per_store_and_pending_readers_survive_eviction() {
    let first = numbered("one", 512).to_string();
    let second = numbered("two", 512).to_string();
    let cache = SendAssetCache { retain_bytes: first.len(), ..Default::default() };
    let pin = |cache: &SendAssetCache, json: &str| {
        let mut snapshot = SendAssets::default();
        snapshot.capture(cache, json).unwrap();
        snapshot.lower(&budget()).unwrap().values().next().unwrap().clone()
    };
    // The small allowance permits a miss in an existing index but not an enumeration of all 512 rows.
    let limited = || Budget::new(Limits { max_work: 256, ..*budget().limits() }, Arc::default()).unwrap();
    let cold = |list: Arc<dyn PromptAssetList>| {
        assert!(matches!(list.path(&[], &limited()), Err(StageError::Limit(name)) if name == "work"));
    };
    let active = pin(&cache, &first);
    let name: Vec<_> = "one 000511".encode_utf16().collect();
    assert_eq!(active.path(&name, &budget()).unwrap().unwrap().as_unicode(), Some("one/000511.png"));
    assert!(pin(&cache, &first).path(&[], &limited()).unwrap().is_none());
    cold(pin(&SendAssetCache::default(), &first));
    cold(pin(&cache, &second));
    cold(pin(&cache, &first));
    assert!(active.path(&[], &limited()).unwrap().is_none());
    assert_eq!(active.path(&name, &budget()).unwrap().unwrap().as_unicode(), Some("one/000511.png"));
}

fn asset(path: &str) -> Json { json!({"srcPaths": [path], "ext": "png"}) }

fn lore(name: &str, count: usize) -> Json {
    (0..count).map(|at| json!({"key": "", "secondkey": "", "comment": format!("{name} {at:06}"), "content": "x".repeat(64), "bookVersion": 2})).collect()
}

/// Rows cost the same however many assets and lorebook entries the character, its chat and its modules have, with or without
/// a lookup of an asset.
#[test]
fn a_row_does_not_grow_with_the_lists() {
    on_stack(|| {
        let peaks = |count: usize| {
            let mut library = database(&numbered("asset", count), &numbered("emotion", count), &[numbered("module", count)]);
            library["modules"][0]["lorebook"] = lore("module", count);
            library["characters"][0]["globalLore"] = lore("character", count);
            library["characters"][0]["chats"][0]["localLore"] = lore("chat", count);
            let (_directory, store, _) = stored(&library);
            let revision = store.revision().unwrap();
            let (store, conversations) = (shared(store).1, Conversations::default());
            let host: DisplayHost = serde_json::from_value(json!({"viewportWidth": 800, "viewportHeight": 600, "browserLanguage": "en-US",
                "appVersion": "1.0.0", "tauri": true, "currentTime": 10000.0, "timeZone": {"transitions": [[-1000, 0]], "end": 100000}})).unwrap();
            let scripts = DisplayScriptHost { regex_excluded: false, display_recovery: false, plugin_edit_display: 0 };
            [false, true].map(|live| {
                let budget = budget();
                let records = open(&store, &conversations, revision, &budget);
                let mut pass = DisplayPass::new(records, &host, &scripts, None, live, &budget).unwrap();
                let text = Text::from_str("Aster smiles", &budget).unwrap();
                let Step::Done(output) = pass.start(DisplayScriptRow::Stored(0), &text, &budget).unwrap() else { panic!("a row asked its host") };
                assert_eq!(output.emotions.iter().map(|(_, image)| image.as_unicode().unwrap()).collect::<Vec<_>>(), ["emotion/000003.png"]);
                drop((output, pass));
                let without_lookup = budget.peak_bytes();
                let records = open(&store, &conversations, revision, &budget);
                assert_eq!(find(&records, &["ASSET 000007", "module 000009", ":emotion 000011", "asset_000007.webp"], &budget),
                    json!([asset("asset/000007.png"), asset("module/000009.png"), {"srcPaths": ["emotion/000011.png"]}, asset("asset/000007.png")]));
                (without_lookup, budget.peak_bytes())
            })
        };
        assert_eq!(peaks(400), peaks(800));
    });
}

/// Indexing a long list takes far longer than a text, and one card has many texts.
#[test]
fn the_texts_and_the_display_of_a_character_share_an_index_until_two_others_were_opened() {
    on_stack(|| {
        let assets = numbered("asset", 400);
        let mut library = database(&assets, &json!([]), &[]);
        for id in ["second", "third"] {
            let mut other = library["characters"][0].clone();
            other["chaId"] = json!(id);
            other["additionalAssets"] = numbered(id, 400);
            library["characters"].as_array_mut().unwrap().push(other);
        }
        let (_directory, store, _) = stored(&library);
        let (revision, access) = (store.revision().unwrap(), shared(store).1);
        // What one text opens and drops again.
        let text = |id: &str| {
            let target = RecordTarget { character_id: Some(id.to_owned()), conversation_id: None, preset_id: None };
            let records = StoredConversation::evaluation(&access, &target, None).unwrap();
            let list = records.list(AssetOwner::Additional).unwrap();
            // The page sends the list again with another unsaved field.
            let mut unsaved = Vec::new();
            let fields = json!({"desc": "new", "additionalAssets": if id == "character" { assets.clone() } else { numbered(id, 400) }});
            unsaved_character(&fields.to_string(), records.known_lists(), &mut unsaved).unwrap().unwrap();
            assert!(Arc::ptr_eq(&list, &unsaved[0]));
            list
        };
        let index = Arc::downgrade(&text("character"));
        let budget = budget();
        let display = open(&access, &Conversations::default(), revision, &budget);
        assert!(Arc::ptr_eq(&index.upgrade().unwrap(), &lists(&display).unwrap().list(AssetOwner::Additional).unwrap()));
        drop(display);
        text("second");
        assert!(Arc::ptr_eq(&index.upgrade().unwrap(), &text("character")));
        text("second");
        assert!(index.upgrade().is_some());
        text("third");
        assert!(index.upgrade().is_none());
    });
}

/// Puts `database` in place of the library in `store` and returns the new revision.
pub(crate) fn replace(store: &Mutex<PersistentStore>, database: &Json) -> i64 {
    let mut store = store.lock().unwrap();
    let mut root = database.clone();
    let mut take = |name: &str| root.as_object_mut().unwrap().remove(name).unwrap();
    let (characters, presets) = (take("characters"), take("botPresets"));
    let (stage, revision) = (store.replace_begin().unwrap().staging_id, store.revision().unwrap());
    store.replace_put_root(&stage, &root).unwrap();
    store.replace_put_presets(&stage, presets.as_array().unwrap()).unwrap();
    store.replace_add_characters(&stage, characters.as_array().unwrap()).unwrap();
    store.replace_commit(&stage, Some(revision)).unwrap();
    store.revision().unwrap()
}

#[test]
fn a_later_revision_finds_its_own_assets_and_keeps_the_index_of_each_unchanged_list() {
    on_stack(|| {
        let (character, module, emotions) = (numbered("asset", 400), numbered("module", 400), json!([]));
        let (_directory, store, _) = stored(&database(&character, &emotions, &[module.clone()]));
        let first = store.revision().unwrap();
        let (store, access) = shared(store);
        let (conversations, budget) = (Conversations::default(), budget());
        let at = |revision| open(&access, &conversations, revision, &budget);
        let names = ["asset 000003", "module 000003", "module_000003"];
        let list = |records: &DisplayRecords, owner| lists(records).unwrap().list(owner).unwrap();

        let records = at(first);
        assert_eq!(find(&records, &names, &budget), json!([asset("asset/000003.png"), asset("module/000003.png"), null]));
        let (old_character, old_module) = (list(&records, AssetOwner::Additional), list(&records, AssetOwner::Module(0)));

        let mut changed = character.clone();
        changed[3][1] = json!("asset/changed.png");
        // The module moves, and one before it has another list.
        let second = replace(&store, &database(&changed, &emotions, &[numbered("other", 400), module]));
        let later = at(second);
        assert_eq!(find(&later, &names, &budget), json!([asset("asset/changed.png"), asset("module/000003.png"), null]));
        assert_eq!(find(&later, &["other 000005"], &budget), json!([asset("other/000005.png")]));
        assert!(!Arc::ptr_eq(&old_character, &list(&later, AssetOwner::Additional)));
        assert!(Arc::ptr_eq(&old_module, &list(&later, AssetOwner::Module(1))));
        // A display of the earlier revision keeps reading that one.
        assert_eq!(find(&records, &names, &budget), json!([asset("asset/000003.png"), asset("module/000003.png"), null]));
    });
}

/// Each row shows the lorebooks of its own revision and chat, and an unchanged one stays parsed for the later rows.
#[test]
fn a_row_after_a_lorebook_changed_shows_the_new_entries() {
    on_stack(|| {
        let library = |global: &str, local: &str| {
            let mut library = database(&json!([]), &json!([]), &[json!([])]);
            // Without a version the entries are read in the form a load gives them.
            let mut module = lore("module", 200);
            for entry in module.as_array_mut().unwrap() { entry.as_object_mut().unwrap().remove("bookVersion"); }
            library["modules"][0]["lorebook"] = module;
            let character = &mut library["characters"][0];
            character["customscript"] = json!([{"comment": "", "in": "smiles", "out": "{{lorebook}}", "type": "editdisplay"}]);
            character["globalLore"] = lore(global, 200);
            character["chats"][0]["localLore"] = lore(local, 200);
            let mut other = character["chats"][0].clone();
            (other["id"], other["name"], other["localLore"]) = (json!("other"), json!("Other"), lore("other chat", 200));
            character["chats"].as_array_mut().unwrap().push(other);
            library
        };
        let (_directory, store, _) = stored(&library("old", "chat"));
        let first = store.revision().unwrap();
        let (store, access) = shared(store);
        let conversations = Conversations::default();
        let host: DisplayHost = serde_json::from_value(json!({"viewportWidth": 800, "viewportHeight": 600, "browserLanguage": "en-US",
            "appVersion": "1.0.0", "tauri": true, "currentTime": 10000.0, "timeZone": {"transitions": [[-1000, 0]], "end": 100000}})).unwrap();
        // The first word of each comment a row lists, in order, and the parsed module lorebook.
        let row = |revision: i64, conversation_id: &str| {
            let budget = budget();
            let open = conversations.open(&access, &DisplayTarget { conversation_id, ..TARGET }, revision, None, &budget).unwrap();
            let records = open.display(History::new(open.clone(), 1, &[]).unwrap(), &budget).unwrap();
            let module = lists(&records).unwrap().list(AssetOwner::ModuleLore(0)).unwrap();
            let scripts = DisplayScriptHost { regex_excluded: false, display_recovery: false, plugin_edit_display: 0 };
            let mut pass = DisplayPass::new(records, &host, &scripts, None, true, &budget).unwrap();
            let Step::Done(output) = pass.start(DisplayScriptRow::Stored(0), &Text::from_str("smiles", &budget).unwrap(), &budget).unwrap()
                else { panic!("a row asked its host") };
            let entries: Vec<String> = serde_json::from_str(output.text.as_unicode().unwrap()).unwrap();
            assert_eq!(entries.len(), 600);
            let mut names: Vec<String> = entries.iter().map(|entry| serde_json::from_str::<Json>(entry).unwrap())
                .map(|entry| { assert_eq!(entry["bookVersion"], 2); entry["comment"].as_str().unwrap().split(' ').next().unwrap().to_owned() }).collect();
            names.dedup();
            (names, module.values().unwrap())
        };
        let (names, module) = row(first, "conversation");
        assert_eq!(names, ["old", "chat", "module"]);
        assert_eq!(row(first, "other").0, ["old", "other", "module"]);
        let second = replace(&store, &library("new", "changed"));
        let (names, later) = row(second, "conversation");
        assert_eq!(names, ["new", "changed", "module"]);
        assert!(Arc::ptr_eq(&module, &later));
    });
}
