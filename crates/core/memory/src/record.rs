//! Reading the memory record a chat stores, and ending a run without losing the summaries it paid for.
use risunest_ir::{chat::copy_value, stage::StageError, Budget, OwnedVec, Text, Value};
use std::{borrow::Cow, ops::Deref};

/// The record does not have the shape its mode stores, so the policy leaves it as it is and ends the run.
pub const UNREADABLE_RECORD: &str = "memory-record";
pub(crate) fn unreadable() -> StageError { StageError::Invalid(Cow::Borrowed(UNREADABLE_RECORD)) }

/// A text field as stored, or the text another stored type reads as. The record keeps the stored value.
pub(crate) enum StoredText<'a> { Stored(&'a Text), Read(Text) }
impl Deref for StoredText<'_> {
    type Target = Text;
    fn deref(&self) -> &Text { match self { Self::Stored(text) => text, Self::Read(text) => text } }
}

pub(crate) fn text_field<'a>(entry: &'a Value, field: &[u8], budget: &Budget) -> Result<StoredText<'a>, StageError> {
    let value = entry.get(field, budget)?.unwrap_or(&Value::Undefined);
    if let Value::Text(text) = value { return Ok(StoredText::Stored(text)); }
    Ok(StoredText::Read(match value.stored_text(budget)? { Some(text) => text, None => Text::from_str("", budget)? }))
}

pub(crate) fn copies(values: &OwnedVec<Value>, budget: &Budget) -> Result<OwnedVec<Value>, StageError> {
    let mut copy = OwnedVec::new(budget)?;
    for value in values.as_slice() { copy.push(copy_value(value, 0, budget)?)?; }
    Ok(copy)
}

/// `throwIfAborted`'s error.
pub(crate) const ABORTED: &str = "AbortError: signal is aborted without reason";

/// What a run shows when `error` ends it after a new summary.
pub(crate) fn ended(prefix: &str, error: &StageError, budget: &Budget) -> Result<Text, StageError> {
    if let StageError::Host(message) = error { return Ok(Text::from_units(message, budget)?); }
    let mut message = Text::from_str(prefix, budget)?;
    message.append(&Text::from_str(match error {
        StageError::Unsupported(name) | StageError::Invalid(name) | StageError::Limit(name) => name,
        // An aborted run, and any error added later.
        _ => ABORTED,
    }, budget)?)?;
    Ok(message)
}
