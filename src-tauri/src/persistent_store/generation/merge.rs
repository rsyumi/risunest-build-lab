//! Writes a send planned on the conversation it read, placed in the conversation as it is now.

use super::*;
use crate::native_generation::preparation_effects::{PreparedMemory, PreparedMessages, PreparedRange};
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
    pub(super) anchors: &'a [String],
    pub(super) previous: Option<Option<i64>>,
    pub(super) base: Vec<Option<&'a str>>,
    pub(super) rows: Vec<PlannedRow<'a>>,
    /// The row to write even when the edits leave it as it is.
    pub(super) written: Option<usize>,
}

pub(super) struct WriteRange {
    pub(super) start: i64,
    pub(super) delete_count: i64,
    pub(super) rows: Vec<Value>,
    /// A protected row in this replacement, even when its fields are unchanged.
    pub(super) written: Option<usize>,
}

impl WriteRange {
    pub(super) fn mutation(self, target: &Target) -> ConversationMutation {
        ConversationMutation::ReplaceRange { character_id: target.character_id.clone(), conversation_id: target.conversation_id.clone(),
            start: self.start, delete_count: self.delete_count, messages: self.rows, conversation: None, configured_index: None, patch: None }
    }
}

pub(super) struct Positions {
    pub(super) count: i64,
    pub(super) moved: Option<i64>,
    pub(super) written: Option<i64>,
}

/// Each replacement is relative to the same original revision. Write from the end so none shifts a later write.
pub(super) fn positions(ranges: &mut [WriteRange], total: i64, tracked: i64) -> StoreResult<Positions> {
    let refused = || invalid("output-edits");
    ranges.sort_by_key(|range| (range.start, range.delete_count != 0));
    let mut end = 0;
    let mut count = total;
    let mut moved = Some(tracked);
    let mut written = None;
    for range in ranges.iter() {
        if range.start < end || range.delete_count < 0 || range.start > total - range.delete_count {
            return Err(refused());
        }
        end = range.start + range.delete_count;
        let inserted = i64::try_from(range.rows.len()).map_err(|_| refused())?;
        if let Some(at) = range.written {
            if at >= range.rows.len() || written.is_some() { return Err(refused()); }
            written = Some(range.start + (count - total) + at as i64);
        }
        let delta = inserted - range.delete_count;
        count = count.checked_add(delta).ok_or_else(refused)?;
        if tracked >= range.start { moved = moved.filter(|_| tracked >= end).and_then(|index| index.checked_add(delta)); }
    }
    ranges.reverse();
    Ok(Positions { count, moved, written })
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

fn planned(edits: &PreparedRange) -> Vec<PlannedRow<'_>> {
    edits.rows.iter().zip(&edits.origins).map(|(row, base)| match base.and_then(|base| Some((base, edits.base[base].as_object()?, row.as_object()?))) {
        Some((base, old, new)) => PlannedRow::Kept { base,
            set: new.iter().filter(|(field, value)| old.get(*field) != Some(*value)).collect(),
            removed: old.keys().filter(|field| !new.contains_key(*field)).collect() },
        None => PlannedRow::New { row, base: *base },
    }).collect()
}

/// A message of another writer stays behind the message it follows, after what the edits add there. Messages the edits
/// leave in their order stay in the order they are in now.
pub(super) fn place(db: &Connection, target: &Target, total: i64, planned: &PlannedRange<'_>) -> StoreResult<(Vec<WriteRange>, Option<i64>)> {
    let find = |id: Option<&str>| match id.filter(|id| !id.is_empty()) { Some(id) => reroll::output_position(db, target, id), None => Ok(None) };
    let mut ids: BTreeMap<&str, usize> = BTreeMap::new();
    for id in planned.base.iter().flatten() { *ids.entry(*id).or_default() += 1; }
    let base = planned.base.iter().map(|id| find(id.filter(|id| ids[id] == 1))).collect::<StoreResult<Vec<_>>>()?;
    let mut before = find(planned.before)?;
    for id in planned.anchors {
        if before.is_some() { break; }
        before = find(Some(id))?;
    }
    let before = before.or(planned.previous.flatten());
    let at_end = planned.start + planned.base.len() as i64 == planned.count;
    let first = before.map(|index| index + 1).into_iter().chain(base.iter().flatten().copied()).min()
        .unwrap_or(if at_end { total } else { planned.start.min(total) });
    let end = base.iter().flatten().max().map_or(first, |last| last + 1).max(first);
    let kept: Vec<(usize, usize, i64)> = planned.rows.iter().enumerate().filter_map(|(at, row)| match row {
        PlannedRow::Kept { base: from, .. } => Some((at, *from, base[*from]?)),
        PlannedRow::New { .. } => None,
    }).collect();
    if kept.is_sorted_by_key(|(_, from, _)| *from) {
        // The retained rows stay at their current positions. A deletion needs only its ID,
        // and a foreign insertion between two edits need never enter this commit.
        let mut changes = BTreeMap::<i64, WriteRange>::new();
        let point = |start| WriteRange { start, delete_count: 0, rows: Vec::new(), written: None };
        for &index in base.iter().flatten() {
            changes.entry(index).or_insert_with(|| point(index)).delete_count = 1;
        }
        let mut kept_values = Vec::new();
        let mut next = if planned.previous.is_some() { before.map_or(first, |index| index + 1) } else { first };
        for (at, row) in planned.rows.iter().enumerate() {
            let (index, mut value) = match row {
                PlannedRow::Kept { base: from, set, removed } => {
                    let Some(index) = base[*from] else { continue };
                    next = index + 1;
                    if set.is_empty() && removed.is_empty() && planned.written != Some(at) {
                        changes.get_mut(&index).unwrap().delete_count = 0;
                        continue;
                    }
                    let mut stored = stored_rows(db, target, index, index + 1)?.pop().ok_or_else(|| invalid("history-gap"))?;
                    if let Some(fields) = stored.as_object_mut() {
                        for field in removed { partial_rows::remove_field(fields, field); }
                        for (field, value) in set { fields.insert((*field).clone(), (*value).clone()); }
                        move_partial_row(fields, |_| None);
                    }
                    (index, stored)
                }
                PlannedRow::New { row, base: from } => {
                    let now = match from {
                        Some(from) => match base[*from] { Some(index) => Some(index), None => continue },
                        None => find(message_id(row))?,
                    };
                    let mut value = (*row).clone();
                    if let Some(fields) = value.as_object_mut() {
                        move_partial_row(fields, |_| now.and_then(|index| usize::try_from(index).ok()));
                    }
                    (next, value)
                }
            };
            complete_rows(db, &target.library_identity, &target.character_id, &target.conversation_id, std::slice::from_mut(&mut value))?;
            // A foreign move can put a retained message at the same current index as an insertion.
            // Stage insertions first, including when their predecessor was visited later.
            if matches!(row, PlannedRow::Kept { .. }) {
                kept_values.push((index, value, planned.written == Some(at)));
            } else {
                let write = changes.entry(index).or_insert_with(|| point(index));
                if planned.written == Some(at) { write.written = Some(write.rows.len()); }
                write.rows.push(value);
            }
        }
        for (index, value, written) in kept_values {
            let write = changes.get_mut(&index).unwrap();
            if written { write.written = Some(write.rows.len()); }
            write.rows.push(value);
        }
        let ranges = changes.into_values().filter(|range| range.delete_count != 0 || !range.rows.is_empty()).collect();
        return Ok((ranges, before));
    }
    // Full-list replacement that deliberately reorders stored rows.
    let stored = stored_rows(db, target, first, end)?;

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
    rows.truncate(rows.len() - suffix);
    rows.drain(..prefix);
    let write = WriteRange { start: index(prefix), delete_count: (stored.len() - prefix - suffix) as i64,
        rows, written: written.map(|at| at - prefix) };
    Ok((vec![write], before))
}

/// The stored rows a preparation's or a reply's edits replace.
pub(super) struct MessageEdits {
    pub(super) ranges: Vec<ConversationMutation>,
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
    let refused = || invalid("variable-plan");
    let integer = |value: usize| i64::try_from(value).map_err(|_| refused());
    let base_count = integer(edits.base_count)?;
    if edits.ranges.is_empty() || record.joined.is_none() && base_count != count { return Err(refused()); }
    let mut ranges = Vec::new();
    let mut end = 0;
    let mut remaining = base_count;
    let preparation = record.preparation.as_ref();
    let mut tail = preparation.and_then(|value| value.tail_id.clone());
    let mut rows = preparation.and_then(|value| value.reroll_rows.clone());
    let anchored = preparation.is_some_and(|value| value.mode.is_continue() || value.reroll_attempt.is_some());
    let mut before_tail = None;
    let mut predecessor = None;
    for (ordinal, change) in edits.ranges.iter().enumerate() {
        let (start, delete_count) = (integer(change.start)?, integer(change.base.len())?);
        if start < end || start > base_count - delete_count || change.origins.len() != change.rows.len()
            || change.origins.iter().flatten().any(|base| *base >= change.base.len()) { return Err(refused()); }
        end = start + delete_count;
        let written = integer(change.rows.len())?;
        let behind = base_count - end;
        let at_end = behind == 0;
        if preparation.is_some_and(|value| value.reroll_attempt.is_some()) && (at_end || rows.is_some()) {
            let anchor = rows.as_ref().map(|rows| &rows.anchor).or(tail.as_ref());
            rows = anchor.and_then(|anchor| {
                let known = rows.as_ref().map_or(0, |rows| rows.count);
                let is_anchor = |row: &Value| message_id(row) == Some(anchor.as_str());
                let count = match change.rows.iter().position(is_anchor) {
                    Some(at) => written - at as i64 - 1 + behind,
                    None if change.base.iter().any(is_anchor) => return None,
                    None if behind > known => known,
                    None => (known - delete_count).max(0) + written,
                };
                Some(RerollRows { anchor: anchor.clone(), count })
            });
        }
        if at_end {
            tail = change.rows.last().map_or(change.before.as_deref(), message_id)
                .filter(|id| anchored && id.len() <= 512).map(str::to_owned);
        }
        remaining = remaining.checked_add(written - delete_count).ok_or_else(refused)?;
        if record.joined.is_none() {
            let mut messages = change.rows.clone();
            complete_rows(db, &target.library_identity, &target.character_id, &target.conversation_id, &mut messages)?;
            let Some(messages) = patched(db, target, plan, start, messages)? else { return Ok(None) };
            ranges.push(WriteRange { start, delete_count, rows: messages, written: None });
        } else {
            let (placed, before) = place(db, target, record.fence.count, &PlannedRange { start, count: base_count,
                before: change.before.as_deref(), anchors: &change.anchors, previous: predecessor,
                base: change.base.iter().map(message_id).collect(), rows: planned(change),
                written: change.rows.len().checked_sub(1).filter(|_| at_end && ordinal + 1 == edits.ranges.len()) })?;
            predecessor = Some(before);
            if at_end { before_tail = before; }
            ranges.extend(placed);
        }
    }
    let tracked = if continues(record) && end == base_count && edits.ranges.last().is_some_and(|range| range.rows.is_empty()) {
        before_tail.unwrap_or(0)
    } else { output_index(record) };
    let placed = positions(&mut ranges, record.fence.count, tracked)?;
    let count = count.checked_add(placed.count - record.fence.count).ok_or_else(refused)?;
    let joined = if record.joined.is_none() {
        if count != remaining { return Err(refused()); }
        None
    } else {
        let index = if !continues(record) && record.stream_place.is_none() { count }
            else if continues(record) && end == base_count && edits.ranges.last().is_some_and(|range| !range.rows.is_empty()) {
                let Some(index) = placed.written else { return Ok(None) };
                index
            } else { placed.moved.unwrap_or(tracked.min(count)) };
        Some(Joined { index, count })
    };
    let ranges = ranges.into_iter().map(|range| range.mutation(target)).collect();
    Ok(Some(MessageEdits { ranges, count, tail, rows, joined }))
}

// A plugin may refresh a whole selected candidate, including a snapshot of a row outside the history window. Reuse the
// committed rows only where SetData will write over them. The commit's expected revision guards the read.
fn patched(db: &Connection, target: &Target, plan: &PreparedVariablePlan, start: i64, mut messages: Vec<Value>) -> StoreResult<Option<Vec<Value>>> {
    let indices: Vec<_> = plan.patched_rows.iter().copied().filter(|&index| (index as i64 - start) >= 0
        && ((index as i64 - start) as usize) < messages.len()).collect();
    if indices.is_empty() { return Ok(Some(messages)); }
    let mut read = db.prepare_cached(
        "SELECT message_index, value FROM messages WHERE generation = ?1 AND character_id = ?2 AND conversation_id = ?3
         AND message_index IN (SELECT value FROM json_each(?4))")?;
    let mut rows = read.query(params![target.library_identity, target.character_id, target.conversation_id,
        serde_json::to_string(&indices)?])?;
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
    Ok((restored == indices.len()).then_some(messages))
}

/// The entries the chat reply wrote to the memory graph and those a model call of its scripts wrote meanwhile. `None` when
/// one of the two did not only add entries to `original`.
pub(super) fn merged_graph(original: Option<&Value>, planned: &Value, current: Option<&Value>) -> Option<Value> {
    // The tool starts a new graph in place of anything but a list.
    let read = graph_list(original).unwrap_or_default();
    let (planned, mut merged) = (graph_list(Some(planned))?, graph_list(current)?);
    if [&planned, &merged].into_iter().any(|graph| graph.len() <= read.len() || !graph.starts_with(&read)) { return None; }
    // Earlier writes of the same reply can be stored already, in their order, with entries of others between them.
    let mut missing = &planned[read.len()..];
    for entry in &merged[read.len()..] {
        if missing.first() == Some(entry) { missing = &missing[1..]; }
    }
    if missing.is_empty() { return current.cloned(); }
    merged.extend(missing);
    Some(graph_text(&merged))
}

fn graph_list(graph: Option<&Value>) -> Option<Vec<&str>> {
    let entries: Vec<&RawValue> = serde_json::from_str(graph?.as_str()?).ok()?;
    Some(entries.into_iter().map(RawValue::get).collect())
}

fn graph_text(entries: &[&str]) -> Value { Value::String(format!("[{}]", entries.join(","))) }

/// The number of entries in the memory graph that the reply planned. A script's own write of the graph follows it.
pub(super) fn graph_entries(plan: &PreparedVariablePlan) -> usize {
    plan.assignments.iter().find(|(name, _)| name == "graphmem_graph").and_then(|(_, graph)| graph_list(Some(graph))).map_or(0, |graph| graph.len())
}

/// The graph as it is now with the entries that the reply added after `written` of the planned ones were stored. An
/// emptied graph takes them only when they are `newer`. `None` leaves the graph alone.
pub(super) fn extended_graph(planned: &Value, written: usize, current: Option<&Value>, newer: impl FnOnce() -> StoreResult<bool>) -> StoreResult<Option<Value>> {
    let planned = graph_list(Some(planned)).unwrap_or_default();
    let mut graph = graph_list(current).unwrap_or_default();
    let added = planned.get(written..).unwrap_or_default();
    if added.is_empty() || graph.is_empty() && !newer()? { return Ok(None); }
    graph.extend(added);
    Ok(Some(graph_text(&graph)))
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
