//! The message edits an output trigger makes around a stored reply.

use super::*;
use crate::native_generation::preparation_effects::{EditedRow, ReplyEdits};

/// Where stored message edits left the reply, and how many rows the conversation then has. Without an index they removed it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct ReplyPlace { pub(super) index: Option<i64>, pub(super) count: i64 }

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

impl PersistentStore {
    /// Reads the kept rows again, so a plugin's change to one of them stays. The commit's expected revision guards the
    /// read. `None` when a row is gone.
    pub(super) fn generation_edited_rows(&self, previous: &Record, edits: &ReplyEdits, empty_choices: bool) -> StoreResult<Option<EditedRows>> {
        let refused = || invalid("output-edits");
        let integer = |value: usize| i64::try_from(value).map_err(|_| refused());
        let (start, delete_count) = (integer(edits.start)?, integer(edits.delete_count)?);
        let count = integer(edits.base_count)?;
        if count != previous.fence.count || edits.start.checked_add(edits.delete_count).is_none_or(|end| end > edits.base_count) { return Err(refused()); }
        if previous.preparation.as_ref().and_then(|value| value.window).is_some_and(|window| edits.start < window.start) {
            return Err(invalid("window-edits"));
        }
        let place = ReplyPlace { index: edits.reply.map(integer).transpose()?, count: count - delete_count + integer(edits.rows.len())? };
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
                EditedRow::New(row) => row.clone(),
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
}
