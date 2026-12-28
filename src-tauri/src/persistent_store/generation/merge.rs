//! Writes a send planned on the conversation it read, placed in the conversation as it is now.

use super::*;
use crate::native_generation::preparation_effects::{PreparedMemory, PreparedMessages};
use serde_json::Map;

/// A message the edits leave. `base` counts the replaced messages. When that message is not found now, its edits are left
/// out: it is gone, or it has no ID of its own and stays as it is.
pub(super) enum PlannedRow<'a> {
    /// A message stored whole, added or in the place of `base`.
    New { row: &'a Value, base: Option<usize> },
    Kept { base: usize, set: Vec<(&'a String, &'a Value)>, removed: Vec<&'a String> },
}

/// The replaced messages, by their IDs, among the `count` messages the edits were planned on.
pub(super) struct PlannedRange<'a> {
    pub(super) start: i64,
    pub(super) count: i64,
    pub(super) before: Option<&'a str>,
    pub(super) base: Vec<Option<&'a str>>,
    pub(super) rows: Vec<PlannedRow<'a>>,
    /// The row to write even when the edits leave it as it is.
    pub(super) written: Option<usize>,
}

pub(super) struct PlacedRows {
    pub(super) start: i64,
    pub(super) delete_count: i64,
    pub(super) rows: Vec<Value>,
    /// Where each planned row then is. `None` for a message that is gone.
    pub(super) positions: Vec<Option<i64>>,
    /// Where the message before the edits is.
    pub(super) before: Option<i64>,
}

impl PlacedRows {
    pub(super) fn added(&self) -> i64 { self.rows.len() as i64 - self.delete_count }
    /// Where a message outside the written range then is.
    pub(super) fn moved(&self, index: i64) -> i64 { if index < self.start { index } else { index + self.added() } }
}

pub(super) fn message_id(row: &Value) -> Option<&str> { row["chatId"].as_str().filter(|id| !id.is_empty()) }

fn stored_rows(db: &Connection, target: &Target, start: i64, end: i64) -> StoreResult<Vec<Value>> {
    let mut read = db.prepare_cached(
        "SELECT value FROM messages WHERE generation = ?1 AND character_id = ?2 AND conversation_id = ?3
         AND message_index >= ?4 AND message_index < ?5 ORDER BY message_index")?;
    let mut rows = read.query(params![target.library_identity, target.character_id, target.conversation_id, start, end])?;
    let mut stored = Vec::new();
    while let Some(row) = rows.next()? {
        let rusqlite::types::ValueRef::Text(bytes) = row.get_ref(0)? else { return Err(invalid("invalid-message")) };
        stored.push(serde_json::from_slice(bytes)?);
    }
    if usize::try_from(end - start).ok() != Some(stored.len()) { return Err(invalid("history-gap")); }
    Ok(stored)
}

fn planned(edits: &PreparedMessages) -> Vec<PlannedRow<'_>> {
    edits.rows.iter().zip(&edits.origins).map(|(row, base)| match base.and_then(|base| Some((base, edits.base[base].as_object()?, row.as_object()?))) {
        Some((base, old, new)) => PlannedRow::Kept { base,
            set: new.iter().filter(|(field, value)| old.get(*field) != Some(*value)).collect(),
            removed: old.keys().filter(|field| !new.contains_key(*field)).collect() },
        None => PlannedRow::New { row, base: *base },
    }).collect()
}

/// A message of another writer stays behind the message it follows, after what the edits add there. Messages the edits
/// leave in their order stay in the order they are in now.
pub(super) fn place(db: &Connection, target: &Target, total: i64, planned: &PlannedRange<'_>) -> StoreResult<PlacedRows> {
    let find = |id: Option<&str>| match id.filter(|id| !id.is_empty()) { Some(id) => reroll::output_position(db, target, id), None => Ok(None) };
    let mut ids: BTreeMap<&str, usize> = BTreeMap::new();
    for id in planned.base.iter().flatten() { *ids.entry(*id).or_default() += 1; }
    let base = planned.base.iter().map(|id| find(id.filter(|id| ids[id] == 1))).collect::<StoreResult<Vec<_>>>()?;
    let before = find(planned.before)?;
    let at_end = planned.start + planned.base.len() as i64 == planned.count;
    let first = before.map(|index| index + 1).into_iter().chain(base.iter().flatten().copied()).min()
        .unwrap_or(if at_end { total } else { planned.start.min(total) });
    let end = base.iter().flatten().max().map_or(first, |last| last + 1).max(first);
    let stored = stored_rows(db, target, first, end)?;
    let mut kept: Vec<(usize, usize, i64)> = planned.rows.iter().enumerate().filter_map(|(at, row)| match row {
        PlannedRow::Kept { base: from, .. } => Some((at, *from, base[*from]?)),
        PlannedRow::New { .. } => None,
    }).collect();
    if kept.is_sorted_by_key(|(_, from, _)| *from) { kept.sort_by_key(|(.., position)| *position); }

    // What follows each kept message, by its position. Those before the first one follow `None`.
    let mut inserted: BTreeMap<Option<i64>, Vec<usize>> = BTreeMap::new();
    let mut follows = None;
    for (at, row) in planned.rows.iter().enumerate() {
        match row {
            PlannedRow::New { base: from, .. } => if from.is_none_or(|from| base[from].is_some()) { inserted.entry(follows).or_default().push(at) },
            PlannedRow::Kept { base: from, .. } => follows = base[*from].or(follows),
        }
    }
    let mut others: BTreeMap<Option<i64>, Vec<&Value>> = BTreeMap::new();
    let mut follows = None;
    for (index, row) in (first..).zip(&stored) {
        if kept.iter().any(|(.., position)| *position == index) { follows = Some(index); }
        else if !base.contains(&Some(index)) { others.entry(follows).or_default().push(row); }
    }

    let mut rows: Vec<Value> = Vec::new();
    let mut places = vec![None; planned.rows.len()];
    for kept in std::iter::once(None).chain(kept.iter().map(Some)) {
        if let Some((at, _, position)) = kept {
            let mut row = stored[(position - first) as usize].clone();
            if let (Some(fields), PlannedRow::Kept { set, removed, .. }) = (row.as_object_mut(), &planned.rows[*at]) {
                for field in removed { partial_rows::remove_field(fields, field); }
                for (field, value) in set { fields.insert((*field).clone(), (*value).clone()); }
                move_partial_row(fields, |_| None);
            }
            places[*at] = Some(rows.len());
            rows.push(row);
        }
        let position = kept.map(|(.., position)| *position);
        for at in inserted.remove(&position).into_iter().flatten() {
            let PlannedRow::New { row, base: from } = &planned.rows[at] else { continue };
            let mut row = (*row).clone();
            if is_partial(&row) {
                let now = match from { Some(from) => base[*from], None => find(message_id(&row))? };
                if let Some(fields) = row.as_object_mut() { move_partial_row(fields, |_| now.and_then(|index| usize::try_from(index).ok())); }
            }
            complete_rows(db, &target.library_identity, &target.character_id, &target.conversation_id, std::slice::from_mut(&mut row))?;
            places[at] = Some(rows.len());
            rows.push(row);
        }
        rows.extend(others.remove(&position).into_iter().flatten().cloned());
    }

    let written = planned.written.and_then(|at| places[at]);
    let mut prefix = rows.iter().zip(&stored).take_while(|(new, old)| new == old).count();
    if let Some(written) = written { prefix = prefix.min(written); }
    let mut suffix = rows[prefix..].iter().rev().zip(stored[prefix..].iter().rev()).take_while(|(new, old)| new == old).count();
    if let Some(written) = written { suffix = suffix.min(rows.len() - written - 1); }
    let index = |at: usize| first + at as i64;
    let positions = places.into_iter().map(|at| at.map(index)).collect();
    rows.truncate(rows.len() - suffix);
    rows.drain(..prefix);
    Ok(PlacedRows { start: index(prefix), delete_count: (stored.len() - prefix - suffix) as i64, rows, positions, before })
}

/// The stored rows a preparation's or a reply's edits replace.
pub(super) struct MessageEdits {
    pub(super) range: Option<ConversationMutation>,
    /// How many messages the conversation then has, without a stored reply.
    pub(super) count: i64,
    /// The ID of the last message the edits leave.
    pub(super) tail: Option<String>,
    /// The messages that are then behind the one a reroll starts from.
    pub(super) rows: Option<RerollRows>,
    pub(super) joined: Option<Joined>,
}

/// `count` leaves out a stored reply. `None` when a row to refresh is gone.
pub(super) fn message_edits(db: &Connection, record: &Record, plan: &PreparedVariablePlan, edits: &PreparedMessages, count: i64)
    -> StoreResult<Option<MessageEdits>> {
    let target = &record.target;
    let integer = |value: usize| i64::try_from(value).map_err(|_| invalid("variable-plan"));
    let (start, delete_count, base_count) = (integer(edits.start)?, integer(edits.base.len())?, integer(edits.base_count)?);
    if start + delete_count > base_count || edits.origins.len() != edits.rows.len()
        || edits.origins.iter().flatten().any(|base| *base >= edits.base.len()) { return Err(invalid("variable-plan")); }
    let range = |start, delete_count, messages| ConversationMutation::ReplaceRange { character_id: target.character_id.clone(),
        conversation_id: target.conversation_id.clone(), start, delete_count, messages, conversation: None, configured_index: None, patch: None };
    let at_end = start + delete_count == base_count;
    let stored_tail = record.preparation.as_ref().and_then(|preparation| preparation.tail_id.clone());
    let rows = record.preparation.as_ref().filter(|preparation| preparation.reroll_attempt.is_some() && (at_end || preparation.reroll_rows.is_some()))
        .and_then(|preparation| {
            // A start trigger that waited can have found messages behind the anchor.
            let (anchor, known) = match &preparation.reroll_rows {
                Some(rows) => (rows.anchor.as_str(), rows.count),
                None => (preparation.tail_id.as_deref()?, 0),
            };
            let is_anchor = |row: &Value| message_id(row) == Some(anchor);
            let (written, behind) = (i64::try_from(edits.rows.len()).ok()?, base_count - start - delete_count);
            let count = match edits.rows.iter().position(is_anchor) {
                Some(at) => written - i64::try_from(at).ok()? - 1 + behind,
                None if edits.base.iter().any(is_anchor) => return None,
                None if behind > known => known,
                None => (known - delete_count).max(0) + written,
            };
            Some(RerollRows { anchor: anchor.to_owned(), count })
        });
    // Only a Continue and a reroll find their place by the last message.
    let anchored = record.preparation.as_ref().is_some_and(|value| value.mode.is_continue() || value.reroll_attempt.is_some());
    let tail = if at_end {
        edits.rows.last().map_or(edits.before.as_deref(), message_id).filter(|id| anchored && id.len() <= 512).map(str::to_owned)
    } else { stored_tail };
    if record.joined.is_none() {
        if base_count != count { return Err(invalid("variable-plan")); }
        let mut messages = edits.rows.clone();
        complete_rows(db, &target.library_identity, &target.character_id, &target.conversation_id, &mut messages)?;
        let Some(messages) = patched(db, target, plan, start, messages)? else { return Ok(None) };
        return Ok(Some(MessageEdits { range: Some(range(start, delete_count, messages)), count: integer(edits.count())?, tail, rows, joined: None }));
    }
    let placed = place(db, target, record.fence.count, &PlannedRange { start, count: base_count, before: edits.before.as_deref(),
        base: edits.base.iter().map(message_id).collect(), rows: planned(edits), written: edits.rows.len().checked_sub(1).filter(|_| at_end) })?;
    let count = count + placed.added();
    // A Continue takes the last message its script left.
    let index = if !continues(record) && record.stream_place.is_none() { count }
        else if !at_end || !continues(record) { placed.moved(output_index(record)) }
        else {
            match placed.positions.last() {
                Some(Some(index)) => *index,
                Some(None) => return Ok(None),
                None => placed.before.unwrap_or(0),
            }
        };
    let joined = Joined { index, count };
    let written = placed.delete_count != 0 || !placed.rows.is_empty();
    Ok(Some(MessageEdits { range: written.then(|| range(placed.start, placed.delete_count, placed.rows)), count, tail, rows, joined: Some(joined) }))
}

// A plugin may refresh a whole selected candidate, including a snapshot of a row outside the history window. Reuse the
// committed rows only where SetData will write over them. The commit's expected revision guards the read.
fn patched(db: &Connection, target: &Target, plan: &PreparedVariablePlan, start: i64, mut messages: Vec<Value>) -> StoreResult<Option<Vec<Value>>> {
    if plan.patched_rows.is_empty() { return Ok(Some(messages)); }
    let mut read = db.prepare_cached(
        "SELECT message_index, value FROM messages WHERE generation = ?1 AND character_id = ?2 AND conversation_id = ?3
         AND message_index IN (SELECT value FROM json_each(?4))")?;
    let mut rows = read.query(params![target.library_identity, target.character_id, target.conversation_id,
        serde_json::to_string(&plan.patched_rows)?])?;
    let mut restored = 0;
    while let Some(row) = rows.next()? {
        let index: i64 = row.get(0)?;
        let outgoing = messages.get_mut((index - start) as usize).ok_or_else(|| invalid("output-edits"))?;
        let rusqlite::types::ValueRef::Text(bytes) = row.get_ref(1)? else { return Ok(None); };
        let data = outgoing.take().get_mut("data").map(Value::take);
        *outgoing = serde_json::from_slice(bytes)?;
        if !outgoing.is_object() { return Ok(None); }
        if let Some(data) = data { outgoing["data"] = data; }
        restored += 1;
    }
    Ok((restored == plan.patched_rows.len()).then_some(messages))
}

/// The entries the chat reply wrote to the memory graph and those a model call of its scripts wrote meanwhile. `None` when
/// one of the two did not only add entries to `original`.
pub(super) fn merged_graph(original: Option<&Value>, planned: &Value, current: Option<&Value>) -> Option<Value> {
    fn entries(value: Option<&Value>) -> Option<Vec<&str>> {
        let entries: Vec<&RawValue> = serde_json::from_str(value?.as_str()?).ok()?;
        Some(entries.into_iter().map(RawValue::get).collect())
    }
    // The tool starts a new graph in place of anything but a list.
    let read = entries(original).unwrap_or_default();
    let (planned, mut merged) = (entries(Some(planned))?, entries(current)?);
    if [&planned, &merged].into_iter().any(|graph| graph.len() <= read.len() || !graph.starts_with(&read)) { return None; }
    // Earlier writes of the same reply can be stored already, in their order, with entries of others between them.
    let mut missing = &planned[read.len()..];
    for entry in &merged[read.len()..] {
        if missing.first() == Some(entry) { missing = &missing[1..]; }
    }
    if missing.is_empty() { return current.cloned(); }
    merged.extend(missing);
    Some(Value::String(format!("[{}]", merged.join(","))))
}

/// A memory field this send wrote that another writer changed since the send read it. The newer data stays, and the
/// summaries this send made join it where their messages have none. `None` leaves the field alone.
pub(super) fn merged_memory(field: &str, planned: &PreparedMemory, current: Option<&Value>) -> Option<Value> {
    let made = planned.value.as_ref()?;
    let list = match field {
        "hypaV3Data" => "summaries",
        "hypaV2Data" => "mainChunks",
        // One text holds the summary and the message it reaches.
        "supaMemoryData" => return current.is_none_or(|value| value.is_null() || value == "").then(|| made.clone()),
        _ => return None,
    };
    let summaries = |data: Option<&Value>| data.and_then(|data| data[list].as_array()).cloned().unwrap_or_default();
    let memos = |summary: &Value| summary["chatMemos"].as_array().cloned().unwrap_or_default();
    let (known, newer) = (summaries(planned.original.as_ref()), summaries(current));
    let added: Vec<Value> = summaries(Some(made)).into_iter().filter(|summary| {
        let own = memos(summary);
        !own.is_empty() && !known.iter().any(|known| memos(known) == own)
            && !newer.iter().any(|newer| memos(newer).iter().any(|memo| own.contains(memo)))
    }).collect();
    if added.is_empty() { return None; }
    let mut data = match current {
        Some(Value::Object(data)) => data.clone(),
        _ => {
            let mut data = made.as_object().cloned().unwrap_or_else(Map::new);
            if list == "mainChunks" { data.insert("lastMainChunkID".into(), 0.into()); data.insert("chunks".into(), json!([])); }
            data
        }
    };
    let mut newer = newer;
    if list == "mainChunks" {
        let mut last = data.get("lastMainChunkID").and_then(Value::as_i64).unwrap_or(0)
            .max(newer.iter().filter_map(|chunk| chunk["id"].as_i64()).max().unwrap_or(0));
        let mut chunks = data.get("chunks").and_then(Value::as_array).cloned().unwrap_or_default();
        for mut summary in added {
            last += 1;
            let own = made["chunks"].as_array().into_iter().flatten().filter(|chunk| chunk["mainChunkID"] == summary["id"]);
            chunks.extend(own.map(|chunk| { let mut chunk = chunk.clone(); chunk["mainChunkID"] = last.into(); chunk }));
            summary["id"] = last.into();
            newer.push(summary);
        }
        data.insert("lastMainChunkID".into(), last.into());
        data.insert("chunks".into(), Value::Array(chunks));
    } else { newer.extend(added); }
    data.insert(list.into(), Value::Array(newer));
    Some(Value::Object(data))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_paid_summary_joins_newer_data_only_where_its_messages_have_none() {
        let memory = |field: &str, original: Value, value: Value, current: Value|
            merged_memory(field, &PreparedMemory { value: Some(value), original: Some(original) }, Some(&current));
        let summary = |text: &str, memos: &[&str]| json!({"text":text,"chatMemos":memos,"isImportant":false});
        let known = summary("Known.", &["a"]);
        let paid = summary("Paid.", &["b", "c"]);
        let v3 = |rows: &[&Value]| json!({"summaries":rows,"categories":["kept"]});
        let by_hand = summary("By hand.", &["z"]);
        for (newer, joined) in [
            (vec![&known, &by_hand], Some(vec![&known, &by_hand, &paid])),
            // The summary read before was removed by hand, so it stays away.
            (vec![], Some(vec![&paid])),
            (vec![&known, &summary("Also covers.", &["c", "d"])], None),
        ] {
            let mut current = v3(&newer);
            current["categories"] = json!(["newer"]);
            let expected = joined.map(|rows| { let mut value = v3(&rows); value["categories"] = json!(["newer"]); value });
            assert_eq!(memory("hypaV3Data", v3(&[&known]), v3(&[&known, &paid]), current), expected);
        }
        // HypaV2 numbers its summaries, and their chunks follow the number.
        let chunk = |id: i64, text: &str, memos: &[&str]| json!({"id":id,"text":text,"chatMemos":memos,"lastChatMemo":memos.last()});
        let merged = memory("hypaV2Data", json!({"lastMainChunkID":1,"mainChunks":[chunk(1, "Known.", &["a"])],"chunks":[{"mainChunkID":1,"text":"k"}]}),
            json!({"lastMainChunkID":2,"mainChunks":[chunk(1, "Known.", &["a"]), chunk(2, "Paid.", &["b"])],
                "chunks":[{"mainChunkID":1,"text":"k"},{"mainChunkID":2,"text":"p"}]}),
            json!({"lastMainChunkID":2,"mainChunks":[chunk(2, "Newer.", &["n"])],"chunks":[{"mainChunkID":2,"text":"n"}]})).unwrap();
        assert_eq!(merged, json!({"lastMainChunkID":3,"mainChunks":[chunk(2, "Newer.", &["n"]), chunk(3, "Paid.", &["b"])],
            "chunks":[{"mainChunkID":2,"text":"n"},{"mainChunkID":3,"text":"p"}]}));
        assert_eq!(memory("supaMemoryData", json!("read"), json!("paid"), json!("newer")), None);
        assert_eq!(memory("supaMemoryData", json!("read"), json!("paid"), json!("")), Some(json!("paid")));
        assert_eq!(memory("lastMemory", json!("read"), json!("paid"), json!("newer")), None);
    }
}

#[cfg(test)]
mod review_tests {
    use super::*;
    use serde_json::json;

    fn graph(names: &[String]) -> Value { json!(format!("[{}]", names.iter().map(|name| format!("{{\"name\":\"{name}\"}}")).collect::<Vec<_>>().join(","))) }

    fn names(graph: &Value) -> Vec<String> {
        let entries: Vec<Value> = serde_json::from_str(graph.as_str().unwrap()).unwrap();
        entries.iter().map(|entry| entry["name"].as_str().unwrap().to_owned()).collect()
    }

    fn within(part: &[String], whole: &[String]) -> bool {
        let mut rest = whole.iter();
        part.iter().all(|name| rest.any(|found| found == name))
    }

    // Several writers append, the reply stores its plan at any time and any number of times.
    #[test]
    fn review_a_merge_can_be_repeated_at_any_time() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = |limit: u64| { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; seed % limit };
        let (mut runs, mut shorter, mut merged_runs) = (0, 0, 0);
        for round in 0..60_000 {
            let unique = round % 2 == 0;
            let mut made = 0;
            let mut name = |next: &mut dyn FnMut(u64) -> u64, writer: &str| {
                made += 1;
                if unique { format!("{writer}{made}") } else { ["x", "y"][next(2) as usize].to_owned() }
            };
            let original: Vec<String> = (0..next(3)).map(|_| name(&mut next, "o")).collect();
            let (mut planned, mut current, mut truth) = (original.clone(), original.clone(), original.clone());
            let (mut own, mut others) = (Vec::new(), Vec::new());
            let store = |planned: &Vec<String>, current: &Vec<String>, merged_runs: &mut u32| -> Vec<String> {
                if planned.len() == original.len() { return current.clone(); }
                if *current == original { return planned.clone(); }
                *merged_runs += 1;
                names(&merged_graph(Some(&graph(&original)), &graph(planned), Some(&graph(current))).expect("both only added"))
            };
            for _ in 0..1 + next(8) {
                match next(4) {
                    0 | 1 => {
                        let writer = ["s", "t"][next(2) as usize];
                        let entry = name(&mut next, writer);
                        for list in [&mut current, &mut truth, &mut others] { list.push(entry.clone()); }
                    }
                    2 => {
                        let entry = name(&mut next, "r");
                        for list in [&mut planned, &mut truth, &mut own] { list.push(entry.clone()); }
                    }
                    _ => for _ in 0..1 + next(2) { current = store(&planned, &current, &mut merged_runs); },
                }
            }
            current = store(&planned, &current, &mut merged_runs);
            assert_eq!(store(&planned, &current, &mut merged_runs), current, "a repeat changes nothing");
            assert!(current.starts_with(&original));
            assert!(within(&own, &current[original.len()..]) && within(&others, &current[original.len()..]), "{original:?} {own:?} {others:?} {current:?}");
            assert!(current.len() <= truth.len(), "an entry was stored twice: {truth:?} {current:?}");
            if unique {
                let sorted = |list: &Vec<String>| { let mut list = list.clone(); list.sort(); list };
                assert_eq!(sorted(&current), sorted(&truth));
            } else if current.len() < truth.len() { shorter += 1; }
            runs += 1;
        }
        println!("REVIEW merge: runs={runs} merges={merged_runs} with equal entries of two writers joined={shorter} of {}", runs / 2);
    }
}
