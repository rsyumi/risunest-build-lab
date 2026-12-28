use super::{bind, finish, gated, now_millis, output_observation, phase, reply, serve, setup_database, Harness, Phase, SyncTarget};
use crate::persistent_store::lww::{ApplyReceive, Change, Header, MessageLocator, Progress, StageReceive};
use crate::persistent_store::{AssetAlias, PersistentStore, WorkingSetCommit};
use risunest_sync_wire::{stamp::Stamp, unit::{UnitKey, UnitValue}};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::sync::Notify;

const MESSAGES: &str = r#"["messages","character","conversation"]"#;
const LAST_MEMORY: &str = r#"["conversation","character","conversation","lastMemory"]"#;
const REMOTE_WRITER: &str = "00000000-0000-4000-8000-000000000001";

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

// A change from another device, stamped after everything this store has issued, received while the target
// conversation is generating. Returns what the apply reported.
fn receive_remote(store: &mut PersistentStore, key: &str, value: &Value) -> Value {
    let issued = store.lww_clock_state().unwrap().issued.unwrap();
    let stamp = Stamp { physical_ms: (issued.physical_ms.0 + 1).into(), logical: 0, writer_id: REMOTE_WRITER.into() };
    let header = Header { binding_authority: store.lww_binding_authority().unwrap(), request_id: uuid::Uuid::new_v4().to_string() };
    let key: UnitKey = serde_json::from_value(json!(key)).unwrap();
    let change = Change { key: key.clone(), stamp, value: UnitValue::inline(&serde_json::to_vec(value).unwrap()).unwrap() };
    store.lww_stage_receive(&StageReceive { header: header.clone(), changes: vec![change],
        progress: Progress { kind: "server".into(), cursor: 1.into(), writer_id: None }, admitted_time_upper_ms: u64::MAX.into() }).unwrap();
    let generating = vec![MessageLocator { character_id: "character".into(), conversation_id: "conversation".into(), start: None }];
    let applied = store.lww_apply_receive(&ApplyReceive { header: header.clone(), generating }).unwrap();
    store.lww_finish_receive(&header).unwrap();
    json!({"affected": applied.affected_keys, "held": applied.held_keys, "deferred": applied.deferred_keys})
}

// The TS send's commits, through the commit the app's TS route calls, on a store bound to a sync target. A receive
// entry applies that remote change where the TS send took it; what each apply reported is returned.
fn replay(oracle: &Value, database: Value, target: SyncTarget) -> (Harness, Vec<Value>) {
    let mut replay = setup_database(database);
    bind(&mut replay.store, target);
    let mut applied = Vec::new();
    for envelope in oracle["commits"].as_array().unwrap() {
        if let Some(change) = envelope.get("receive") {
            applied.push(receive_remote(&mut replay.store, change["key"].as_str().unwrap(), &change["value"]));
            continue;
        }
        let mut commit: WorkingSetCommit = serde_json::from_value(envelope["commit"].clone()).unwrap();
        let aliases: Vec<AssetAlias> = serde_json::from_value(envelope["assetAliases"].clone()).unwrap();
        commit.expected_revision = replay.store.revision().unwrap();
        replay.store.commit_with_asset_aliases(&commit, &aliases).unwrap();
    }
    (replay, applied)
}

fn observe_replay(oracle: &Value, replay: &Harness) -> Value {
    let window = &oracle["window"];
    observe(replay, window["started"].as_u64().unwrap(), window["ended"].as_u64().unwrap())
}

fn read_oracle(variable: &str) -> Value {
    let path = std::env::var_os(variable).expect("synthetic TS sync-bound capture");
    let oracle: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(oracle["schema"], 1);
    oracle
}

#[tokio::test]
#[ignore = "requires the real TypeScript sync-bound Ollama send capture"]
async fn sync_bound_send_stores_and_queues_what_the_typescript_send_does() {
    let oracle = read_oracle("RISUNEST_OLLAMA_SYNC_BOUND_ORACLE");
    let server = serve(vec![reply(r#""Synthetic bound response.""#, None)]).await;
    let mut database = oracle["database"].clone();
    database["ollamaURL"] = json!(server.origin);
    let target = SyncTarget::Server("synthetic-server".into());
    let typescript = observe_replay(&oracle, &replay(&oracle, database.clone(), target.clone()).0);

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

// What the receive's apply reported, the stored `lastMemory` unit's writer and its stamp against the stored
// `messages` unit; the outbox may no longer hold either key once a remote stamp wins.
fn received_observation(store: &PersistentStore, applied: Value) -> Value {
    let units = rows(store, "lww_units");
    let pair = units.iter().filter(|(key, _)| [LAST_MEMORY, MESSAGES].contains(&key.as_str()))
        .map(|(key, row)| (key.clone(), row.clone())).collect::<Rows>();
    let writer = if units[LAST_MEMORY].0.writer_id == REMOTE_WRITER { "remote" } else { "this device" };
    json!({"applied": applied, "lastMemoryWriter": writer, "unitStampOrder": stamp_order(&pair)})
}

#[tokio::test]
#[ignore = "requires the real TypeScript sync-bound Ollama send capture with a remote lastMemory"]
async fn sync_bound_send_keeps_a_remote_last_memory_received_during_its_request_as_the_typescript_send_does() {
    let oracle = read_oracle("RISUNEST_OLLAMA_SYNC_BOUND_RECEIVE_ORACLE");
    let received = oracle["commits"].as_array().unwrap().iter().filter_map(|entry| entry.get("receive")).collect::<Vec<_>>();
    let [received] = received.as_slice() else { panic!("the capture holds one receive") };
    assert_eq!(received["key"], LAST_MEMORY);
    let release = Arc::new(Notify::new());
    let server = serve(vec![gated(&release, reply(r#""Synthetic bound response.""#, None))]).await;
    let mut database = oracle["database"].clone();
    database["ollamaURL"] = json!(server.origin);
    let target = SyncTarget::Server("synthetic-server".into());
    let (replayed, mut applied) = replay(&oracle, database.clone(), target.clone());
    let mut typescript = observe_replay(&oracle, &replayed);
    typescript["received"] = received_observation(&replayed.store, applied.remove(0));

    // The run has reserved, prepared and sent its request; the remote change lands before its terminal commit.
    let mut native = setup_database(database);
    bind(&mut native.store, target);
    let from = now_millis();
    let ready = native.ready().await;
    let task = native.execute(ready);
    server.seen().await;
    let applied = receive_remote(&mut native.store, LAST_MEMORY, &received["value"]);
    release.notify_one();
    let execution = finish(task).await;
    let to = now_millis();

    let output = std::env::var_os("RISUNEST_OLLAMA_SYNC_BOUND_RECEIVE_OBSERVED");
    let write = |native: &Value| if let Some(output) = &output {
        std::fs::write(output, serde_json::to_vec_pretty(&json!({"typescript": &typescript, "native": native})).unwrap()).unwrap();
    };
    write(&json!({"phase": format!("{:?}", phase(&execution)), "requests": server.requests().len(), "applied": &applied}));
    assert_eq!(phase(&execution), Phase::Completed);
    assert_eq!(server.requests().len(), 1);
    let mut observed = observe(&native, from, to);
    observed["received"] = received_observation(&native.store, applied);
    write(&observed);
    assert_eq!(typescript["units"][LAST_MEMORY], oracle["storedLastMemory"]);
    assert_eq!(observed, typescript);
}
