use super::{bind, finish, now_millis, output_observation, phase, reply, serve, setup_database, Harness, Phase, SyncTarget};
use crate::persistent_store::{AssetAlias, PersistentStore, WorkingSetCommit};
use risunest_sync_wire::{stamp::Stamp, unit::UnitValue};
use serde_json::{json, Value};
use std::collections::BTreeMap;

const MESSAGES: &str = r#"["messages","character","conversation"]"#;

type Rows = BTreeMap<String, (Stamp, UnitValue)>;

// Every row of a unit table; the outbox only under the current binding's authority.
fn rows(store: &PersistentStore, table: &str) -> Rows {
    let authority = store.lww_binding_authority().unwrap().0.to_string();
    let filter = if table == "lww_outbox" { "authority=?1" } else { "?1=?1" };
    store.library_rows().prepare(&format!("SELECT key,stamp,value FROM {table} WHERE {filter}")).unwrap()
        .query_map([authority], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?))).unwrap()
        .map(|row| {
            let (key, stamp, value) = row.unwrap();
            (key, (serde_json::from_str(&stamp).unwrap(), serde_json::from_str(&value).unwrap()))
        })
        .collect()
}

// An inline unit as the JSON it holds. The messages unit names its pages, whose rows hold per-run identities and
// times, so the stored rows stand for it.
fn value(key: &str, value: &UnitValue) -> Value {
    if key == MESSAGES { return json!("stored rows"); }
    match value.validated_inline().unwrap() { Some((_, value)) => value, None => serde_json::to_value(value).unwrap() }
}

// The outbox keys in stamp order, keys of one stamp together; the stamp values themselves differ per run.
fn stamp_order(rows: &Rows) -> Vec<Vec<String>> {
    let mut ordered = rows.iter().map(|(key, (stamp, _))| (stamp, key)).collect::<Vec<_>>();
    ordered.sort();
    let mut groups: Vec<(&Stamp, Vec<String>)> = Vec::new();
    for (stamp, key) in ordered {
        match groups.last_mut() {
            Some((last, keys)) if *last == stamp => keys.push(key.clone()),
            _ => groups.push((stamp, vec![key.clone()])),
        }
    }
    groups.into_iter().map(|(_, keys)| keys).collect()
}

fn observe(harness: &Harness, from: u64, to: u64) -> Value {
    let (units, outbox) = (rows(&harness.store, "lww_units"), rows(&harness.store, "lww_outbox"));
    let values = |rows: &Rows| rows.iter().map(|(key, (_, unit))| (key.clone(), value(key, unit))).collect::<BTreeMap<_, _>>();
    let mut messages = harness.messages();
    let output = output_observation(&messages.pop().unwrap(), from, to);
    let interaction = harness.store.read_character("character", None).unwrap().unwrap().value["lastInteraction"].as_u64();
    json!({
        "units": values(&units), "outbox": values(&outbox), "outboxStampOrder": stamp_order(&outbox),
        "storedMessages": messages, "output": output,
        // Neither is a unit: a send writes them on this device only.
        "statics": harness.store.read_root(None).unwrap().value["statics"],
        "interactionWithinSend": interaction.is_some_and(|time| time >= from && time <= to),
    })
}

#[tokio::test]
#[ignore = "requires the real TypeScript sync-bound Ollama send capture"]
async fn sync_bound_send_stores_and_queues_what_the_typescript_send_does() {
    let path = std::env::var_os("RISUNEST_OLLAMA_SYNC_BOUND_ORACLE").expect("synthetic TS sync-bound capture");
    let oracle: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(oracle["schema"], 1);
    let server = serve(vec![reply(r#""Synthetic bound response.""#, None)]).await;
    let mut database = oracle["database"].clone();
    database["ollamaURL"] = json!(server.origin);
    let target = SyncTarget::Server("synthetic-server".into());

    // The TS send's commits, through the commit the app's TS route calls, on a store bound to a sync target.
    let mut replay = setup_database(database.clone());
    bind(&mut replay.store, target.clone());
    for envelope in oracle["commits"].as_array().unwrap() {
        let mut commit: WorkingSetCommit = serde_json::from_value(envelope["commit"].clone()).unwrap();
        let aliases: Vec<AssetAlias> = serde_json::from_value(envelope["assetAliases"].clone()).unwrap();
        commit.expected_revision = replay.store.revision().unwrap();
        replay.store.commit_with_asset_aliases(&commit, &aliases).unwrap();
    }
    let window = &oracle["window"];
    let typescript = observe(&replay, window["started"].as_u64().unwrap(), window["ended"].as_u64().unwrap());

    let mut native = setup_database(database);
    bind(&mut native.store, target);
    let from = now_millis();
    let ready = native.ready().await;
    let execution = finish(native.execute(ready)).await;
    let to = now_millis();
    assert_eq!(phase(&execution), Phase::Completed);
    assert_eq!(server.requests().len(), 1);
    let observed = observe(&native, from, to);

    if let Some(output) = std::env::var_os("RISUNEST_OLLAMA_SYNC_BOUND_OBSERVED") {
        std::fs::write(output, serde_json::to_vec_pretty(&json!({"typescript": typescript, "native": observed})).unwrap()).unwrap();
    }
    assert!(typescript["outbox"].get(MESSAGES).is_some());
    assert_eq!(observed, typescript);
}
