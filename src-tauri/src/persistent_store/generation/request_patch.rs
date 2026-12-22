use super::{invalid, send_effect_unit_keys, Connection, ConversationMutation, ListenerUnit, ScriptDelta,
    StoreError, StoreResult, Target, UnitMutation, Value, WorkingSetCommit};
use super::super::{query, ConversationPatch};
use risunest_sync_wire::payload_value;
use rusqlite::params;
use serde_json::Map;
use std::collections::{BTreeMap, BTreeSet};

// One target may also update a separate response variant carrier.
const MAX_TARGETS: usize = 64;
const MAX_FIELD_BYTES: usize = 1_048_576;

fn rejected() -> StoreError { invalid("request-patch") }

fn changes<'a>(old: &'a Map<String, Value>, new: &'a Map<String, Value>) -> impl Iterator<Item = &'a String> {
    old.keys().filter(move |key| !new.contains_key(*key))
        .chain(new.keys().filter(move |key| old.get(*key) != new.get(*key)))
}

fn encoded(value: &Value) -> StoreResult<Vec<u8>> {
    payload_value::encode(value).map_err(|_| rejected())
}

fn variables(old: Option<&Value>, value: &Value, mut script: Option<&mut ScriptDelta>) -> StoreResult<bool> {
    let empty = Map::new();
    let old = match old {
        None | Some(Value::Null) => &empty,
        Some(Value::Object(map)) => map,
        _ => return Err(rejected()),
    };
    let new = value.as_object().ok_or_else(rejected)?;
    let mut count = 0;
    let mut graph_changed = false;
    for name in changes(old, new) {
        if let (Some(a), Some(b)) = (old.get(name), new.get(name)) {
            if encoded(a)? == encoded(b)? { return Err(rejected()); }
        }
        count += 1;
        if count > MAX_TARGETS || name.encode_utf16().all(risunest_ir::text::is_whitespace)
            || !matches!(new.get(name), None | Some(Value::String(_) | Value::Bool(_) | Value::Number(_))) {
            return Err(rejected());
        }
        graph_changed |= name == "$graphmem_graph";
        if let Some(script) = &mut script {
            script.changes.push((name.clone(), new.get(name).cloned()));
        }
    }
    if count == 0 { return Err(rejected()); }
    Ok(graph_changed)
}

// The variables a conversation patch leaves. Any other field it names is refused.
fn patched_variables(old: Option<&Value>, patch: &ConversationPatch) -> StoreResult<Value> {
    if !patch.delete.is_empty() { return Err(rejected()); }
    match (patch.set.as_slice(), &patch.scriptstate) {
        ([(field, value)], None) if field == "scriptstate" => Ok(value.clone()),
        ([], Some(edits)) => {
            let mut map = match old {
                None => Map::new(),
                Some(Value::Object(map)) => map.clone(),
                _ => return Err(rejected()),
            };
            let mut keys = BTreeSet::new();
            if edits.set.len() + edits.delete.len() > MAX_TARGETS
                || edits.set.iter().map(|(key, _)| key).chain(&edits.delete).any(|key| !keys.insert(key)) { return Err(rejected()); }
            for key in &edits.delete { map.shift_remove(key); }
            for (key, value) in &edits.set { map.insert(key.clone(), value.clone()); }
            Ok(Value::Object(map))
        }
        _ => Err(rejected()),
    }
}

fn plugin_field(name: &str) -> bool {
    name.starts_with("__") && name.len() > 2 && name != "__proto__"
}

fn selected(row: &Value) -> Option<(usize, &[Value])> {
    let variants = row.get("responseVariants")?;
    let id = variants.get("selectedId")?;
    let candidates = variants.get("candidates")?.as_array()?;
    let index = candidates.iter().position(|candidate| candidate.get("id") == Some(id))?;
    Some((index, candidates[index].get("messages")?.as_array()?))
}

fn same_except(old: &Value, new: &Value, field: &str) -> bool {
    matches!((old.as_object(), new.as_object()), (Some(a), Some(b)) if changes(a, b).all(|key| key == field))
}

// The journal can verify this shape across multiple owned writes. At admission each
// changed snapshot must also match the live row and the first carrier in its turn.
pub(super) fn metadata_only(original: &Value, proposed: &Value) -> bool {
    let (Some(old), Some(new)) = (original.as_object(), proposed.as_object()) else { return false };
    if changes(old, new).any(|name| name != "responseVariants" && !plugin_field(name)) { return false; }
    if old.get("responseVariants") == new.get("responseVariants") { return true; }
    let (Some((a, before)), Some((b, after))) = (selected(original), selected(proposed)) else { return false };
    let (left, right) = (&old["responseVariants"], &new["responseVariants"]);
    if a != b || before.len() != after.len() || !same_except(left, right, "candidates") { return false; }
    let (Some(left), Some(right)) = (left["candidates"].as_array(), right["candidates"].as_array()) else { return false };
    left.len() == right.len() && left.iter().zip(right).enumerate().all(|(index, (x, y))| {
        if index == a { same_except(x, y, "messages") } else { x == y }
    })
}

// A stale snapshot can be refreshed even when setting a field to its existing value.
fn edits(index: i64, original: &Value, proposed: &Value, targets: &mut BTreeMap<i64, Option<i64>>) -> StoreResult<()> {
    if !metadata_only(original, proposed) { return Err(rejected()); }
    let (Some(old), Some(new)) = (original.as_object(), proposed.as_object()) else { return Err(rejected()) };
    for name in changes(old, new) {
        if name != "responseVariants" {
            if let Some(value) = new.get(name) {
                let bytes = encoded(value)?;
                if bytes.len() > MAX_FIELD_BYTES { return Err(rejected()); }
                if let Some(previous) = old.get(name) {
                    if encoded(previous)? == bytes { return Err(rejected()); }
                }
            }
            targets.entry(index).or_default();
            continue;
        }
        let (_, before) = selected(original).ok_or_else(rejected)?;
        let (_, after) = selected(proposed).ok_or_else(rejected)?;
        for (distance, (x, y)) in before.iter().zip(after).rev().enumerate() {
            if x == y { continue; }
            if !y.is_object() || encoded(x)? == encoded(y)? { return Err(rejected()); }
            let source = index - distance as i64;
            if source < 0 || targets.entry(source).or_default().replace(index).is_some()
                || targets.len() > MAX_TARGETS { return Err(rejected()); }
        }
    }
    if targets.len() > MAX_TARGETS { return Err(rejected()); }
    Ok(())
}

fn mirrors(connection: &Connection, target: &Target, proposed: &BTreeMap<i64, &Value>,
    mut targets: BTreeMap<i64, Option<i64>>) -> StoreResult<()> {
    let mut read = connection.prepare_cached(
        "SELECT message_index, value FROM messages WHERE generation = ?1 AND character_id = ?2 AND conversation_id = ?3
         AND message_index >= ?4 ORDER BY message_index")?;
    while let Some((&start, _)) = targets.first_key_value() {
        let mut rows = read.query(params![target.library_identity, target.character_id, target.conversation_id, start])?;
        let mut pending = BTreeMap::new();
        let mut next = start;
        while let Some(row) = rows.next()? {
            let index: i64 = row.get(0)?;
            if index != next { return Err(rejected()); }
            next += 1;
            let stored: Value;
            let message = if let Some(&replacement) = proposed.get(&index) { replacement } else {
                stored = serde_json::from_str(&row.get::<_, String>(1)?)?;
                &stored
            };
            if index > start && message["role"] == "user" && message["isComment"] != true { break; }
            if let Some(required) = targets.remove(&index) {
                let fields = message.as_object().ok_or_else(rejected)?;
                let snapshot = fields.iter().filter(|(key, _)| *key != "responseVariants")
                    .map(|(k, v)| (k.clone(), v.clone())).collect();
                pending.insert(index, (required, Value::Object(snapshot)));
            }
            if let Some((_, snapshots)) = selected(message) {
                let first = index + 1 - snapshots.len() as i64;
                for (source, (required, snapshot)) in pending.split_off(&first) {
                    if required.is_some_and(|carrier| carrier != index) || snapshots[(source - first) as usize] != snapshot {
                        return Err(rejected());
                    }
                }
            }
            if pending.is_empty() { break; }
        }
        if next == start || pending.values().any(|(required, _)| required.is_some()) { return Err(rejected()); }
    }
    Ok(())
}

pub(super) struct Validated {
    pub(super) units: BTreeSet<ListenerUnit>,
    pub(super) graph_changed: bool,
    // The replacement range, the place in it and the original of the row the reply continues, read under the same lease
    // as validation.
    pub(super) changed_tail: Option<(usize, usize, Value)>,
}

pub(super) fn validate(connection: &Connection, target: &Target, commit: &WorkingSetCommit,
    conversation: &Value, total_messages: i64, tail: i64, mut script: Option<&mut ScriptDelta>) -> StoreResult<Validated> {
    let mut written = BTreeSet::new();
    let mut graph_changed = false;
    match commit.unit_mutations.as_deref().unwrap_or_default() {
        [] => {}
        [UnitMutation::Set { key, value }] if *key == send_effect_unit_keys(target)?.variables => {
            graph_changed = variables(conversation.get("scriptstate"), value, script.as_deref_mut())?;
            written.insert(ListenerUnit::Variables);
        }
        _ => return Err(rejected()),
    }

    let mut proposed = BTreeMap::new();
    let mut targets = BTreeMap::new();
    let mut changed_tail = None;
    for (range, mutation) in commit.conversations.as_deref().unwrap_or_default().iter().enumerate() {
        let ConversationMutation::ReplaceRange { character_id, conversation_id, start, delete_count, messages,
            conversation: None, configured_index: None, patch } = mutation else { return Err(rejected()) };
        if character_id != &target.character_id || conversation_id != &target.conversation_id
            || *start < 0 || messages.is_empty() && patch.is_none() || *delete_count != messages.len() as i64
            || *start > total_messages - *delete_count || proposed.len() + messages.len() > MAX_TARGETS * 2 {
            return Err(rejected());
        }
        if let Some(patch) = patch {
            let old = conversation.get("scriptstate");
            graph_changed = variables(old, &patched_variables(old, patch)?, script.as_deref_mut())?;
            if !written.insert(ListenerUnit::Variables) { return Err(rejected()); }
        }
        let count = proposed.len();
        query::visit_message_rows_reverse(connection, &target.library_identity, character_id, conversation_id, *start..*start + *delete_count,
            |index, original| -> StoreResult<bool> {
                let replacement = &messages[(index - *start) as usize];
                if proposed.insert(index, replacement).is_some() { return Err(rejected()); }
                edits(index, &original, replacement, &mut targets)?;
                if replacement != &original {
                    if let Some(script) = &mut script { script.patched_rows.push(index as usize); }
                    if index == tail { changed_tail = Some((range, (index - *start) as usize, original)); }
                }
                Ok(true)
            })?;
        if proposed.len() != count + messages.len() { return Err(rejected()); }
    }
    if !targets.is_empty() {
        mirrors(connection, target, &proposed, targets)?;
        written.insert(ListenerUnit::Messages);
    }
    if written.is_empty() { return Err(rejected()); }
    Ok(Validated { units: written, changed_tail, graph_changed })
}
