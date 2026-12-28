//! `decodeToolCall` over the stored `toolCalls` of the conversation being sent, for the replay of `<tool_call>` markers.
//!
//! A record is read with JavaScript property access, so a missing or non-object part reads as `undefined`. A field read
//! as text follows the stored-value rule, and a response that is not an array reads as no entries.

use super::{inputs::truth, prepare::ir_value};
use risunest_ir::{Budget, Error, Text, Value as Ir};
use risunest_providers::{
    common::tools::{tool_call_key, DecodedToolCall, ToolResponsePart},
    openai_compatible::request::DecodedToolCall as ChatToolCall,
};
use serde_json::Value;
use std::{borrow::Cow, sync::Arc};

/// The `toolCalls` object of the conversation as stored. A record is converted only when a marker names it.
#[derive(Clone, Debug, Default)]
pub(super) struct ToolRecords(Option<Arc<serde_json::Map<String, Value>>>);

impl ToolRecords {
    pub(super) fn capture(conversation: &Value) -> Self {
        Self(conversation.get("toolCalls").and_then(Value::as_object).cloned().map(Arc::new))
    }

    /// `getCurrentChat()?.toolCalls?.[callId]` for the marker's id, when that record is truthy. Only own records count.
    fn record(&self, marker: &Text, budget: &Budget) -> Result<Option<Ir>, Error> {
        let Some(calls) = &self.0 else { return Ok(None) };
        let Some(key) = tool_call_key(marker, budget)? else { return Ok(None) };
        let key = match key.as_unicode() {
            Some(key) => Cow::Borrowed(key),
            // Stored keys are valid Unicode, so a key with a lone surrogate names no record.
            None => match String::from_utf16(&key.units().collect::<Vec<_>>()) { Ok(key) => Cow::Owned(key), Err(_) => return Ok(None) },
        };
        match calls.get(&*key) {
            Some(record) if truth(record) => ir_value(record, 0, budget).map(Some),
            _ => Ok(None),
        }
    }

    /// The record for the Responses and Gemini builders, which read only its text results.
    pub(super) fn decode(&self, marker: &Text, budget: &Budget) -> Result<Option<DecodedToolCall>, Error> {
        match self.record(marker, budget)? {
            Some(record) => decoded(record, false, budget).map(Some),
            None => Ok(None),
        }
    }

    /// The record for the Chat Completions builder.
    pub(super) fn chat(&self, marker: &Text, budget: &Budget) -> Result<Option<ChatToolCall>, Error> {
        Ok(self.decode(marker, budget)?.map(|call| ChatToolCall {
            id: call.id, name: call.name, arguments: call.arg,
            response_texts: call.response.into_iter().filter_map(|part| match part { ToolResponsePart::Text(text) => Some(text), _ => None }).collect(),
        }))
    }

    /// The record for the Anthropic builder, which keeps a record only when `call` and `response` are truthy. Mapping
    /// a response that is not an array, or a nullish entry, throws inside its `catch`, which drops the marker.
    pub(super) fn anthropic(&self, marker: &Text, budget: &Budget) -> Result<Option<DecodedToolCall>, Error> {
        let Some(record) = self.record(marker, budget)? else { return Ok(None) };
        if !record.get(b"call", budget)?.is_some_and(Ir::truthy) { return Ok(None); }
        let Some(entries) = record.get(b"response", budget)?.and_then(Ir::array) else { return Ok(None) };
        if entries.iter().any(|entry| matches!(entry, Ir::Undefined | Ir::Null)) { return Ok(None); }
        decoded(record, true, budget).map(Some)
    }
}

fn decoded(mut record: Ir, all_parts: bool, budget: &Budget) -> Result<DecodedToolCall, Error> {
    let mut call = record.take(b"call", budget)?.unwrap_or(Ir::Undefined);
    let id = text(call.get(b"id", budget)?, budget)?;
    let name = text(call.get(b"name", budget)?, budget)?;
    let arg = call.take(b"arg", budget)?.unwrap_or(Ir::Undefined);
    let response = record.take(b"response", budget)?.unwrap_or(Ir::Undefined);
    let mut parts = Vec::new();
    for entry in response.stored_list() {
        let kind = entry.get(b"type", budget)?;
        let part = match kind {
            Some(Ir::Text(kind)) if kind.equals_ascii(b"text") => ToolResponsePart::Text(text(entry.get(b"text", budget)?, budget)?),
            _ if !all_parts => continue,
            Some(Ir::Text(kind)) if kind.equals_ascii(b"image") => ToolResponsePart::Image {
                mime_type: text(entry.get(b"mimeType", budget)?, budget)?, data: text(entry.get(b"data", budget)?, budget)?,
            },
            // The type as a template literal writes it.
            Some(Ir::Null) => ToolResponsePart::Other(Text::from_str("null", budget)?),
            None | Some(Ir::Undefined) => ToolResponsePart::Other(Text::from_str("undefined", budget)?),
            Some(kind) => ToolResponsePart::Other(text(Some(kind), budget)?),
        };
        parts.push(part);
    }
    Ok(DecodedToolCall { id, name, arg, response: parts })
}

fn text(value: Option<&Ir>, budget: &Budget) -> Result<Text, Error> {
    match value.map(|value| value.stored_text(budget)).transpose()?.flatten() {
        Some(text) => Ok(text),
        None => Text::from_str("", budget),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_generation::prepare::PREPARATION_LIMITS;
    use risunest_ir::json::stringify;
    use serde_json::json;
    use std::sync::Arc;

    fn shown(text: &Text) -> String { String::from_utf16_lossy(&text.units().collect::<Vec<_>>()) }

    // Records TypeScript would fail the send on are read by the stored-value rule; the replay keeps going.
    #[test]
    fn tool_records_read_malformed_records_by_the_stored_value_rule() {
        let budget = Budget::new(PREPARATION_LIMITS, Arc::default()).unwrap();
        let records = ToolRecords::capture(&json!({"toolCalls": {
            "falsy": 0,
            "no_call": {"response": [{"type": "text", "text": 7}]},
            "odd": {"call": {"id": 5, "name": {"nested": true}, "arg": [1]},
                "response": [null, {"type": "text", "text": {"x": 1}}, {"type": "text"}, "plain", {"type": 3}]},
            "listed": {"call": {"id": "listed", "name": "synthetic"}, "response": "not a list"},
        }}));
        let marker = |id: &str| Text::from_str(&format!("{id}\u{f100}synthetic"), &budget).unwrap();
        assert!(records.decode(&marker("falsy"), &budget).unwrap().is_none());
        assert!(records.decode(&marker("constructor"), &budget).unwrap().is_none());
        let no_call = records.chat(&marker("no_call"), &budget).unwrap().unwrap();
        assert_eq!((shown(&no_call.id), shown(&no_call.name)), (String::new(), String::new()));
        assert!(matches!(no_call.arguments, Ir::Undefined));
        assert_eq!(no_call.response_texts.iter().map(shown).collect::<Vec<_>>(), ["7"]);
        let odd = records.chat(&marker("odd"), &budget).unwrap().unwrap();
        assert_eq!((shown(&odd.id), shown(&odd.name)), ("5".to_owned(), String::new()));
        assert_eq!(shown(&stringify(&odd.arguments, &budget).unwrap().unwrap()), "[1]");
        assert_eq!(odd.response_texts.iter().map(shown).collect::<Vec<_>>(), ["", ""]);
        let listed = records.decode(&marker("listed"), &budget).unwrap().unwrap();
        assert!(listed.response.is_empty());
        // The Anthropic catch drops a record with a nullish entry or a response that is not a list.
        assert!(records.anthropic(&marker("odd"), &budget).unwrap().is_none());
        assert!(records.anthropic(&marker("listed"), &budget).unwrap().is_none());
        assert!(records.anthropic(&marker("no_call"), &budget).unwrap().is_none());
        let typed = ToolRecords::capture(&json!({"toolCalls": {"typed": {"call": {"id": "typed"},
            "response": ["plain", {"type": 3}, {"type": null}]}}}));
        let other = typed.anthropic(&marker("typed"), &budget).unwrap().unwrap().response;
        let kinds: Vec<_> = other.iter().map(|part| match part { ToolResponsePart::Other(kind) => shown(kind), _ => panic!("{part:?}") }).collect();
        assert_eq!(kinds, ["undefined", "3", "null"]);
    }
}
