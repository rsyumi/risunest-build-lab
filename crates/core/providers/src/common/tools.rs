//! Pieces of tool handling the families share: the `<tool_call>` marker scan and what `decodeToolCall` returns.

use super::js::{self, J};
use risunest_ir::{json, Budget, Error, Text, Value};

/// One entry of a tool response, as `callTool` and `decodeToolCall` give it.
#[derive(Debug)]
pub enum ToolResponsePart {
    Text(Text),
    Image { mime_type: Text, data: Text },
    /// A part of another type; the request carries `Unsupported tool response type: <type>`.
    Other(Text),
}

/// `decodeToolCall(...)` for a `<tool_call>` marker inside message content.
#[derive(Debug)]
pub struct DecodedToolCall {
    pub id: Text,
    pub name: Text,
    pub arg: Value,
    pub response: Vec<ToolResponsePart>,
}

/// `toolArgumentsText(value)`: OpenAI models take the arguments of a call as JSON text. A call keeps what its own model
/// gave.
pub(crate) fn arguments_text(value: &Value, budget: &Budget) -> Result<J, Error> {
    match value {
        Value::Text(text) => Ok(J::Str(text.copy(budget)?)),
        Value::Undefined | Value::Null => Ok(J::Str(js::text("{}", budget)?)),
        value => Ok(match json::stringify(value, budget)? { Some(text) => J::Str(text), None => J::Undefined }),
    }
}

/// `toolArgumentsObject(value)`: Claude and Gemini take the arguments of a call as an object.
pub(crate) fn arguments_object(value: &Value, budget: &Budget) -> Result<J, Error> {
    match value {
        Value::Text(text) => match json::parse_json_text(text, budget) {
            Ok(parsed @ (Value::Object(_) | Value::Array(_))) => js::from_value(&parsed, budget),
            Ok(_) | Err(Error::Syntax { .. }) => Ok(js::new_object()),
            Err(error) => Err(error),
        },
        Value::Undefined | Value::Null => Ok(js::new_object()),
        value => js::from_value(value, budget),
    }
}

fn is_line_terminator(unit: u16) -> bool { matches!(unit, 10 | 13 | 0x2028 | 0x2029) }

/// The key `decodeToolCall(marker)` looks up in the selected chat's `toolCalls`, or `None` when it looks nothing up.
pub fn tool_call_key(marker: &Text, budget: &risunest_ir::Budget) -> Result<Option<Text>, risunest_ir::Error> {
    let mut text = js::units(&marker.trim(budget)?);
    if text.starts_with(&js::utf16("<tool_call>")) { text.clear(); }
    let close = js::utf16("</tool_call>");
    if text.ends_with(&close) {
        text = js::units(&js::from_units(&text[..text.len() - close.len()], budget)?.trim(budget)?);
    }
    let id = match text.iter().position(|unit| *unit == 0xf100) { Some(at) => &text[..at], None => &text[..] };
    if id.is_empty() { return Ok(None); }
    Ok(Some(js::from_units(id, budget)?))
}


/// The matches of `/<tool_call>(.*?)<\/tool_call>/g` as `(start, inner_start, inner_end, end)` in UTF-16 units.
pub(crate) fn tool_call_matches(all: &[u16]) -> Vec<(usize, usize, usize, usize)> {
    let open = js::utf16("<tool_call>");
    let close = js::utf16("</tool_call>");
    let mut found = Vec::new();
    let mut at = 0;
    while let Some(start) = js::find_units(all, &open, at) {
        let inner = start + open.len();
        let mut cursor = inner;
        let mut matched = None;
        while cursor <= all.len() {
            if all[cursor..].starts_with(&close) { matched = Some(cursor); break; }
            if cursor == all.len() || is_line_terminator(all[cursor]) { break; }
            cursor += 1;
        }
        match matched {
            Some(end) => { found.push((start, inner, end, end + close.len())); at = end + close.len(); }
            None => at = start + 1,
        }
    }
    found
}

