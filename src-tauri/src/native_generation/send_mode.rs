use super::{inputs::{truth, unsupported, PreparationError, PreparationSnapshot, SendMode}, operation::Ticket};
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
    let Some(intent) = intent else { return Err(unsupported("sendMode")) };
    match intent.kind.as_deref() {
        Some("ordinary") if intent.parent_ticket.is_none() => Ok(SendMode::Ordinary),
        Some("ordinary") => Err(PreparationError::Invalid("intent".into())),
        Some("continue") => {
            let used_continue_tokens = match &intent.used_continue_tokens {
                None => 0,
                Some(value) => value.as_u64().filter(|tokens| *tokens <= MAX_CONTINUE_TOKENS)
                    .ok_or_else(|| PreparationError::Invalid("intent".into()))?,
            };
            Ok(SendMode::Continue { used_continue_tokens })
        }
        _ => Err(unsupported("sendMode")),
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

pub(crate) fn admit(snapshot: &PreparationSnapshot, mode: SendMode, automatic: bool) -> Result<Option<&str>, PreparationError> {
    let conversation = &snapshot.history.conversation;
    if !conversation["rerollRecovery"].is_null() {
        if mode.is_ordinary() || automatic && mode.is_continue() {
            if let Some(attempt) = generating_reroll(conversation) { return Ok(Some(attempt)); }
            // A Send and its verified automatic rounds leave a prepared record untouched.
            if conversation["rerollRecovery"]["phase"] == "prepared" { return Ok(None); }
        }
        return Err(unsupported("sendMode.reroll"));
    }
    if mode.is_continue() {
        let Some(target) = snapshot.history.messages.last() else {
            return Err(PreparationError::Invalid("continue-empty-conversation".into()));
        };
        if !target.is_object() { return Err(PreparationError::Invalid("continue-target".into())); }
    }
    Ok(None)
}

pub(super) fn can_start_reroll_round(snapshot: &PreparationSnapshot) -> bool {
    let history = &snapshot.history;
    let recovery = &history.conversation["rerollRecovery"];
    if recovery.is_null() || recovery["phase"] == "prepared" { return true; }
    if generating_reroll(&history.conversation).is_none() { return false; }
    let first = &recovery["firstOutput"];
    if first.is_null() { return recovery["outputs"].as_object().is_some_and(serde_json::Map::is_empty); }

    // A trigger resend appends after the last tracked output. The first may be outside the loaded suffix.
    let (Some(id), Some(start), Some(offset), Some(tail)) = (first["id"].as_str(), recovery["startIndex"].as_u64(),
        first["offset"].as_u64(), history.messages.last()) else { return false; };
    let Some(index) = start.checked_add(offset).and_then(|index| usize::try_from(index).ok()) else { return false; };
    let Some(original) = recovery["outputs"].get(id) else { return false; };
    !id.is_empty() && original["chatId"].as_str() == Some(id) && index < history.total()
        && (index < history.offset() || history.messages.get(index - history.offset()) == Some(original))
        && tracked_reroll_predecessor(recovery, tail, (history.total() - 1) as i64)
}

/// An automatic replacement is the exact owned candidate at its original absolute position.
pub(crate) fn tracked_reroll_predecessor(recovery: &Value, row: &Value, index: i64) -> bool {
    let (Some(id), Ok(index), Some(start)) = (row["chatId"].as_str(), u64::try_from(index), recovery["startIndex"].as_u64()) else { return false; };
    let first = &recovery["firstOutput"];
    recovery["outputs"].get(id) == Some(row) && index >= start
        && (first["id"].as_str() != Some(id) || first["offset"].as_u64().and_then(|offset| start.checked_add(offset)) == Some(index))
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
    let new_first = !truth(first) && recovery["outputs"].as_object()?.is_empty();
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
