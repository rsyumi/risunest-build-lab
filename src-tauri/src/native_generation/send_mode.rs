use super::{inputs::{truth, PreparationError, PreparationSnapshot, SendMode}, operation::Ticket};
use risunest_ir::Value as Ir;
use serde::Deserialize;
use serde_json::Value;

pub(crate) const MAX_CONTINUE_TOKENS: u64 = 1 << 53;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct SendIntentDto {
    kind: Option<String>,
    used_continue_tokens: Option<Value>,
    pub(super) parent_ticket: Option<Ticket>,
}

pub(super) fn from_intent(intent: Option<&SendIntentDto>) -> Result<SendMode, PreparationError> {
    let invalid = || PreparationError::Invalid("intent".into());
    let intent = intent.ok_or_else(invalid)?;
    match intent.kind.as_deref() {
        Some("ordinary") if intent.parent_ticket.is_none() => Ok(SendMode::Ordinary),
        Some("continue") => {
            let used_continue_tokens = match &intent.used_continue_tokens {
                None => 0,
                Some(value) => value.as_u64().filter(|tokens| *tokens <= MAX_CONTINUE_TOKENS)
                    .ok_or_else(invalid)?,
            };
            Ok(SendMode::Continue { used_continue_tokens })
        }
        _ => Err(invalid()),
    }
}

pub(crate) fn generating_reroll(conversation: &Value) -> Option<&str> {
    let recovery = &conversation["rerollRecovery"];
    let attempt = recovery["attemptId"].as_str().filter(|attempt| !attempt.is_empty() && attempt.len() <= 512)?;
    let original = recovery["original"].as_array()?;
    let response_count = recovery["responseCount"].as_u64()?;
    (recovery["phase"] == "generating" && recovery["startIndex"].is_u64()
        && response_count > 0 && response_count <= original.len() as u64
        && recovery["outputs"].is_object()).then_some(attempt)
}

/// What a send does with the record of an unfinished reroll.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RerollUse<'a> {
    /// The reply belongs to this attempt and is recorded with it.
    Tracked(&'a str),
    /// The reply is a row of its own and the record stays as it is.
    Untracked(&'a Value),
}

pub(crate) fn continue_target(snapshot: &PreparationSnapshot, mode: SendMode) -> Result<Option<&Value>, PreparationError> {
    if !mode.is_continue() { return Ok(None); }
    let Some(target) = snapshot.history.messages.last() else {
        return Err(PreparationError::Invalid("continue-empty-conversation".into()));
    };
    if !target.is_object() { return Err(PreparationError::Invalid("continue-target".into())); }
    Ok(Some(target))
}

pub(crate) fn admit(snapshot: &PreparationSnapshot, mode: SendMode, automatic: bool) -> Result<Option<RerollUse<'_>>, PreparationError> {
    let target = continue_target(snapshot, mode)?.filter(|_| !automatic);
    let history = &snapshot.history;
    let recovery = &history.conversation["rerollRecovery"];
    if recovery.is_null() { return Ok(None); }
    let attempt = generating_reroll(&history.conversation);
    if let Some(row) = target {
        let id = row["chatId"].as_str().filter(|id| !id.is_empty() && id.len() <= 512);
        if let Some(attempt) = attempt.filter(|_| id.is_some() && tracked_reroll_predecessor(recovery, row)) {
            return Ok(Some(RerollUse::Tracked(attempt)));
        }
        // Recovery finds the place of the original through the first output, which this Continue would replace.
        if recovery["phase"] != "prepared" && id.is_some() && recovery["firstOutput"]["id"].as_str() == id {
            return Err(PreparationError::Invalid("continue-reroll".into()));
        }
        return Ok(Some(RerollUse::Untracked(recovery)));
    }
    Ok(Some(attempt.map_or(RerollUse::Untracked(recovery), RerollUse::Tracked)))
}

/// A manual Continue replaces the exact candidate of the attempt.
fn tracked_reroll_predecessor(recovery: &Value, row: &Value) -> bool {
    row["chatId"].as_str().is_some_and(|id| recovery["outputs"].get(id) == Some(row))
}

/// Whether the attempt stored this row. Another writer can have moved it since, or changed its fields.
pub(crate) fn tracks_reroll_output(recovery: &Value, row: &Value) -> bool {
    row["chatId"].as_str().is_some_and(|id| recovery["outputs"].get(id).is_some())
}

/// The first reply of an attempt goes `offset` rows after the place the attempt replaces from.
pub(crate) fn awaits_first_reroll_output(recovery: &Value) -> bool {
    !truth(&recovery["firstOutput"]) && recovery["outputs"].as_object().is_some_and(|outputs| outputs.is_empty())
}

pub(crate) fn replace_tracked_reroll(recovery: &mut Value, predecessor: &str, row: &Value, index: usize) -> Option<()> {
    let id = row["chatId"].as_str()?;
    recovery["outputs"].as_object_mut()?.shift_remove(predecessor)?;
    if recovery["firstOutput"]["id"].as_str() == Some(predecessor) { recovery["firstOutput"]["id"] = id.into(); }
    track_reroll(recovery, row, index)
}

/// The store supplies the exact final row and takes both mutations under its output receipt.
pub(crate) fn track_reroll(recovery: &mut Value, row: &Value, index: usize) -> Option<()> {
    let id = row["chatId"].as_str()?;
    let start = recovery["startIndex"].as_f64()?;
    let first = &recovery["firstOutput"];
    let new_first = awaits_first_reroll_output(recovery);
    let first_offset = first["offset"].as_f64().filter(|_| first["id"].as_str() == Some(id));
    if let Some(placement) = risunest_prompt::response::tracked_reroll_placement(index, start, new_first, first_offset) {
        let number = |value| super::preparation_effects::stored(&Ir::Number(value)).expect("a number produces JSON");
        if let Some(offset) = placement.first_output_offset {
            recovery["firstOutput"] = serde_json::json!({ "id": id, "offset": number(offset) });
        }
        recovery["startIndex"] = number(placement.start_index);
    }
    recovery["outputs"].as_object_mut()?.insert(id.to_owned(), row.clone());
    Some(())
}
