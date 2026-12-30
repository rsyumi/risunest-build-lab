//! The message edits an output trigger makes around a stored reply.

use super::*;
use super::merge::{place, PlannedRange, PlannedRow};
use crate::native_generation::preparation_effects::{EditedRow, ReplyEdits};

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

/// The range one commit writes. `reply_at` is the row the caller replaces with the reply, when the range holds it.
pub(super) struct EditedRows {
    pub(super) start: i64,
    pub(super) delete_count: i64,
    pub(super) rows: Vec<Value>,
    pub(super) reply_at: Option<usize>,
    pub(super) reply_role: Option<Value>,
    pub(super) place: ReplyPlace,
}

/// What `edits` put behind the reply of a reroll, with what earlier edits of the send put there. A message of another
/// writer that was behind the reply before is none of them, also when the edits move or rewrite it.
fn added_behind(previous: &Record, edits: &ReplyEdits) -> Vec<String> {
    let mut added = previous.reply_place.as_ref().map_or_else(Vec::new, |place| place.added.clone());
    let rerolls = previous.preparation.as_ref().is_some_and(|preparation| preparation.reroll_attempt.is_some());
    let Some(reply) = edits.reply.filter(|_| rerolls) else { return added };
    let known = |base: usize| edits.base.get(base).and_then(Option::as_deref);
    let reply_was = edits.base.iter().position(|id| id.as_deref() == Some(output_message_id(previous))).unwrap_or(0);
    for row in edits.rows.iter().skip((reply + 1).saturating_sub(edits.start)) {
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
    added
}

impl PersistentStore {
    /// Reads the kept rows again, so a plugin's change to one of them stays. The commit's expected revision guards the
    /// read. `None` when a row is gone.
    pub(super) fn generation_edited_rows(&self, previous: &Record, edits: &ReplyEdits, empty_choices: bool) -> StoreResult<Option<EditedRows>> {
        if previous.joined.is_some() { return self.generation_placed_rows(previous, edits, empty_choices); }
        let refused = || invalid("output-edits");
        let integer = |value: usize| i64::try_from(value).map_err(|_| refused());
        let (start, delete_count) = (integer(edits.start)?, integer(edits.base.len())?);
        let count = integer(edits.base_count)?;
        if count != previous.fence.count || edits.start.checked_add(edits.base.len()).is_none_or(|end| end > edits.base_count) { return Err(refused()); }
        if previous.preparation.as_ref().and_then(|value| value.window).is_some_and(|window| edits.start < window.start) {
            return Err(invalid("window-edits"));
        }
        let place = ReplyPlace { index: edits.reply.map(integer).transpose()?, count: count - delete_count + integer(edits.rows.len())?,
            added: added_behind(previous, edits) };
        if !place.valid() { return Err(refused()); }
        let reply_at = edits.reply.and_then(|index| index.checked_sub(edits.start)).filter(|at| *at < edits.rows.len());
        if !empty_choices {
            let stored = output_index(previous);
            let replaced = (start..start + delete_count).contains(&stored);
            let moved = if stored < start { stored } else { stored - delete_count + integer(edits.rows.len())? };
            let consistent = match (place.index, reply_at) {
                (_, Some(at)) => replaced && matches!(edits.rows[at], EditedRow::Reply),
                (Some(index), None) => !replaced && index == moved,
                (None, None) => replaced,
            };
            if !consistent || edits.rows.iter().filter(|row| matches!(row, EditedRow::Reply)).count() != usize::from(reply_at.is_some()) {
                return Err(refused());
            }
        }
        let indices: Vec<_> = edits.rows.iter().filter_map(|row| match row { EditedRow::Stored { index, .. } => Some(*index), _ => None }).collect();
        let mut stored = BTreeMap::new();
        if !indices.is_empty() {
            let target = &previous.target;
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
        let target = &previous.target;
        complete_rows(&self.connection, &target.library_identity, &target.character_id, &target.conversation_id, &mut rows)?;
        Ok(Some(EditedRows { start, delete_count, rows, reply_at, reply_role: edits.reply_role.clone(), place }))
    }

    // The same edits once another writer changed the messages.
    fn generation_placed_rows(&self, previous: &Record, edits: &ReplyEdits, empty_choices: bool) -> StoreResult<Option<EditedRows>> {
        let refused = || invalid("output-edits");
        let integer = |value: usize| i64::try_from(value).map_err(|_| refused());
        if edits.start.checked_add(edits.base.len()).is_none_or(|end| end > edits.base_count) { return Err(refused()); }
        let reply_id = output_message_id(previous);
        let rows: Vec<_> = edits.rows.iter().map(|row| Ok(match row {
            EditedRow::New { base: Some(base), .. } if *base >= edits.base.len() => return Err(refused()),
            EditedRow::New { row, base } => PlannedRow::New { row, base: *base },
            EditedRow::Stored { index, changes } => PlannedRow::Kept {
                base: index.checked_sub(edits.start).filter(|at| *at < edits.base.len()).ok_or_else(refused)?,
                set: changes.iter().collect(), removed: Vec::new() },
            EditedRow::Reply => PlannedRow::Kept {
                base: edits.base.iter().position(|id| id.as_deref() == Some(reply_id)).ok_or_else(refused)?,
                set: Vec::new(), removed: Vec::new() },
        })).collect::<StoreResult<_>>()?;
        // The row the caller fills in: the reply, or the message a reply without choices writes its timings on.
        let written = edits.reply.and_then(|index| index.checked_sub(edits.start)).filter(|at| *at < rows.len());
        let placed = place(&self.connection, &previous.target, previous.fence.count, &PlannedRange { start: integer(edits.start)?,
            count: integer(edits.base_count)?, before: edits.before.as_deref(), base: edits.base.iter().map(Option::as_deref).collect(), rows, written })?;
        let count = previous.fence.count + placed.added();
        let index = match (edits.reply, written) {
            (None, _) => None,
            (Some(_), Some(at)) => match placed.positions[at] {
                Some(index) => Some(index),
                None if empty_choices => count.checked_sub(1).filter(|index| *index >= 0),
                None => return Ok(None),
            },
            (Some(_), None) if empty_choices => count.checked_sub(1).filter(|index| *index >= 0),
            (Some(_), None) => Some(placed.moved(output_index(previous))),
        };
        let place = ReplyPlace { index, count, added: added_behind(previous, edits) };
        if !place.valid() { return Err(refused()); }
        let reply_at = written.and_then(|at| usize::try_from(placed.positions[at]? - placed.start).ok()).filter(|at| *at < placed.rows.len());
        Ok(Some(EditedRows { start: placed.start, delete_count: placed.delete_count, rows: placed.rows, reply_at,
            reply_role: edits.reply_role.clone(), place }))
    }
}
