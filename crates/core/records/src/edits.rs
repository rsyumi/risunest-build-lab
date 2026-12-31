//! How the stages' effects change the stored conversation, as TS stores them.

use crate::modules::strict_equals;
use crate::root::copy;
use risunest_ir::chat::MessageRole;
use risunest_ir::stage::{Effect, MessageEdit, StageError};
use risunest_ir::{Budget, OwnedVec, Text, Value};
use std::borrow::Cow;
use std::ops::Range;

fn invalid(name: &'static str) -> StageError { StageError::Invalid(Cow::Borrowed(name)) }

/// `'user'` or `'char'`.
pub fn role_text(role: MessageRole, budget: &Budget) -> Result<Text, StageError> {
    Ok(Text::from_str(match role { MessageRole::User => "user", MessageRole::Char => "char" }, budget)?)
}

fn define(target: &mut Value, key: &str, value: Value, budget: &Budget) -> Result<(), StageError> {
    Ok(target.define(Text::from_str(key, budget)?, value, budget)?)
}

fn property_mut<'a>(value: &'a mut Value, key: &str, budget: &Budget) -> Result<Option<&'a mut Value>, StageError> {
    budget.work(1)?;
    let Value::Object(properties) = value else { return Ok(None) };
    for (name, value) in properties.as_mut_slice() {
        budget.work(name.len_units().min(key.len()).saturating_add(1))?;
        if name.equals_ascii(key.as_bytes()) { return Ok(Some(value)); }
    }
    Ok(None)
}

/// `Array.prototype.at(index)`: `ToIntegerOrInfinity`, counted from the end when negative.
pub fn at_index(index: f64, length: usize) -> Option<usize> {
    let relative = if index.is_nan() { 0.0 } else { index.trunc() };
    let absolute = if relative < 0.0 { length as f64 + relative } else { relative };
    (absolute >= 0.0 && absolute < length as f64).then_some(absolute as usize)
}

/// A relative `slice` or `splice` start, clamped into `0..=length`.
pub fn relative_index(index: f64, length: usize) -> usize {
    let relative = if index.is_nan() { 0.0 } else { index.trunc() };
    if relative < 0.0 { (length as f64 + relative).max(0.0) as usize } else { relative.min(length as f64) as usize }
}

/// `getHistoryMessageAt(chat, index)` (`src/ts/process/historyWindowIndex.ts`) over a history window, the `length`
/// messages from the absolute index `window_start` to the end of the conversation: [`at_index`] over the whole
/// conversation, as the window position of the message it finds. `None` outside the conversation and before the window.
pub fn window_at_index(index: f64, window_start: usize, length: usize) -> Option<usize> {
    let relative = if index.is_nan() { 0.0 } else { index.trunc() };
    if relative < 0.0 { return at_index(relative, length); }
    let local = relative - window_start as f64;
    (local >= 0.0 && local < length as f64).then_some(local as usize)
}

/// `getHistoryMessage(chat, absoluteIndex)` over the same window: the index is read as an array key, so only a
/// non-negative integer inside the window finds a message (trigger `modifychat` and the trigger message reads).
pub fn window_index(index: f64, window_start: usize, length: usize) -> Option<usize> {
    let local = index - window_start as f64;
    (local >= 0.0 && local < length as f64 && local.fract() == 0.0).then_some(local as usize)
}

/// `sliceHistory(chat, start, end)`: the window positions that `slice(start, end)` over the whole conversation keeps,
/// `end` being `None` for `undefined`. The rows before the window are not in it, so a cut leaves them as they are.
pub fn window_slice(start: f64, end: Option<f64>, window_start: usize, length: usize) -> Range<usize> {
    let total = window_start + length;
    let from = relative_index(start, total).saturating_sub(window_start);
    let to = end.map_or(total, |end| relative_index(end, total)).saturating_sub(window_start);
    from..to.max(from)
}

/// `toHistorySpliceIndex(chat, start)`: the window position of a `splice` start given over the whole conversation, or
/// `None` when it falls before the window and TS leaves the splice out.
pub fn window_splice_index(index: f64, window_start: usize, length: usize) -> Option<usize> {
    relative_index(index, window_start + length).checked_sub(window_start)
}

/// `{ role, data, chatId }`, the message the Lua and trigger edits add.
pub(crate) fn edit_message(role: MessageRole, data: &Value, chat_id: &Text, budget: &Budget) -> Result<Value, StageError> {
    let mut message = Value::Object(OwnedVec::new(budget)?);
    define(&mut message, "role", Value::Text(role_text(role, budget)?), budget)?;
    define(&mut message, "data", copy(data, budget)?, budget)?;
    define(&mut message, "chatId", Value::Text(chat_id.copy(budget)?), budget)?;
    Ok(message)
}

/// Rebuilds the message array keeping the messages in `range` but `skip`, with `insert` going in at its position.
fn rebuild(messages: &mut OwnedVec<Value>, range: std::ops::Range<usize>, skip: Option<usize>, insert: Option<(usize, Value)>,
    budget: &Budget) -> Result<(), StageError> {
    let mut old = std::mem::replace(messages, OwnedVec::new(budget)?);
    let mut insert = insert;
    let length = old.as_slice().len();
    for (index, message) in old.as_mut_slice().iter_mut().enumerate() {
        budget.work(1)?;
        if insert.as_ref().is_some_and(|(at, _)| *at == index) { messages.push(insert.take().expect("insert").1)?; }
        if !range.contains(&index) || skip == Some(index) { continue; }
        messages.push(std::mem::replace(message, Value::Null))?;
    }
    if let Some((at, message)) = insert {
        debug_assert_eq!(at, length);
        messages.push(message)?;
    }
    Ok(())
}

/// Applies one edit to the stored message list. Out-of-window writes and writes to non-object rows are skipped.
pub fn edit_messages(stored: &mut Value, edit: &MessageEdit, budget: &Budget) -> Result<(), StageError> {
    edit_window_messages(stored, 0, edit, budget)
}

/// [`edit_messages`] on a history window: `stored` holds the messages from the absolute index `window_start` to the end
/// of the conversation, and the edit's indices count over the whole conversation by the windowed helpers above. An
/// edit addressed before the window changes nothing, the rows before the window stay as they are, and `Append` and
/// `Replace` act on the window rows.
pub fn edit_window_messages(stored: &mut Value, window_start: usize, edit: &MessageEdit, budget: &Budget)
    -> Result<(), StageError> {
    if let MessageEdit::Replace { messages: replacement } = edit {
        *stored = if replacement.array().is_some() { copy(replacement, budget)? } else { Value::Array(OwnedVec::new(budget)?) };
        return Ok(());
    }
    if !message_edit_applies(stored, window_start, edit) { return Ok(()); }
    if stored.array().is_none() { *stored = Value::Array(OwnedVec::new(budget)?); }
    let Value::Array(messages) = stored else { unreachable!("message list") };
    let length = messages.as_slice().len();
    match edit {
        MessageEdit::SetData { index, data } => {
            let Some(at) = window_at_index(*index, window_start, length) else { return Ok(()) };
            let message = &mut messages.as_mut_slice()[at];
            define(message, "data", copy(data, budget)?, budget)
        }
        MessageEdit::SetId { index, chat_id } => {
            let Some(at) = window_at_index(*index, window_start, length) else { return Ok(()) };
            let message = &mut messages.as_mut_slice()[at];
            define(message, "chatId", Value::Text(chat_id.copy(budget)?), budget)
        }
        MessageEdit::SetRole { index, role } => {
            let Some(at) = window_at_index(*index, window_start, length) else { return Ok(()) };
            let message = &mut messages.as_mut_slice()[at];
            define(message, "role", Value::Text(role_text(*role, budget)?), budget)
        }
        MessageEdit::Cut { start, end } => {
            rebuild(messages, window_slice(*start, *end, window_start, length), None, None, budget)
        }
        MessageEdit::Remove { index } => {
            let Some(at) = window_splice_index(*index, window_start, length) else { return Ok(()) };
            rebuild(messages, 0..length, Some(at), None, budget)
        }
        MessageEdit::Append { role, data, chat_id } => {
            let message = edit_message(*role, data, chat_id, budget)?;
            Ok(messages.push(message)?)
        }
        MessageEdit::Insert { index, role, data, chat_id } => {
            let Some(at) = window_splice_index(*index, window_start, length) else { return Ok(()) };
            let message = edit_message(*role, data, chat_id, budget)?;
            rebuild(messages, 0..length, None, Some((at, message)), budget)
        }
        _ => Err(invalid("message-edit")),
    }
}

/// Whether processing a message edit can change the loaded history. A caller that adopts edited history can
/// inspect this before cloning the message list.
pub fn message_edit_applies(stored: &Value, window_start: usize, edit: &MessageEdit) -> bool {
    let rows = stored.stored_list();
    let length = rows.len();
    match edit {
        MessageEdit::SetData { index, .. } | MessageEdit::SetId { index, .. } | MessageEdit::SetRole { index, .. } => {
            window_at_index(*index, window_start, length).is_some_and(|at| rows[at].object().is_some())
        }
        MessageEdit::Cut { start, end } => window_slice(*start, *end, window_start, length) != (0..length),
        MessageEdit::Remove { index } => window_splice_index(*index, window_start, length).is_some_and(|at| at < length),
        MessageEdit::Insert { index, .. } => window_splice_index(*index, window_start, length).is_some(),
        _ => true,
    }
}

/// Applies one `ir` effect to the stored conversation as TS stores it. `setChatVar` writes `scriptstate['$' + name]`
/// (`setChatVarOnConversation`, `src/ts/parser/chatVar.svelte.ts:29-39`); a character field or the persona prompt
/// belongs to its own record, not the conversation, and changes nothing here.
pub fn apply_conversation_effect(conversation: &mut Value, effect: &Effect, budget: &Budget) -> Result<(), StageError> {
    apply_window_conversation_effect(conversation, 0, effect, budget)
}

/// [`apply_conversation_effect`] on a conversation whose `message` holds a history window that starts at the absolute
/// index `window_start` ([`edit_window_messages`]).
pub fn apply_window_conversation_effect(conversation: &mut Value, window_start: usize, effect: &Effect, budget: &Budget)
    -> Result<(), StageError> {
    match effect {
        Effect::ChatVariable { name, value } => {
            if conversation.get(b"scriptstate", budget)?.and_then(Value::object).is_none() {
                let empty = Value::Object(OwnedVec::new(budget)?);
                define(conversation, "scriptstate", empty, budget)?;
            }
            let state = property_mut(conversation, "scriptstate", budget)?.expect("scriptstate");
            let mut key = Text::from_str("$", budget)?;
            key.append(name)?;
            budget.work(state.object().expect("object").len())?;
            let same = state.object().expect("object").iter().find(|(stored, _)| stored.equals(&key))
                .is_some_and(|(_, stored)| strict_equals(stored, value));
            if same { return Ok(()); }
            Ok(state.define(key, copy(value, budget)?, budget)?)
        }
        Effect::ChatField { field, value } => {
            // A written note is the chat's own, so the chat no longer reads a preset.
            if field.equals_ascii(b"note") && conversation.get(b"authorNotePreset", budget)?.is_some() {
                define(conversation, "authorNotePreset", Value::Undefined, budget)?;
            }
            let value = copy(value, budget)?;
            Ok(conversation.define(field.copy(budget)?, value, budget)?)
        }
        Effect::Message(edit) => {
            if let Some(stored) = property_mut(conversation, "message", budget)? {
                return edit_window_messages(stored, window_start, edit, budget);
            }
            let mut stored = Value::Undefined;
            if !message_edit_applies(&stored, window_start, edit) { return Ok(()); }
            edit_window_messages(&mut stored, window_start, edit, budget)?;
            define(conversation, "message", stored, budget)
        }
        Effect::CharacterField { .. } | Effect::CharacterValue { .. } | Effect::PersonaPrompt { .. } => Ok(()),
        _ => Err(invalid("effect")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use risunest_ir::{parse_json, Limits};
    use std::sync::{atomic::AtomicBool, Arc};

    #[test]
    fn variable_and_message_writes_only_replace_a_container_when_needed() {
        let budget = Budget::new(Limits { max_owned_bytes: 1 << 20, max_json_bytes: 1 << 16,
            max_text_units: 1 << 16, max_values: 1 << 16, max_depth: 64, max_work: 1 << 20 },
            Arc::new(AtomicBool::new(false))).unwrap();
        let mut chat = parse_json(r#"{"scriptstate":[],"message":{}}"#, &budget).unwrap();
        let insert = Effect::Message(MessageEdit::Insert {
            index: 3.0, role: MessageRole::User, data: Value::Number(7.0), chat_id: Text::from_str("new", &budget).unwrap(),
        });
        apply_window_conversation_effect(&mut chat, 8, &insert, &budget).unwrap();
        assert!(chat.get(b"message", &budget).unwrap().unwrap().object().is_some());

        let write = Effect::ChatVariable { name: Text::from_str("level", &budget).unwrap(), value: Value::Bool(false) };
        apply_window_conversation_effect(&mut chat, 8, &write, &budget).unwrap();
        let state = chat.get(b"scriptstate", &budget).unwrap().unwrap();
        assert!(matches!(state.get(b"$level", &budget).unwrap(), Some(Value::Bool(false))));

        let append = Effect::Message(MessageEdit::Append {
            role: MessageRole::User, data: Value::Number(7.0), chat_id: Text::from_str("new", &budget).unwrap(),
        });
        apply_window_conversation_effect(&mut chat, 8, &append, &budget).unwrap();
        let rows = chat.get(b"message", &budget).unwrap().unwrap().stored_list();
        assert_eq!(rows.len(), 1);
        assert!(matches!(rows[0].get(b"data", &budget).unwrap(), Some(Value::Number(7.0))));
    }
}
