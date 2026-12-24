//! The event-stream reader of `requestGoogle` (`getTranStream` and the display part of `wrapToolStream`,
//! `google.ts:1000-1330`), including its replay of the whole buffer on every chunk: a line that cannot be read, or the
//! `[DONE]` line, drops the chunk's snapshot and every later one. A response that asks for tools is declined unless the
//! session was opened for the tool loop; one that carries a thought signature to save is declined.

use super::BuildError;
use crate::common::js::{self, J};
use crate::common::jsprop::{nullish, read, read_optional, truthy, Thrown};
use crate::common::jsprop::stringify;
use crate::common::schema::extract_json_text;
use crate::common::wire;
use risunest_ir::{json, Budget, Error, OwnedVec, Text, Utf8Decoder, Value};

/// `readed['__usageMetadata']` and `readed['__modelStatus']`: the `JSON.stringify` of the last values seen.
#[derive(Clone, Debug, Default)]
pub struct StreamMeta {
    pub usage_metadata: Option<String>,
    pub model_status: Option<String>,
}

#[derive(Default)]
struct State {
    content: Vec<u16>,
    thoughts: Vec<u16>,
    last_thought: Option<usize>,
    saw_text: bool,
    empty_text_parts: usize,
    meta: StreamMeta,
    /// `readed.__modelStatus` was assigned before `readed.__usageMetadata`.
    status_first: bool,
    /// `JSON.parse(readed.__tool_calls)`.
    calls: Vec<J>,
    /// `readed.__sign_text` and `readed.__sign_function`.
    sign_text: Option<J>,
    sign_function: Option<J>,
}

/// What `wrapToolStream` reads from the last value when the body ends (`google.ts:1098-1110`).
#[derive(Debug)]
pub(crate) struct StreamRound {
    /// `value["0"]`.
    pub content: Text,
    /// `thoughts + lastThought`.
    pub thoughts: Text,
    pub calls: Vec<J>,
    pub sign_text: Option<J>,
    pub sign_function: Option<J>,
}

/// What reading one line does to the chunk.
enum Flow { Continue, Drop }

pub struct StreamSession {
    decoder: Utf8Decoder,
    line: Vec<u16>,
    line_bytes: usize,
    state: State,
    // A valid unterminated line is visible immediately, but the next chunk can still invalidate it.
    preview: State,
    visible_content: usize,
    visible_thoughts: usize,
    visible_last_thought: Option<usize>,
    visible_empty_text_parts: usize,
    new_empty_text: bool,
    /// A complete line failed: every later chunk fails in the same place.
    poisoned: bool,
    stream_thoughts: bool,
    extract: Option<Text>,
    save_signatures: bool,
    last_meta: Option<StreamMeta>,
    /// Function calls are collected for the tool loop instead of declined.
    rounds: bool,
    visible_calls: usize,
    visible_sign_text: Option<J>,
    visible_sign_function: Option<J>,
    visible_status_first: bool,
}

impl StreamSession {
    /// `stream_thoughts` is `db.streamGeminiThoughts`; `save_signatures` is `arg.saveSignatures`, which declines a
    /// signature on a text part.
    pub fn new(stream_thoughts: bool, save_signatures: bool) -> Self {
        Self { decoder: Utf8Decoder::new(), line: Vec::new(), line_bytes: 0, state: State::default(),
            preview: State::default(), visible_content: 0, visible_thoughts: 0, visible_last_thought: None,
            visible_empty_text_parts: 0, new_empty_text: false,
            poisoned: false, stream_thoughts, extract: None, save_signatures, last_meta: None,
            rounds: false, visible_calls: 0, visible_sign_text: None, visible_sign_function: None, visible_status_first: false }
    }

    /// Use the same resolved key for every snapshot of this response.
    pub fn with_extract(mut self, extract: Option<Text>) -> Self {
        self.extract = extract;
        self
    }

    // wrapToolStream extracts only the cumulative answer, before adding thoughts and tool history.
    fn content(&self, budget: &Budget) -> Result<Text, Error> {
        let mut units = self.state.content[..self.visible_content].to_vec();
        units.extend_from_slice(&self.preview.content);
        let text = Text::from_units(&units, budget)?;
        match &self.extract {
            Some(key) => extract_json_text(&text, key, budget),
            None => Ok(text),
        }
    }

    /// A session for the tool loop: a function call is collected for [`Self::round`] instead of declined.
    pub(crate) fn with_tool_calls(stream_thoughts: bool, save_signatures: bool) -> Self {
        Self { rounds: true, ..Self::new(stream_thoughts, save_signatures) }
    }

    /// Blank chunks and SSE comments alone must not add a separator to a published tool prefix.
    pub(crate) fn has_value(&self) -> bool {
        self.visible_empty_text_parts != 0 || self.has_update()
    }

    pub(crate) fn has_update(&self) -> bool {
        self.new_empty_text || self.visible_content != 0 || self.visible_thoughts != 0 || self.visible_calls != 0
            || self.preview.saw_text || !self.preview.calls.is_empty() || self.last_meta.is_some()
    }

    /// The last value the TypeScript transform enqueued, as the tool loop reads it.
    pub(crate) fn round(&self, budget: &Budget) -> Result<StreamRound, Error> {
        let join = |base: &[u16], tail: &[u16]| { let mut all = base.to_vec(); all.extend_from_slice(tail); Text::from_units(&all, budget) };
        let calls = self.state.calls[..self.visible_calls].iter().chain(&self.preview.calls).map(|call| js::clone_j(call, budget)).collect::<Result<_, _>>()?;
        let sign = |preview: &Option<J>, visible: &Option<J>| preview.as_ref().or(visible.as_ref()).map(|value| js::clone_j(value, budget)).transpose();
        Ok(StreamRound {
            content: self.content(budget)?,
            thoughts: join(&self.state.thoughts[..self.visible_thoughts], &self.preview.thoughts)?,
            calls,
            sign_text: sign(&self.preview.sign_text, &self.visible_sign_text)?,
            sign_function: sign(&self.preview.sign_function, &self.visible_sign_function)?,
        })
    }

    /// The `meta_gemini_stream` payload for the interceptors, once the body has ended.
    pub fn finish(self) -> Option<StreamMeta> { self.last_meta }

    /// `initStreamState(lastValue)`, which `wrapToolStream` passes to the `meta_gemini_stream` interceptors when the body
    /// ends without a function call (`google.ts:1099-1100,1278-1285`), in the key order of that object.
    pub fn last_value(&self, budget: &Budget) -> Result<Value, Error> {
        let mut thoughts = self.state.thoughts[..self.visible_thoughts].to_vec();
        let split = if self.preview.saw_text { thoughts.len() + self.preview.last_thought.unwrap_or(self.preview.thoughts.len()) }
            else { self.visible_last_thought.unwrap_or(thoughts.len()) };
        thoughts.extend_from_slice(&self.preview.thoughts);
        let text = |units: &[u16]| Text::from_units(units, budget).map(Value::Text);
        let sign = |preview: &Option<J>, visible: &Option<J>| match preview.as_ref().or(visible.as_ref()) {
            Some(value) => wire::to_value(value, budget),
            None => text(&[]),
        };
        let mut fields = vec![
            ("0", Value::Text(self.content(budget)?)),
            ("__sign_text", sign(&self.preview.sign_text, &self.visible_sign_text)?),
            ("__sign_function", sign(&self.preview.sign_function, &self.visible_sign_function)?),
            ("__last_thought", text(&thoughts[split..])?),
            ("__thoughts", text(&thoughts[..split])?),
            ("__tool_calls", text(&js::utf16("[]")[..])?),
        ];
        let meta = self.last_meta.clone().unwrap_or_default();
        let usage = meta.usage_metadata.map(|json| ("__usageMetadata", json));
        let status = meta.model_status.map(|json| ("__modelStatus", json));
        let ordered = if self.visible_status_first { [status, usage] } else { [usage, status] };
        for (name, json) in ordered.into_iter().flatten() { fields.push((name, Value::Text(Text::from_str(&json, budget)?))); }
        let mut value = Value::Object(OwnedVec::new(budget)?);
        for (name, field) in fields { value.define(Text::from_str(name, budget)?, field, budget)?; }
        Ok(value)
    }

    /// The last value the TypeScript transform enqueued, even if a later chunk was dropped.
    pub fn snapshot(&self, budget: &Budget) -> Result<Text, Error> {
        let mut out = Vec::new();
        let base = &self.state.thoughts[..self.visible_thoughts];
        let tail = &self.preview.thoughts;
        if self.stream_thoughts {
            let (base_split, tail_split) = if self.preview.saw_text {
                (base.len(), self.preview.last_thought.unwrap_or(tail.len()))
            } else { (self.visible_last_thought.unwrap_or(base.len()), 0) };
            if base_split + tail_split != 0 {
                out.extend(js::utf16("<Thoughts>\n\n")); out.extend(&base[..base_split]); out.extend(&tail[..tail_split]);
                out.extend(js::utf16("\n\n</Thoughts>\n\n"));
            }
            if base_split != base.len() || tail_split != tail.len() {
                out.extend(&base[base_split..]); out.extend(&tail[tail_split..]); out.extend(js::utf16("\n\n"));
            }
        } else if !base.is_empty() || !tail.is_empty() {
            out.extend(js::utf16("<Thoughts>\n\n")); out.extend(base); out.extend(tail); out.extend(js::utf16("\n\n</Thoughts>\n\n"));
        }
        if self.extract.is_some() {
            out.extend(self.content(budget)?.units());
        } else {
            out.extend(&self.state.content[..self.visible_content]);
            out.extend(&self.preview.content);
        }
        Text::from_units(&out, budget)
    }

    fn apply(state: &mut State, line: &[u16], save_signatures: bool, rounds: bool, max_units: usize, budget: &Budget) -> Result<Flow, BuildError> {
        if !line.starts_with(&js::utf16("data: ")) { return Ok(Flow::Continue); }
        // An object that is not closed yet is no JSON, which each chunk of a long line would find out by reading it all.
        let ends_open = |unit: u16| unit != u16::from(b'}') && unit != 0xfeff && !char::from_u32(unit.into()).is_some_and(char::is_whitespace);
        if line.get(6) == Some(&u16::from(b'{')) && line.last().is_some_and(|&unit| ends_open(unit)) { return Ok(Flow::Drop); }
        let trimmed = Text::from_units(&line[6..], budget)?.trim(budget)?;
        if trimmed.equals_ascii(b"[DONE]") { return Ok(Flow::Drop); }
        let source = String::from_utf16_lossy(&js::units(&trimmed));
        let parsed = match json::parse(&source, budget) {
            Ok(value) => value,
            Err(Error::Syntax { .. }) => return Ok(Flow::Drop),
            Err(other) => return Err(other.into()),
        };
        let data = js::from_value(&parsed, budget)?;
        // Any exception inside the `try` drops the chunk.
        let chain = (|| -> Result<Option<&J>, Thrown> {
            let candidates = read(Some(&data), "candidates")?;
            let first = read_optional(candidates, "0")?;
            let content = read_optional(first, "content")?;
            read_optional(content, "parts")
        })();
        let Ok(parts) = chain else { return Ok(Flow::Drop) };
        if truthy(parts) {
            let list: &[J] = match parts {
                Some(J::Arr(items)) => items,
                // `for (const part of "text")` visits characters, none of which has a member.
                Some(J::Str(_)) => &[],
                _ => return Ok(Flow::Drop),
            };
            for part in list {
                if nullish(Some(part)) { return Ok(Flow::Drop); }
                let Ok(text) = read(Some(part), "text") else { return Ok(Flow::Drop) };
                if truthy(text) {
                    let Some(J::Str(shown)) = text else { return Err(BuildError::Unsupported("part-text-not-text")) };
                    let thought = read(Some(part), "thought").map(|value| truthy(value)).unwrap_or(false);
                    if state.content.len() + state.thoughts.len() + shown.len_units() > max_units {
                        return Err(Error::Limit("stream-output-units").into());
                    }
                    state.saw_text = true;
                    state.last_thought = thought.then_some(state.thoughts.len());
                    if thought { state.thoughts.extend(shown.units()); } else { state.content.extend(shown.units()); }
                    let signature = read(Some(part), "thoughtSignature").unwrap_or(None);
                    if truthy(signature) && save_signatures {
                        return Err(BuildError::Unsupported("signature-response"));
                    }
                    if truthy(signature) { state.sign_text = signature.map(|value| js::clone_j(value, budget)).transpose()?; }
                } else if matches!(text, Some(J::Str(_))) {
                    state.empty_text_parts += 1;
                }
                let call = read(Some(part), "functionCall").unwrap_or(None);
                if truthy(call) {
                    if !rounds { return Err(BuildError::Unsupported("tool-round")); }
                    state.calls.push(js::json_round_trip(js::clone_j(call.expect("truthy"), budget)?));
                    let signature = read(Some(part), "thoughtSignature").unwrap_or(None);
                    if truthy(signature) {
                        if save_signatures { return Err(BuildError::Unsupported("signature-response")); }
                        state.sign_function = signature.map(|value| js::clone_j(value, budget)).transpose()?;
                    }
                }
            }
        }
        let usage = read(Some(&data), "usageMetadata").unwrap_or(None);
        if truthy(usage) { state.meta.usage_metadata = Some(String::from_utf16_lossy(&js::units(&stringify(usage.expect("truthy"), budget)?))); }
        let status = read(Some(&data), "modelStatus").unwrap_or(None);
        if truthy(status) {
            state.status_first |= state.meta.usage_metadata.is_none() && state.meta.model_status.is_none();
            state.meta.model_status = Some(String::from_utf16_lossy(&js::units(&stringify(status.expect("truthy"), budget)?)));
        }
        Ok(Flow::Continue)
    }

    /// One chunk of the body. The decoder keeps incomplete UTF-8 until the next chunk.
    /// A dropped chunk returns no snapshot.
    pub fn feed(&mut self, chunk: &[u8], budget: &Budget) -> Result<Option<Text>, BuildError> {
        if self.push(chunk, budget.limits().max_json_bytes, budget.limits().max_text_units, budget)? {
            Ok(Some(self.snapshot(budget)?))
        } else { Ok(None) }
    }

    /// Consume one network chunk without copying the cumulative text until the sink is ready.
    pub fn push(&mut self, chunk: &[u8], max_line_bytes: usize, max_output_units: usize, budget: &Budget) -> Result<bool, BuildError> {
        if self.poisoned { return Ok(false); }
        let decoded = self.decoder.decode(chunk, false, budget)?;
        for ch in decoded.as_unicode().expect("the network decoder emits Unicode").chars() {
            if ch == '\n' {
                if let Flow::Drop = Self::apply(&mut self.state, &self.line, self.save_signatures, self.rounds, max_output_units, budget)? {
                    self.poisoned = true;
                    self.line.clear();
                    return Ok(false);
                }
                self.line.clear();
                self.line_bytes = 0;
            } else {
                self.line_bytes += ch.len_utf8();
                if self.line_bytes > max_line_bytes { return Err(Error::Limit("stream-line-bytes").into()); }
                self.line.extend_from_slice(ch.encode_utf16(&mut [0; 2]));
            }
        }
        let mut preview = State::default();
        let remaining = max_output_units.checked_sub(self.state.content.len() + self.state.thoughts.len())
            .ok_or(Error::Limit("stream-output-units"))?;
        if let Flow::Drop = Self::apply(&mut preview, &self.line, self.save_signatures, self.rounds, remaining, budget)? { return Ok(false); }
        self.visible_calls = self.state.calls.len();
        self.visible_sign_text = self.state.sign_text.as_ref().map(|value| js::clone_j(value, budget)).transpose()?;
        self.visible_sign_function = self.state.sign_function.as_ref().map(|value| js::clone_j(value, budget)).transpose()?;
        self.visible_content = self.state.content.len();
        self.visible_thoughts = self.state.thoughts.len();
        self.visible_last_thought = self.state.last_thought;
        // A line first seen as a preview is parsed again when its newline arrives.
        let empty_text_parts = self.state.empty_text_parts + preview.empty_text_parts;
        self.new_empty_text = empty_text_parts > self.visible_empty_text_parts;
        self.visible_empty_text_parts = empty_text_parts;
        // The earlier lines of the buffer created the keys first.
        let status_first = |state: &State| state.meta.usage_metadata.is_none() || state.status_first;
        let seen = self.state.meta.usage_metadata.is_some() || self.state.meta.model_status.is_some();
        self.visible_status_first = if seen { status_first(&self.state) } else { status_first(&preview) };
        let meta = StreamMeta {
            usage_metadata: preview.meta.usage_metadata.take().or_else(|| self.state.meta.usage_metadata.clone()),
            model_status: preview.meta.model_status.take().or_else(|| self.state.meta.model_status.clone()),
        };
        if meta.usage_metadata.is_some() || meta.model_status.is_some() { self.last_meta = Some(meta); }
        self.preview = preview;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use risunest_ir::Limits;

    #[test]
    fn stream_preserves_last_visible_tail_and_bounds_unfinished_lines() {
        let budget = Budget::new(Limits { max_owned_bytes: 2 * 1024 * 1024, max_json_bytes: 64 * 1024, max_text_units: 4096,
            max_values: 4096, max_depth: 16, max_work: 1024 * 1024 }, Default::default()).unwrap();
        let mut session = StreamSession::new(false, false);
        let event = br#"data: {"candidates":[{"content":{"parts":[{"text":"A"}]}}]}"#;
        assert!(session.push(event, 128, 16, &budget).unwrap());
        assert!(!session.push(b"x\n", 128, 16, &budget).unwrap());
        assert!(!session.push(event, 128, 16, &budget).unwrap());
        assert_eq!(session.snapshot(&budget).unwrap().as_unicode(), Some("A"));

        let mut session = StreamSession::new(false, false);
        for _ in 0..16 {
            session.push(event, 128, 16, &budget).unwrap();
            session.push(b"\n", 128, 16, &budget).unwrap();
        }
        assert!(matches!(session.push(event, 128, 16, &budget), Err(BuildError::Budget(Error::Limit("stream-output-units")))));
        assert_eq!(session.snapshot(&budget).unwrap().as_unicode(), Some("AAAAAAAAAAAAAAAA"));

        let mut session = StreamSession::new(false, false);
        session.push(b": ", 4, 16, &budget).unwrap();
        assert!(matches!(session.push("한".as_bytes(), 4, 16, &budget), Err(BuildError::Budget(Error::Limit("stream-line-bytes")))));
    }
}
