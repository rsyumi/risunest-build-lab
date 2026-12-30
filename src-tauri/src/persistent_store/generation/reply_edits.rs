//! The message edits an output trigger makes around a stored reply.

use super::*;
use super::merge::{place, positions, PlannedRange, PlannedRow, WriteRange};
use crate::native_generation::preparation_effects::{EditedRow, ReplyEdits, ReplyRange};

/// Where stored message edits left the reply, and how many rows the conversation then has. Without an index they removed it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct ReplyPlace {
    pub(super) index: Option<i64>,
    pub(super) count: i64,
    /// The IDs of the messages the edits put behind the reply of a reroll, which belong to its candidate.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) added: Vec<String>,
}

impl ReplyPlace {
    pub(super) fn valid(&self) -> bool { self.count >= 0 && self.index.is_none_or(|index| (0..self.count).contains(&index)) }
}

/// Replacements in descending order of their original positions.
pub(super) struct EditedRows {
    pub(super) ranges: Vec<WriteRange>,
    pub(super) reply_role: Option<Value>,
    pub(super) place: ReplyPlace,
}

/// What `edits` put behind the reply of a reroll, with what earlier edits of the send put there. A message of another
/// writer that was behind the reply before is none of them, also when the edits move or rewrite it.
fn added_behind(previous: &Record, added: &mut Vec<String>, edits: &ReplyRange, first: usize, reply: usize) {
    let known = |base: usize| edits.base.get(base).and_then(Option::as_deref);
    let reply_was = edits.base.iter().position(|id| id.as_deref() == Some(output_message_id(previous))).unwrap_or(0);
    for row in edits.rows.iter().skip((reply + 1).saturating_sub(first)) {
        let (base, id) = match row {
            EditedRow::New { row, base } => (*base, row.get("chatId").and_then(Value::as_str)),
            EditedRow::Stored { index, changes } => {
                let base = index.saturating_sub(edits.start);
                (Some(base), changes.get("chatId").and_then(Value::as_str).or_else(|| known(base)))
            }
            EditedRow::Reply => continue,
        };
        let own = base.is_none_or(|base| base < reply_was || known(base).is_some_and(|id| added.iter().any(|added| added == id)));
        if let Some(id) = id.filter(|id| own && !id.is_empty() && !added.iter().any(|added| added == id)) { added.push(id.to_owned()); }
    }
}

impl PersistentStore {
    /// Reads the kept rows again, so a plugin's change to one of them stays. The commit's expected revision guards the
    /// read. `None` when a row is gone.
    pub(super) fn generation_edited_rows(&self, previous: &Record, edits: &ReplyEdits, empty_choices: bool) -> StoreResult<Option<EditedRows>> {
        let refused = || invalid("output-edits");
        let integer = |value: usize| i64::try_from(value).map_err(|_| refused());
        let original = integer(edits.base_count)?;
        let joined = previous.joined.is_some();
        if !joined && original != previous.fence.count || edits.ranges.is_empty() { return Err(refused()); }
        let mut ranges = Vec::new();
        let mut predecessor = None;
        let mut end = 0;
        let mut count = original;
        let mut added = previous.reply_place.as_ref().map_or_else(Vec::new, |place| place.added.clone());
        let mut includes_reply = false;
        for range in &edits.ranges {
            let (start, delete_count) = (integer(range.start)?, integer(range.base.len())?);
            if start < end || start > original - delete_count { return Err(refused()); }
            end = start + delete_count;
            if !joined && previous.preparation.as_ref().and_then(|value| value.window).is_some_and(|window| range.start < window.start) {
                return Err(invalid("window-edits"));
            }
            let first = usize::try_from(start + (count - original)).map_err(|_| refused())?;
            count = count.checked_add(integer(range.rows.len())? - delete_count).ok_or_else(refused)?;
            let written = edits.reply.and_then(|index| index.checked_sub(first)).filter(|at| *at < range.rows.len());
            if !empty_choices {
                if range.rows.iter().enumerate().any(|(at, row)| matches!(row, EditedRow::Reply) != (written == Some(at))) {
                    return Err(refused());
                }
                if written.is_some() && !joined && !(start..end).contains(&output_index(previous)) { return Err(refused()); }
            }
            includes_reply |= written.is_some();
            if let Some(reply) = edits.reply.filter(|_| previous.preparation.as_ref().is_some_and(|plan| plan.reroll_attempt.is_some())) {
                added_behind(previous, &mut added, range, first, reply);
            }
            if joined {
                let rows: Vec<_> = range.rows.iter().map(|row| Ok(match row {
                    EditedRow::New { base: Some(base), .. } if *base >= range.base.len() => return Err(refused()),
                    EditedRow::New { row, base } => PlannedRow::New { row, base: *base },
                    EditedRow::Stored { index, changes } => PlannedRow::Kept {
                        base: index.checked_sub(range.start).filter(|at| *at < range.base.len()).ok_or_else(refused)?,
                        set: changes.iter().collect(), removed: Vec::new() },
                    EditedRow::Reply => PlannedRow::Kept {
                        base: range.base.iter().position(|id| id.as_deref() == Some(output_message_id(previous))).ok_or_else(refused)?,
                        set: Vec::new(), removed: Vec::new() },
                })).collect::<StoreResult<_>>()?;
                let (placed, before) = place(&self.connection, &previous.target, previous.fence.count, &PlannedRange { start, count: original,
                    before: range.before.as_deref(), anchors: &range.anchors, previous: predecessor,
                    base: range.base.iter().map(Option::as_deref).collect(), rows, written })?;
                predecessor = Some(before);
                ranges.extend(placed);
            } else {
                let Some(rows) = self.edited_values(&previous.target, range)? else { return Ok(None) };
                ranges.push(WriteRange { start, delete_count, rows, written });
            }
        }
        let placed = positions(&mut ranges, previous.fence.count, output_index(previous))?;
        let index = match edits.reply {
            None => None,
            Some(index) if empty_choices && !joined => Some(integer(index)?),
            Some(_) if empty_choices => placed.written.or_else(|| (placed.count > 0).then_some(placed.count - 1)),
            Some(_) if includes_reply => match placed.written { Some(index) => Some(index), None => return Ok(None) },
            Some(_) => match placed.moved { Some(index) => Some(index), None => return Ok(None) },
        };
        if !empty_choices && edits.reply.is_none() && placed.moved.is_some() { return Err(refused()); }
        if !joined && (count != placed.count || index != edits.reply.map(integer).transpose()?) { return Err(refused()); }
        let place = ReplyPlace { index, count: placed.count, added };
        if !place.valid() { return Err(refused()); }
        Ok(Some(EditedRows { ranges, reply_role: edits.reply_role.clone(), place }))
    }

    fn edited_values(&self, target: &Target, edits: &ReplyRange) -> StoreResult<Option<Vec<Value>>> {
        let integer = |value: usize| i64::try_from(value).map_err(|_| invalid("output-edits"));
        let indices: Vec<_> = edits.rows.iter().filter_map(|row| match row { EditedRow::Stored { index, .. } => Some(*index), _ => None }).collect();
        let mut stored = BTreeMap::new();
        if !indices.is_empty() {
            let mut read = self.connection.prepare_cached(
                "SELECT message_index, value FROM messages WHERE generation = ?1 AND character_id = ?2 AND conversation_id = ?3
                 AND message_index IN (SELECT value FROM json_each(?4))")?;
            let mut rows = read.query(params![target.library_identity, target.character_id, target.conversation_id, serde_json::to_string(&indices)?])?;
            while let Some(row) = rows.next()? {
                let index: i64 = row.get(0)?;
                let rusqlite::types::ValueRef::Text(bytes) = row.get_ref(1)? else { return Ok(None); };
                stored.insert(index, serde_json::from_slice::<Value>(bytes)?);
            }
        }
        let mut rows = Vec::with_capacity(edits.rows.len());
        for row in &edits.rows {
            rows.push(match row {
                EditedRow::New { row, .. } => row.clone(),
                EditedRow::Reply => Value::Null,
                EditedRow::Stored { index, changes } => {
                    let Some(mut row) = stored.remove(&integer(*index)?) else { return Ok(None) };
                    if !changes.is_empty() {
                        let Some(fields) = row.as_object_mut() else { return Ok(None) };
                        fields.extend(changes.iter().map(|(field, value)| (field.clone(), value.clone())));
                    }
                    row
                }
            });
        }
        complete_rows(&self.connection, &target.library_identity, &target.character_id, &target.conversation_id, &mut rows)?;
        Ok(Some(rows))
    }
}
