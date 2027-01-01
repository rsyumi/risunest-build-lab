//! The message edits an output trigger makes around a stored reply.

use super::*;
use super::merge::{place, WriteRange, RENUMBERING_RANGES};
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

/// What one commit writes. The caller fills in the row `written` of a range with the reply.
pub(super) struct EditedRows {
    pub(super) ranges: Vec<WriteRange>,
    pub(super) reply_role: Option<Value>,
    pub(super) place: ReplyPlace,
}

/// What `edits` put behind the reply of a reroll, with what earlier edits of the send put there. A message of another
/// writer that was behind the reply before is none of them, also when the edits move or rewrite it.
fn added_behind(previous: &Record, edits: &ReplyEdits) -> Vec<String> {
    let mut added = previous.reply_place.as_ref().map_or_else(Vec::new, |place| place.added.clone());
    let rerolls = previous.preparation.as_ref().is_some_and(|preparation| preparation.reroll_attempt.is_some());
    let Some(reply) = edits.reply.filter(|_| rerolls) else { return added };
    let edits = &edits.messages;
    let known = |index: usize| edits.base.get(index.checked_sub(edits.start)?)?.as_deref();
    let reply_was = edits.start + edits.base.iter().position(|id| id.as_deref() == Some(output_message_id(previous))).unwrap_or(0);
    for row in edits.rows.iter().skip((reply + 1).saturating_sub(edits.start)) {
        let base = match row {
            EditedRow::New { base, .. } => *base,
            EditedRow::Stored { index, .. } => Some(*index),
            EditedRow::Reply => continue,
        };
        let own = base.is_none_or(|index| index < reply_was || known(index).is_some_and(|id| added.iter().any(|added| added == id)));
        if let Some(id) = edits.id(row).filter(|id| own && !added.iter().any(|added| added == id)) { added.push(id.to_owned()); }
    }
    added
}

impl PersistentStore {
    /// Reads the kept rows again, so a plugin's change to one of them stays. The commit's expected revision guards the
    /// read. `None` when the reply is gone.
    pub(super) fn generation_edited_rows(&self, previous: &Record, edits: &ReplyEdits, empty_choices: bool) -> StoreResult<Option<EditedRows>> {
        let refused = || invalid("output-edits");
        let integer = |value: usize| i64::try_from(value).map_err(|_| refused());
        let messages = &edits.messages;
        let joined = previous.joined.is_some();
        if !joined {
            if integer(messages.base_count)? != previous.fence.count { return Err(refused()); }
            if previous.preparation.as_ref().and_then(|value| value.window).is_some_and(|window| messages.start < window.start) {
                return Err(invalid("window-edits"));
            }
        }
        // The row the caller fills in: the reply, or the message a reply without choices writes its timings on.
        let written = edits.reply.and_then(|index| index.checked_sub(messages.start)).filter(|at| *at < messages.rows.len());
        if !empty_choices && messages.rows.iter().enumerate().any(|(at, row)| matches!(row, EditedRow::Reply) != (written == Some(at))) {
            return Err(refused());
        }
        let reply = if joined { messages.base.iter().position(|id| id.as_deref() == Some(output_message_id(previous))) }
            else { usize::try_from(output_index(previous)).ok().and_then(|index| index.checked_sub(messages.start)) };
        let placed = place(&self.connection, previous, messages, reply, written, RENUMBERING_RANGES)?;
        let count = previous.fence.count + placed.added;
        let last = count.checked_sub(1).filter(|index| *index >= 0);
        let moved = placed.moved(output_index(previous));
        let index = match (edits.reply, written) {
            (None, _) => None,
            (Some(_), Some(at)) => match placed.positions[at] {
                Some(index) => Some(index),
                None if empty_choices => last,
                None => return Ok(None),
            },
            (Some(_), None) if empty_choices => last,
            (Some(_), None) => match moved { Some(index) => Some(index), None => return Ok(None) },
        };
        // Nobody else moved the messages, so the edits have to agree with where the reply is.
        if !joined && !empty_choices && (index != edits.reply.map(integer).transpose()? || index.is_none() && moved.is_some()) { return Err(refused()); }
        let place = ReplyPlace { index, count, added: added_behind(previous, edits) };
        if !place.valid() { return Err(refused()); }
        Ok(Some(EditedRows { ranges: placed.ranges, reply_role: edits.reply_role.clone(), place }))
    }
}
