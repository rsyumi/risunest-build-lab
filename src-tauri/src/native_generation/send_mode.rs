use super::inputs::{unsupported, PreparationError, PreparationSnapshot, SendMode};
use serde::Deserialize;
use serde_json::Value;

const MAX_CONTINUE_TOKENS: u64 = 1 << 53;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct SendIntentDto {
    kind: Option<String>,
    used_continue_tokens: Option<Value>,
}

pub(super) fn from_intent(intent: Option<&SendIntentDto>) -> Result<SendMode, PreparationError> {
    let Some(intent) = intent else { return Err(unsupported("sendMode")) };
    match intent.kind.as_deref() {
        Some("ordinary") => Ok(SendMode::Ordinary),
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

pub(crate) fn admit(snapshot: &PreparationSnapshot, mode: SendMode) -> Result<(), PreparationError> {
    if !snapshot.history.conversation["rerollRecovery"].is_null() {
        return Err(unsupported("sendMode.reroll"));
    }
    if let SendMode::Continue { .. } = mode {
        if snapshot.history.messages.is_empty() {
            return Err(PreparationError::Invalid("continue-empty-conversation".into()));
        }
        return Err(unsupported("sendMode.continue"));
    }
    Ok(())
}
