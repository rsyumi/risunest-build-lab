//! The event-stream reader of `requestClaudeHTTP` (`anthropic.ts:870-1010`), including its replay of the last complete line
//! on every chunk and the `thinking` flag that survives that replay.

use super::BuildError;
use crate::common::js;
use risunest_ir::{json, Budget, Error, Text, Utf8Decoder, Value};

/// Decodes the event stream. Feed it the body chunks in order; each [`StreamSession::feed`] gives the snapshot
/// `{ "0": text }` TS enqueues for that chunk, and [`StreamSession::finish`] the closing one.
pub struct StreamSession {
    decoder: Utf8Decoder,
    text: Vec<u16>,
    /// `text` before the line processed last, which every chunk restores.
    previous_len: usize,
    parser_data: Vec<u16>,
    /// Offsets of the `\n` units in `parser_data`.
    newlines: Vec<usize>,
    /// Index into the lines, which starts at zero and is stepped back once per chunk.
    next_line: isize,
    pending_line_bytes: usize,
    thinking: bool,
    retry_overload: bool,
    overloaded: bool,
}

/// The value a JavaScript `a?.b` read gives: own members of an object only.
fn member<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    match value {
        Value::Object(entries) => entries.as_slice().iter().find(|(name, _)| name.equals_ascii(key.as_bytes())).map(|(_, value)| value),
        _ => None,
    }
}

fn kind_of(value: Option<&Value>) -> Option<&Text> {
    match value { Some(Value::Text(text)) => Some(text), _ => None }
}

/// `String(value)` for a member that was appended with `+`; `undefined` and `null` mean `??` supplies `''`.
fn appended(value: Option<&Value>, nullish_is_empty: bool, budget: &Budget) -> Result<Vec<u16>, BuildError> {
    Ok(match value {
        None | Some(Value::Undefined | Value::Null) if nullish_is_empty => Vec::new(),
        None | Some(Value::Undefined) => js::utf16("undefined"),
        Some(Value::Null) => js::utf16("null"),
        Some(Value::Bool(flag)) => js::utf16(if *flag { "true" } else { "false" }),
        Some(number @ Value::Number(_)) => js::units(&number.to_text(budget)?),
        Some(Value::Text(text)) => js::units(text),
        Some(Value::Array(_) | Value::Object(_)) => return Err(BuildError::Unsupported("stream-value-not-text")),
    })
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Undefined | Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => *number != 0.0 && !number.is_nan(),
        Value::Text(text) => text.len_units() != 0,
        Value::Array(_) | Value::Object(_) => true,
    }
}

impl Default for StreamSession {
    fn default() -> Self { Self::new() }
}

impl StreamSession {
    pub fn new() -> Self {
        Self { decoder: Utf8Decoder::new(), text: Vec::new(), previous_len: 0, parser_data: Vec::new(), newlines: Vec::new(),
            next_line: 0, pending_line_bytes: 0, thinking: false, retry_overload: false, overloaded: false }
    }

    /// Stop at an overload error instead of showing it.
    pub fn retrying_overload(mut self, retry: bool) -> Self {
        self.retry_overload = retry;
        self
    }

    /// The stream reported an overload, which discarded its text. The caller sends the request again.
    pub fn overloaded(&self) -> bool { self.overloaded }

    fn open_thoughts(&mut self) {
        if !self.thinking { self.text.extend(js::utf16("<Thoughts>\n")); self.thinking = true; }
    }

    /// `parseEvent`: a line that is not JSON, or throws, changes nothing.
    fn event(&mut self, source: &str, budget: &Budget) -> Result<(), BuildError> {
        let parsed = match json::parse(source, budget) {
            Ok(parsed) => parsed,
            Err(Error::Syntax { .. }) => return Ok(()),
            Err(other) => return Err(other.into()),
        };
        let kind = kind_of(member(&parsed, "type"));
        if kind.is_some_and(|kind| kind.equals_ascii(b"content_block_delta")) {
            let delta = member(&parsed, "delta");
            let delta_kind = delta.and_then(|delta| kind_of(member(delta, "type")));
            let is = |names: &[&str]| delta_kind.is_some_and(|kind| names.iter().any(|name| kind.equals_ascii(name.as_bytes())));
            if is(&["text", "text_delta"]) {
                if self.thinking { self.text.extend(js::utf16("</Thoughts>\n\n")); self.thinking = false; }
                let value = delta.and_then(|delta| member(delta, "text"));
                self.text.extend(appended(value, true, budget)?);
            }
            if is(&["thinking", "thinking_delta"]) {
                self.open_thoughts();
                let value = delta.and_then(|delta| member(delta, "thinking"));
                self.text.extend(appended(value, true, budget)?);
            }
            if is(&["redacted_thinking"]) {
                self.open_thoughts();
                self.text.extend(js::utf16("\n{{redacted_thinking}}\n"));
            }
        }
        if kind.is_some_and(|kind| kind.equals_ascii(b"error")) {
            let message = member(&parsed, "error").and_then(|error| member(error, "message"));
            if let Some(value) = message.filter(|value| truthy(value)) {
                // `errormsg.toLocaleLowerCase()` throws for anything but text, which drops the event.
                let Value::Text(text) = value else { return Ok(()) };
                if self.retry_overload && super::response::overloaded(text) {
                    self.overloaded = true;
                    return Ok(());
                }
            }
            self.text.extend(js::utf16("Error:"));
            self.text.extend(appended(message, false, budget)?);
        }
        Ok(())
    }

    fn line(&self, index: usize) -> &[u16] {
        let start = if index == 0 { 0 } else { self.newlines[index - 1] + 1 };
        &self.parser_data[start..self.newlines[index]]
    }

    pub fn snapshot(&self, budget: &Budget) -> Result<Text, Error> { Text::from_units(&self.text, budget) }

    /// One chunk of the body. The decoder keeps incomplete UTF-8 until the next chunk.
    pub fn feed(&mut self, chunk: &[u8], budget: &Budget) -> Result<Text, BuildError> {
        self.push(chunk, budget.limits().max_json_bytes, budget.limits().max_text_units, budget)?;
        Ok(self.snapshot(budget)?)
    }

    /// Advance one chunk without copying the cumulative output before the caller is ready to publish it.
    pub fn push(&mut self, chunk: &[u8], max_line_bytes: usize, max_output_units: usize, budget: &Budget) -> Result<(), BuildError> {
        let previous_len = self.text.len();
        let previous_thinking = self.thinking;
        let result = self.push_chunk(chunk, max_line_bytes, max_output_units, budget);
        if result.is_err() {
            self.text.truncate(previous_len);
            self.thinking = previous_thinking;
        }
        result
    }

    fn push_chunk(&mut self, chunk: &[u8], max_line_bytes: usize, max_output_units: usize, budget: &Budget) -> Result<(), BuildError> {
        let decoded = self.decoder.decode(chunk, false, budget)?;
        for ch in decoded.as_unicode().expect("network decoder emits Unicode").chars() {
            if ch == '\n' {
                self.newlines.push(self.parser_data.len());
                self.pending_line_bytes = 0;
            } else {
                self.pending_line_bytes = self.pending_line_bytes.checked_add(ch.len_utf8()).filter(|&value| value <= max_line_bytes)
                    .ok_or(Error::Limit("stream-line-bytes"))?;
            }
            self.parser_data.extend_from_slice(ch.encode_utf16(&mut [0; 2]));
        }
        let complete = self.newlines.len() as isize;
        while self.next_line < complete {
            self.previous_len = self.text.len();
            if self.next_line >= 0 {
                let line = self.line(self.next_line as usize);
                if line.starts_with(&js::utf16("data: ")) {
                    let source = String::from_utf16_lossy(&line[6..]);
                    self.event(&source, budget)?;
                    if self.overloaded {
                        *self = Self { overloaded: true, ..Self::new() };
                        return Ok(());
                    }
                }
            }
            self.next_line += 1;
        }
        self.next_line -= 1;
        self.text.truncate(self.previous_len);
        if self.text.len() > max_output_units { return Err(Error::Limit("output-value-units").into()); }
        if self.next_line > 0 {
            // Future chunks replay only the last complete line. Keep it and the unfinished tail.
            let keep = self.next_line as usize;
            let start = self.newlines[keep - 1] + 1;
            self.parser_data.drain(..start);
            self.newlines.drain(..keep);
            for end in &mut self.newlines { *end -= start; }
            self.next_line = 0;
        }
        Ok(())
    }

    /// The end of the body: an open `<Thoughts>` block is closed and the text is enqueued once more.
    pub fn finish(&mut self, budget: &Budget) -> Result<Option<Text>, Error> {
        if !self.thinking { return Ok(None); }
        self.text.extend(js::utf16("</Thoughts>\n\n"));
        self.thinking = false;
        Ok(Some(self.snapshot(budget)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use risunest_ir::Limits;
    use std::sync::Arc;

    #[test]
    fn stream_bounds_partial_lines_without_retaining_complete_history() {
        let budget = Budget::new(Limits { max_owned_bytes: 2 * 1024 * 1024, max_json_bytes: 1024, max_text_units: 1024,
            max_values: 1024, max_depth: 16, max_work: 1024 * 1024 }, Arc::default()).unwrap();
        let mut stream = StreamSession::new();
        let delta = br#"data: {"type":"content_block_delta","delta":{"type":"thinking_delta","thinking":"Synthetic thought"}}

"#;
        stream.push(delta, 128, 128, &budget).unwrap();
        for _ in 0..100 { stream.push(b": ping\n\n", 128, 128, &budget).unwrap(); }
        assert_eq!(stream.snapshot(&budget).unwrap().as_unicode(), Some("<Thoughts>\nSynthetic thought"));
        assert_eq!(stream.parser_data, [10]);
        let reply = br#"data: {"type":"content_block_delta","delta":{"type":"text_delta","text":"Too much output"}}

"#;
        assert!(matches!(stream.push(reply, 128, 32, &budget), Err(BuildError::Budget(Error::Limit("output-value-units")))));
        assert_eq!(stream.snapshot(&budget).unwrap().as_unicode(), Some("<Thoughts>\nSynthetic thought"));
        assert_eq!(stream.finish(&budget).unwrap().unwrap().as_unicode(), Some("<Thoughts>\nSynthetic thought</Thoughts>\n\n"));

        let mut stream = StreamSession::new();
        stream.push(&[b'x'; 127], 128, 128, &budget).unwrap();
        assert!(matches!(stream.push("한\n".as_bytes(), 128, 128, &budget), Err(BuildError::Budget(Error::Limit("stream-line-bytes")))));
    }
}
