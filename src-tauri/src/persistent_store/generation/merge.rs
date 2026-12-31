//! Writes a send planned on the conversation it read, placed in the conversation as it is now.

use super::*;
use crate::native_generation::preparation_effects::{set_fields, EditedRow, PreparedMemory, PreparedMessages};
use serde_json::Map;

/// How many ranges of one write may change how many messages there are, since each of them renumbers every later message.
pub(super) const RENUMBERING_RANGES: usize = 16;

/// One replacement in the rows that the ones before it leave.
pub(super) struct WriteRange {
    pub(super) start: i64,
    pub(super) delete_count: i64,
    pub(super) rows: Vec<Value>,
    /// The row of these to write even when the edits leave it as it is.
    pub(super) written: Option<usize>,
}

impl WriteRange {
    pub(super) fn mutation(self, target: &Target) -> ConversationMutation {
        ConversationMutation::ReplaceRange { character_id: target.character_id.clone(), conversation_id: target.conversation_id.clone(),
            start: self.start, delete_count: self.delete_count, messages: self.rows, conversation: None, configured_index: None, patch: None }
    }
}

pub(super) struct PlacedRows {
    /// The rows that change, in ascending order.
    pub(super) ranges: Vec<WriteRange>,
    pub(super) added: i64,
    /// Where each edited row then is. `None` for a message that is gone.
    pub(super) positions: Vec<Option<i64>>,
    /// Where the message before the edits is.
    pub(super) before: Option<i64>,
    interval: std::ops::Range<i64>,
    /// Where each message that is then in the interval was. `None` for a new one.
    stored: Vec<Option<i64>>,
}

impl PlacedRows {
    /// Where the message at `index` then is. `None` when the edits remove it.
    pub(super) fn moved(&self, index: i64) -> Option<i64> {
        if index < self.interval.start { return Some(index); }
        if index >= self.interval.end { return Some(index + self.added); }
        self.stored.iter().position(|stored| *stored == Some(index)).map(|at| self.interval.start + at as i64)
    }
}

pub(super) fn message_id(row: &Value) -> Option<&str> { row["chatId"].as_str().filter(|id| !id.is_empty()) }

fn stored_row(db: &Connection, target: &Target, index: i64) -> StoreResult<Value> {
    let mut read = db.prepare_cached(
        "SELECT value FROM messages WHERE generation = ?1 AND character_id = ?2 AND conversation_id = ?3 AND message_index = ?4")?;
    let mut rows = read.query(params![target.library_identity, target.character_id, target.conversation_id, index])?;
    let row = rows.next()?.ok_or_else(|| invalid("history-gap"))?;
    let rusqlite::types::ValueRef::Text(bytes) = row.get_ref(0)? else { return Err(invalid("invalid-message")) };
    Ok(serde_json::from_slice(bytes)?)
}

/// One replacement of everything from the first to the last of `ranges`.
fn one_range(db: &Connection, target: &Target, ranges: Vec<WriteRange>) -> StoreResult<Option<WriteRange>> {
    let mut ranges = ranges.into_iter();
    let Some(mut whole) = ranges.next() else { return Ok(None) };
    for range in ranges {
        let between = whole.start + whole.delete_count;
        let between = between..between + range.start - whole.start - whole.rows.len() as i64;
        whole.delete_count = between.end - whole.start + range.delete_count;
        for index in between { whole.rows.push(stored_row(db, target, index)?); }
        whole.written = range.written.map(|at| whole.rows.len() + at).or(whole.written);
        whole.rows.extend(range.rows);
    }
    Ok(Some(whole))
}

/// Finds the replaced messages by their IDs once another writer changed the messages. A message of another writer stays
/// behind the message it follows, after what the edits add there. Messages the edits leave in their order stay in the order
/// they are in now. The edits of a message that is not found are left out: it is gone, or it has no ID of its own and stays
/// as it is. Only the rows that change are read and written, or all from the first to the last of them when more than
/// `renumbering` ranges change how many messages there are. `reply` counts the replaced rows.
pub(super) fn place(db: &Connection, record: &Record, edits: &PreparedMessages, reply: Option<usize>, written: Option<usize>, renumbering: usize)
    -> StoreResult<PlacedRows> {
    let refused = || invalid("output-edits");
    let integer = |value: usize| i64::try_from(value).map_err(|_| refused());
    let (target, total) = (&record.target, record.fence.count);
    let (start, length, count) = (integer(edits.start)?, integer(edits.base.len())?, integer(edits.base_count)?);
    if start > count - length { return Err(refused()); }
    let origins = edits.rows.iter().map(|row| {
        let origin = match row {
            EditedRow::New { base: None, .. } => return Ok(None),
            EditedRow::New { base: Some(index), .. } | EditedRow::Stored { index, .. } => index.checked_sub(edits.start),
            EditedRow::Reply => reply,
        };
        origin.filter(|at| *at < edits.base.len()).map(Some).ok_or_else(refused)
    }).collect::<StoreResult<Vec<_>>>()?;

    let find = |id: Option<&str>| match id.filter(|id| !id.is_empty()) { Some(id) => reroll::output_position(db, target, id), None => Ok(None) };
    let (base, before) = if record.joined.is_some() {
        let mut ids: BTreeMap<&str, usize> = BTreeMap::new();
        for id in edits.base.iter().flatten() { *ids.entry(id).or_default() += 1; }
        let base = edits.base.iter().map(|id| find(id.as_deref().filter(|id| ids[id] == 1))).collect::<StoreResult<Vec<_>>>()?;
        (base, find(edits.before.as_deref())?)
    } else { ((start..start + length).map(Some).collect(), Some(start - 1)) };
    let first = before.map(|index| index + 1).into_iter().chain(base.iter().flatten().copied()).min()
        .unwrap_or(if start + length == count { total } else { start.min(total) });
    let end = base.iter().flatten().max().map_or(first, |last| last + 1).max(first);

    // What follows each kept message, by its position. Those before the first one follow `None`.
    let mut kept: Vec<(usize, Option<usize>, i64)> = Vec::new();
    let mut inserted: BTreeMap<Option<i64>, Vec<usize>> = BTreeMap::new();
    let mut follows = None;
    for (at, (row, from)) in edits.rows.iter().zip(&origins).enumerate() {
        let now = from.and_then(|from| base[from]);
        match (row, now) {
            (EditedRow::New { .. }, now) => if from.is_none() || now.is_some() { inserted.entry(follows).or_default().push(at); },
            (_, Some(position)) => { kept.push((at, *from, position)); follows = now; }
            _ => {}
        }
    }
    if kept.is_sorted_by_key(|(_, from, _)| *from) { kept.sort_by_key(|(.., position)| *position); }
    let (replaced, held): (BTreeSet<_>, BTreeSet<_>) = (base.iter().flatten().collect(), kept.iter().map(|(.., position)| position).collect());
    let mut others: BTreeMap<Option<i64>, Vec<i64>> = BTreeMap::new();
    let mut follows = None;
    for index in first..end {
        if held.contains(&index) { follows = Some(index); }
        else if !replaced.contains(&index) { others.entry(follows).or_default().push(index); }
    }
    let mut order: Vec<(Option<i64>, Option<usize>)> = Vec::new();
    for kept in std::iter::once(None).chain(kept.iter().map(Some)) {
        let position = kept.map(|(.., position)| *position);
        order.extend(kept.map(|(at, ..)| (position, Some(*at))));
        order.extend(inserted.remove(&position).into_iter().flatten().map(|at| (None, Some(at))));
        order.extend(others.remove(&position).into_iter().flatten().map(|index| (Some(index), None)));
    }

    let mut ranges: Vec<WriteRange> = Vec::new();
    let mut positions = vec![None; edits.rows.len()];
    // The stored rows before `next` are dealt with. `open` while the last range reaches up to here.
    let (mut next, mut open) = (first, false);
    let mut write = |place: i64, open: bool, dropped: i64, row: Option<(Value, bool)>| {
        if dropped == 0 && row.is_none() { return; }
        if !open { ranges.push(WriteRange { start: place, delete_count: 0, rows: Vec::new(), written: None }); }
        let range = ranges.last_mut().expect("an open range");
        range.delete_count += dropped;
        if let Some((row, protected)) = row {
            if protected { range.written = Some(range.rows.len()); }
            range.rows.push(row);
        }
    };
    for (place, &(stored, edited)) in (first..).zip(&order) {
        if let Some(at) = edited { positions[at] = Some(place); }
        let protected = edited.is_some() && edited == written;
        // A row that the edits put behind a later one is written again.
        let stays = stored.filter(|index| *index >= next);
        let row = match (edited.map(|at| (&edits.rows[at], origins[at])), stored) {
            (Some((EditedRow::New { row, .. }, from)), _) => {
                let mut row = row.clone();
                if is_partial(&row) && record.joined.is_some() {
                    let now = match from { Some(from) => base[from], None => find(message_id(&row))? };
                    if let Some(fields) = row.as_object_mut() { move_partial_row(fields, |_| now.and_then(|index| usize::try_from(index).ok())); }
                }
                complete_rows(db, &target.library_identity, &target.character_id, &target.conversation_id, std::slice::from_mut(&mut row))?;
                Some(row)
            }
            (Some((EditedRow::Reply, _)), _) => Some(Value::Null),
            (Some((EditedRow::Stored { changes, removed, .. }, _)), Some(index)) if protected || !changes.is_empty() || !removed.is_empty() => {
                let current = stored_row(db, target, index)?;
                let mut row = current.clone();
                if let Some(fields) = row.as_object_mut() {
                    set_fields(fields, changes, removed);
                    move_partial_row(fields, |_| None);
                }
                (protected || stays.is_none() || row != current).then_some(row)
            }
            (_, Some(index)) if stays.is_none() => Some(stored_row(db, target, index)?),
            _ => None,
        };
        let written = row.is_some();
        let dropped = stays.map_or(0, |index| index - next + i64::from(written));
        write(place, open, dropped, row.map(|row| (row, protected)));
        (next, open) = (stays.map_or(next, |index| index + 1), written);
    }
    let length = integer(order.len())?;
    write(first + length, open, end - next, None);
    if ranges.iter().filter(|range| range.rows.len() as i64 != range.delete_count).count() > renumbering {
        ranges = one_range(db, target, ranges)?.into_iter().collect();
    }
    Ok(PlacedRows { ranges, added: length - (end - first), positions, before, interval: first..end, stored: order.into_iter().map(|(stored, _)| stored).collect() })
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

/// `count` leaves out a stored reply. `None` when the message a Continue goes on from is gone.
pub(super) fn message_edits(db: &Connection, record: &Record, edits: &PreparedMessages, count: i64) -> StoreResult<Option<MessageEdits>> {
    let integer = |value: usize| i64::try_from(value).map_err(|_| invalid("variable-plan"));
    let (delete_count, written, base_count) = (integer(edits.base.len())?, integer(edits.rows.len())?, integer(edits.base_count)?);
    if record.joined.is_none() && base_count != count { return Err(invalid("variable-plan")); }
    let behind = base_count - integer(edits.start)? - delete_count;
    let at_end = behind == 0;
    let stored_tail = record.preparation.as_ref().and_then(|preparation| preparation.tail_id.clone());
    let rows = record.preparation.as_ref().filter(|preparation| preparation.reroll_attempt.is_some() && (at_end || preparation.reroll_rows.is_some()))
        .and_then(|preparation| {
            // A start trigger that waited can have found messages behind the anchor.
            let (anchor, known) = match &preparation.reroll_rows {
                Some(rows) => (rows.anchor.as_str(), rows.count),
                None => (preparation.tail_id.as_deref()?, 0),
            };
            let count = match edits.rows.iter().position(|row| edits.id(row) == Some(anchor)) {
                Some(at) => written - i64::try_from(at).ok()? - 1 + behind,
                None if edits.base.iter().any(|id| id.as_deref() == Some(anchor)) => return None,
                None if behind > known => known,
                None => (known - delete_count).max(0) + written,
            };
            Some(RerollRows { anchor: anchor.to_owned(), count })
        });
    // Only a Continue and a reroll find their place by the last message.
    let anchored = record.preparation.as_ref().is_some_and(|value| value.mode.is_continue() || value.reroll_attempt.is_some());
    let tail = if at_end {
        edits.rows.last().map_or(edits.before.as_deref(), |row| edits.id(row)).filter(|id| anchored && id.len() <= 512).map(str::to_owned)
    } else { stored_tail };
    let placed = place(db, record, edits, None, edits.rows.len().checked_sub(1).filter(|_| at_end), RENUMBERING_RANGES)?;
    let count = count + placed.added;
    let joined = if record.joined.is_none() { None } else {
        // A Continue takes the last message its script left.
        let index = if !continues(record) && record.stream_place.is_none() { count }
            else if !at_end || !continues(record) { placed.moved(output_index(record)).unwrap_or(count) }
            else {
                match placed.positions.last() {
                    Some(Some(index)) => *index,
                    Some(None) => return Ok(None),
                    None => placed.before.unwrap_or(0),
                }
            };
        Some(Joined { index, count })
    };
    Ok(Some(MessageEdits { ranges: placed.ranges.into_iter().map(|range| range.mutation(&record.target)).collect(), count, tail, rows, joined }))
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
    use risunest_ir::{chat::MessageRole, stage::{Effect, MessageEdit}, Budget, Text, Value as Ir};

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

    /// The messages and the stored one each of them was.
    type Rows = Vec<(Option<usize>, Value)>;

    #[derive(Clone, Copy, Debug)]
    enum Edit { Set(usize), Append, Insert(usize), Cut(usize, usize), Remove(usize), Swap(usize) }

    impl Edit {
        fn all(len: usize) -> Vec<Self> {
            let mut edits = vec![Self::Append];
            if len > 0 { edits.push(Self::Cut(0, 0)); }
            for at in 0..len {
                edits.extend([Self::Set(at), Self::Insert(at), Self::Remove(at)]);
                if at + 1 < len { edits.push(Self::Swap(at)); }
                edits.extend((at + 1..=len).filter(|end| (at, *end) != (0, len)).map(|end| Self::Cut(at, end)));
            }
            edits
        }

        /// Makes the edit in `rows` and gives the effect of a script that does the same.
        fn apply(self, rows: &mut Rows, step: usize, b: &Budget) -> Effect {
            let text = |value: String| Text::from_str(&value, b).unwrap();
            let (data, id) = (format!("Step {step}."), format!("new-{step}"));
            let row = (None, json!({"role":"user","data":data,"chatId":id}));
            let (role, value, chat_id) = (MessageRole::User, Ir::Text(text(data.clone())), text(id));
            Effect::Message(match self {
                Self::Set(at) => { rows[at].1["data"] = json!(data); MessageEdit::SetData { index: at as f64, data: value } }
                Self::Append => { rows.push(row); MessageEdit::Append { role, data: value, chat_id } }
                Self::Insert(at) => { rows.insert(at, row); MessageEdit::Insert { index: at as f64, role, data: value, chat_id } }
                Self::Cut(start, end) => {
                    *rows = rows[start..end].to_vec();
                    MessageEdit::Cut { start: start as f64, end: Some(end as f64) }
                }
                Self::Remove(at) => { rows.remove(at); MessageEdit::Remove { index: at as f64 } }
                Self::Swap(at) => {
                    rows.swap(at, at + 1);
                    // A replaced list finds the messages with one ID in their order.
                    if rows[at].1["chatId"] == rows[at + 1].1["chatId"] {
                        let first = rows[at].0;
                        rows[at].0 = std::mem::replace(&mut rows[at + 1].0, first);
                    }
                    let list: Vec<_> = rows.iter().map(|(_, row)| row).collect();
                    MessageEdit::Replace { messages: crate::native_generation::prepare::record_value(&json!(list), b).unwrap() }
                }
            })
        }
    }

    struct Whole { rows: Rows, positions: Vec<Option<i64>>, before: Option<i64> }

    /// The rule that reads and writes every message between the first and the last edited one.
    fn whole(current: &[Value], stored: &[Value], edited: &Rows, reply: Option<usize>) -> Whole {
        let same = |(old, (_, new)): &(&Value, &(Option<usize>, Value))| *old == new;
        let start = stored.iter().zip(edited).take_while(same).count();
        let behind = stored[start..].iter().rev().zip(edited[start..].iter().rev()).take_while(same).count();
        let (base, edited) = (&stored[start..stored.len() - behind], &edited[start..edited.len() - behind]);
        let find = |id: Option<&str>| {
            let mut found = current.iter().enumerate().filter(|(_, row)| id.is_some() && message_id(row) == id).map(|(at, _)| at as i64);
            found.next().filter(|_| found.next().is_none())
        };
        let place = |row: &Value| find(message_id(row).filter(|id| base.iter().filter(|row| message_id(row) == Some(*id)).count() == 1));
        let now: Vec<_> = base.iter().map(place).collect();
        let before = start.checked_sub(1).and_then(|at| find(message_id(&stored[at])));
        let first = before.map(|index| index + 1).into_iter().chain(now.iter().flatten().copied()).min()
            .unwrap_or((if behind == 0 { current.len() } else { start.min(current.len()) }) as i64);
        let end = now.iter().flatten().max().map_or(first, |last| last + 1).max(first);
        let from = |at: &Option<usize>| at.and_then(|at| at.checked_sub(start)).filter(|at| *at < base.len());
        let mut kept: Vec<(usize, usize, i64)> = edited.iter().enumerate()
            .filter_map(|(at, (origin, _))| Some((at, from(origin)?, now[from(origin)?]?))).collect();
        if kept.is_sorted_by_key(|(_, from, _)| *from) { kept.sort_by_key(|(.., position)| *position); }

        let mut inserted: BTreeMap<Option<i64>, Vec<usize>> = BTreeMap::new();
        let mut follows = None;
        for (at, (origin, _)) in edited.iter().enumerate() {
            match from(origin) { None => inserted.entry(follows).or_default().push(at), Some(from) => follows = now[from].or(follows) }
        }
        let mut others: BTreeMap<Option<i64>, Vec<i64>> = BTreeMap::new();
        let mut follows = None;
        for index in first..end {
            if kept.iter().any(|(.., position)| *position == index) { follows = Some(index); }
            else if !now.contains(&Some(index)) { others.entry(follows).or_default().push(index); }
        }

        let whole = |index: i64| (Some(index as usize), current[index as usize].clone());
        let mut rows: Rows = (0..first).map(whole).collect();
        let mut positions = vec![None; edited.len()];
        for kept in std::iter::once(None).chain(kept.iter().map(Some)) {
            if let Some((at, from, position)) = kept {
                let (_, mut row) = whole(*position);
                let (old, new) = (base[*from].as_object().unwrap(), edited[*at].1.as_object().unwrap());
                let fields = row.as_object_mut().unwrap();
                fields.retain(|field, _| new.contains_key(field) || !old.contains_key(field));
                fields.extend(new.iter().filter(|(field, value)| old.get(*field) != Some(*value)).map(|(field, value)| (field.clone(), value.clone())));
                if reply == Some(start + at) { row = Value::Null; }
                positions[*at] = Some(rows.len() as i64);
                rows.push((Some(*position as usize), row));
            }
            let position = kept.map(|(.., position)| *position);
            for at in inserted.remove(&position).into_iter().flatten() {
                positions[at] = Some(rows.len() as i64);
                rows.push((None, edited[at].1.clone()));
            }
            rows.extend(others.remove(&position).into_iter().flatten().map(whole));
        }
        rows.extend((end..current.len() as i64).map(whole));
        Whole { rows, positions, before }
    }

    /// Every list of up to four messages, without and with a doubled or a missing ID.
    fn lists() -> Vec<Vec<Value>> {
        let row = |at: usize| json!({"role":"char","data":format!("Stored {at}."),"chatId":format!("id-{at}"),"kept":{"at":at}});
        let mut lists = Vec::new();
        for len in 0..=4 {
            let list: Vec<_> = (0..len).map(row).collect();
            for at in 0..len {
                let mut without = list.clone();
                without[at].as_object_mut().unwrap().shift_remove("chatId");
                lists.push(without);
                for other in at + 1..len {
                    let mut doubled = list.clone();
                    doubled[other]["chatId"] = list[at]["chatId"].clone();
                    lists.push(doubled);
                }
            }
            lists.push(list);
        }
        lists
    }

    /// Every way another writer changes one message of `stored`, or the order of two.
    fn foreign(stored: &[Value]) -> Vec<Vec<Value>> {
        let row = json!({"role":"user","data":"Written elsewhere.","chatId":"elsewhere"});
        let changed = |change: &dyn Fn(&mut Vec<Value>)| { let mut rows = stored.to_vec(); change(&mut rows); rows };
        let mut lists = vec![stored.to_vec(), changed(&|rows| rows.push(row.clone())), changed(&|rows| rows.insert(0, row.clone()))];
        for at in 0..stored.len() {
            lists.push(changed(&|rows| { rows.remove(at); }));
            lists.push(changed(&|rows| { rows[at]["data"] = json!("Edited elsewhere."); rows[at]["kept"]["more"] = json!(true); }));
            lists.push(changed(&|rows| rows[at] = row.clone()));
            for other in at + 1..stored.len() { lists.push(changed(&|rows| rows.swap(at, other))); }
        }
        lists
    }

    #[test]
    fn sparse_edits_end_like_a_replacement_of_the_whole_interval() {
        use super::super::preparation_tests::{database, stored};
        use crate::native_generation::{operation::StoredWindow, prepare::PREPARATION_LIMITS, preparation_effects::preparation_variables_with_view, service};
        let b = &Budget::new(PREPARATION_LIMITS, Default::default()).unwrap();
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE messages (generation TEXT, character_id TEXT, conversation_id TEXT, message_index INTEGER, message_id TEXT,
            value TEXT, PRIMARY KEY (generation, character_id, conversation_id, message_index));
            CREATE INDEX messages_by_id ON messages (generation, character_id, conversation_id, message_id);").unwrap();
        let (_directory, mut store, intent) = stored(&database(&json!({})));
        let ticket = service::reserve_ollama(&mut store, &intent).unwrap();
        let mut record = store.generation_record(&ticket).unwrap();
        let mut compared = 0;
        for list in lists() {
            let (_directory, mut store, intent) = stored(&database(&json!({"messages": list})));
            let mut snapshot = store.generation_preview_snapshot(&intent, false).unwrap();
            let lease = store.acquire_revision(intent.target.expected_revision).unwrap().lease;
            let (mut paged, _) = store.generation_fields_at_lease(&intent.target, &[], &[], &lease).unwrap();
            paged.window = Some(StoredWindow { start: list.len(), ended_at_all_before: false });
            store.generation_attach_history(&mut paged, &intent.target.character_id, &intent.target.conversation_id, &lease, false).unwrap();
            assert!(paged.paged_default());
            (snapshot.history.messages, snapshot.history.window, snapshot.history.lua_history) = (list.clone(), None, None);

            // The edits of a script, singly and in pairs, once for each list they end in.
            let origins: Rows = list.iter().cloned().enumerate().map(|(at, row)| (Some(at), row)).collect();
            let mut scripts: Vec<(Vec<Edit>, Rows, Vec<Effect>)> = Vec::new();
            for first in Edit::all(list.len()) {
                let mut once = origins.clone();
                let effect = first.apply(&mut once, 0, b);
                for second in Edit::all(once.len()) {
                    let mut rows = once.clone();
                    let effects = vec![first.apply(&mut origins.clone(), 0, b), second.apply(&mut rows, 1, b)];
                    if !scripts.iter().any(|(_, known, _)| *known == rows) { scripts.push((vec![first, second], rows, effects)); }
                }
                if !scripts.iter().any(|(_, known, _)| *known == once) { scripts.push((vec![first], once, vec![effect])); }
            }
            let mut plans = |history: &mut crate::native_generation::operation::StoredHistory| {
                std::mem::swap(&mut snapshot.history, history);
                scripts.iter().map(|(script, _, effects)| {
                    let (plan, result) = preparation_variables_with_view(&snapshot, effects, b, None);
                    assert!(result.is_ok(), "{script:?}: {result:?}");
                    plan.messages
                }).collect::<Vec<_>>()
            };
            let pages = plans(&mut paged);
            let read = plans(&mut paged);
            for (((script, _, _), pages), read) in scripts.iter().zip(&pages).zip(&read) {
                assert_eq!(pages, read, "{script:?} over {list:?}");
            }

            for (change, current) in foreign(&list).into_iter().enumerate() {
                db.execute("DELETE FROM messages", []).unwrap();
                for (index, row) in current.iter().enumerate() {
                    db.execute("INSERT INTO messages VALUES (?1, ?2, ?3, ?4, ?5, ?6)", params![record.target.library_identity, record.target.character_id,
                        record.target.conversation_id, index as i64, row["chatId"].as_str(), row.to_string()]).unwrap();
                }
                for ((script, rows, _), plan) in scripts.iter().zip(&pages) {
                    let Some(plan) = plan else { continue };
                    let at_end = plan.start + plan.base.len() == plan.base_count;
                    // The reply stands for one of the messages, which the script leaves as it is.
                    let reply = plan.rows.iter().rposition(|row| matches!(row, EditedRow::Stored { changes, .. } if changes.is_empty()));
                    for reply in [None, reply].into_iter().take(1 + usize::from(reply.is_some())) {
                        let mut plan = plan.clone();
                        let mut base = None;
                        if let Some(at) = reply {
                            let EditedRow::Stored { index, .. } = std::mem::replace(&mut plan.rows[at], EditedRow::Reply) else { unreachable!() };
                            base = Some(index - plan.start);
                        }
                        let written = reply.or(plan.rows.len().checked_sub(1).filter(|_| at_end));
                        // Nobody else changed the messages, so their places need no ID.
                        for joined in [false, true].into_iter().skip(usize::from(change != 0)) {
                            record.fence.count = current.len() as i64;
                            record.joined = joined.then(|| Joined { index: 0, count: current.len() as i64 });
                            let case = || format!("{script:?} over {list:?} in {current:?}, reply {reply:?}, joined {joined}");
                            let expected = if joined { whole(&current, &list, rows, reply.map(|at| plan.start + at)) } else {
                                let (first, end) = (plan.start, plan.start + plan.base.len());
                                let mut rows: Rows = rows.iter().cloned().enumerate().map(|(at, (from, row))| (
                                    if at < first { Some(at) } else if at < first + plan.rows.len() { from.filter(|from| (first..end).contains(from)) }
                                    else { Some(end + at - first - plan.rows.len()) }, row)).collect();
                                if let Some(at) = reply { rows[first + at].1 = Value::Null; }
                                Whole { rows, positions: (0..plan.rows.len()).map(|at| Some((plan.start + at) as i64)).collect(), before: Some(plan.start as i64 - 1) }
                            };
                            let mut changing = 0;
                            for renumbering in [usize::MAX, 0] {
                                let placed = place(&db, &record, &plan, base, written, renumbering).unwrap();
                                assert_eq!((&placed.positions, placed.before), (&expected.positions, expected.before), "{}", case());
                                assert_eq!(current.len() as i64 + placed.added, expected.rows.len() as i64, "{}", case());
                                for index in 0..current.len() {
                                    let now = expected.rows.iter().position(|(from, _)| *from == Some(index)).map(|at| at as i64);
                                    assert_eq!(placed.moved(index as i64), now, "{index}: {}", case());
                                }
                                let joined = renumbering == 0 && changing > 0;
                                changing = placed.ranges.iter().filter(|range| range.rows.len() as i64 != range.delete_count).count();
                                assert!(!joined || placed.ranges.len() == 1, "{}", case());
                                let protected = written.and_then(|at| placed.positions[at]);
                                let mut after = current.clone();
                                for range in placed.ranges {
                                    let start = range.start as usize;
                                    for (at, row) in (start..).zip(&range.rows).filter(|_| !joined) {
                                        let from = expected.rows[at].0;
                                        let moved = expected.rows[..at].iter().any(|(before, _)| from.is_some() && *before > from);
                                        assert!(protected == Some(at as i64) || moved || from.is_none_or(|from| current[from] != *row), "{at}: {}", case());
                                    }
                                    assert_eq!(range.written.map(|at| (start + at) as i64), protected.filter(|at| (start..start + range.rows.len()).contains(&(*at as usize))), "{}", case());
                                    after.splice(start..start + range.delete_count as usize, range.rows);
                                }
                                assert!(after.iter().eq(expected.rows.iter().map(|(_, row)| row)), "{after:?}: {}", case());
                            }
                            compared += 1;
                        }
                    }
                }
            }
        }
        println!("{compared} placements compared");
    }
}
