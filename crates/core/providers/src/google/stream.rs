//! The event-stream reader of `requestGoogle` (`getTranStream` and the display part of `wrapToolStream`). A read of the
//! body enqueues one value when it completes an event that can be read. An event that cannot be read is passed over, and
//! `[DONE]` ends the text. A response that asks for tools is declined unless the session was opened for the tool loop;
//! one that carries a thought signature to save is declined.

use super::BuildError;
use crate::common::event_stream::EventReader;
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

/// `readed` and `toolCallsData`.
#[derive(Default)]
struct State {
    content: Vec<u16>,
    /// `readed.__thoughts + readed.__last_thought`, and where the last one starts.
    thoughts: Vec<u16>,
    last_thought: Option<usize>,
    meta: StreamMeta,
    /// `readed.__modelStatus` was assigned before `readed.__usageMetadata`.
    status_first: bool,
    calls: Vec<J>,
    /// `readed.__sign_text` and `readed.__sign_function`.
    sign_text: Option<J>,
    sign_function: Option<J>,
}

/// The part of the state in the value that was enqueued last. An event that breaks off leaves what it had added for the
/// next value.
#[derive(Default)]
struct Shown {
    content: usize,
    thoughts: usize,
    last_thought: Option<usize>,
    meta: StreamMeta,
    status_first: bool,
    calls: usize,
    sign_text: Option<J>,
    sign_function: Option<J>,
}

/// What `wrapToolStream` reads from the last value when the body ends.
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

pub struct StreamSession {
    decoder: Utf8Decoder,
    reader: EventReader,
    /// `[DONE]` or the end of the body was read.
    done: bool,
    state: State,
    shown: Option<Shown>,
    stream_thoughts: bool,
    extract: Option<Text>,
    save_signatures: bool,
    /// Function calls are collected for the tool loop instead of declined.
    rounds: bool,
}

impl StreamSession {
    /// `stream_thoughts` is `db.streamGeminiThoughts`; `save_signatures` is `arg.saveSignatures`, which declines a
    /// signature on a text part.
    pub fn new(stream_thoughts: bool, save_signatures: bool) -> Self {
        Self { decoder: Utf8Decoder::new(), reader: EventReader::new(), done: false, state: State::default(), shown: None,
            stream_thoughts, extract: None, save_signatures, rounds: false }
    }

    /// Use the same resolved key for every snapshot of this response.
    pub fn with_extract(mut self, extract: Option<Text>) -> Self {
        self.extract = extract;
        self
    }

    fn shown_content(&self) -> &[u16] { &self.state.content[..self.shown.as_ref().map_or(0, |shown| shown.content)] }

    fn shown_thoughts(&self) -> &[u16] { &self.state.thoughts[..self.shown.as_ref().map_or(0, |shown| shown.thoughts)] }

    // wrapToolStream extracts only the cumulative answer, before adding thoughts and tool history.
    fn content(&self, budget: &Budget) -> Result<Text, Error> {
        let text = Text::from_units(self.shown_content(), budget)?;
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
    pub(crate) fn has_value(&self) -> bool { self.shown.is_some() }

    /// The last value the TypeScript transform enqueued, as the tool loop reads it.
    pub(crate) fn round(&self, budget: &Budget) -> Result<StreamRound, Error> {
        let shown = self.shown.as_ref();
        let sign = |value: Option<&J>| value.map(|value| js::clone_j(value, budget)).transpose();
        Ok(StreamRound {
            content: self.content(budget)?,
            thoughts: Text::from_units(self.shown_thoughts(), budget)?,
            calls: self.state.calls[..shown.map_or(0, |shown| shown.calls)].iter().map(|call| js::clone_j(call, budget)).collect::<Result<_, _>>()?,
            sign_text: sign(shown.and_then(|shown| shown.sign_text.as_ref()))?,
            sign_function: sign(shown.and_then(|shown| shown.sign_function.as_ref()))?,
        })
    }

    /// The `meta_gemini_stream` payload for the interceptors, once the body has ended.
    pub fn finish(self) -> Option<StreamMeta> {
        self.shown.map(|shown| shown.meta).filter(|meta| meta.usage_metadata.is_some() || meta.model_status.is_some())
    }

    /// `initStreamState(lastValue)`, which `wrapToolStream` passes to the `meta_gemini_stream` interceptors when the body
    /// ends without a function call, in the key order of that object.
    pub fn last_value(&self, budget: &Budget) -> Result<Value, Error> {
        let empty = Shown::default();
        let shown = self.shown.as_ref().unwrap_or(&empty);
        let thoughts = self.shown_thoughts();
        let (earlier, last) = thoughts.split_at(shown.last_thought.unwrap_or(thoughts.len()));
        let text = |units: &[u16]| Text::from_units(units, budget).map(Value::Text);
        let sign = |value: &Option<J>| match value {
            Some(value) => wire::to_value(value, budget),
            None => text(&[]),
        };
        let mut fields = vec![
            ("0", Value::Text(self.content(budget)?)),
            ("__sign_text", sign(&shown.sign_text)?),
            ("__sign_function", sign(&shown.sign_function)?),
            ("__last_thought", text(last)?),
            ("__thoughts", text(earlier)?),
            ("__tool_calls", text(&js::utf16("[]")[..])?),
        ];
        let usage = shown.meta.usage_metadata.as_ref().map(|json| ("__usageMetadata", json));
        let status = shown.meta.model_status.as_ref().map(|json| ("__modelStatus", json));
        let ordered = if shown.status_first { [status, usage] } else { [usage, status] };
        for (name, json) in ordered.into_iter().flatten() { fields.push((name, Value::Text(Text::from_str(json, budget)?))); }
        let mut value = Value::Object(OwnedVec::new(budget)?);
        for (name, field) in fields { value.define(Text::from_str(name, budget)?, field, budget)?; }
        Ok(value)
    }

    /// The last value the TypeScript wrapper enqueued.
    pub fn snapshot(&self, budget: &Budget) -> Result<Text, Error> {
        let mut out = Vec::new();
        let thoughts = self.shown_thoughts();
        let last = self.shown.as_ref().and_then(|shown| shown.last_thought).filter(|_| self.stream_thoughts);
        let (closed, open) = thoughts.split_at(last.unwrap_or(thoughts.len()));
        if !closed.is_empty() {
            out.extend(js::utf16("<Thoughts>\n\n")); out.extend(closed); out.extend(js::utf16("\n\n</Thoughts>\n\n"));
        }
        if !open.is_empty() { out.extend(open); out.extend(js::utf16("\n\n")); }
        if self.extract.is_some() { out.extend(self.content(budget)?.units()); } else { out.extend(self.shown_content()); }
        Text::from_units(&out, budget)
    }

    /// `applyStreamData`: whether the event could be read. What an exception interrupts stays in the state.
    fn apply(&mut self, data: &Text, max_units: usize, budget: &Budget) -> Result<bool, BuildError> {
        if data.trim(budget)?.equals_ascii(b"[DONE]") {
            self.done = true;
            return Ok(true);
        }
        let parsed = match json::parse_text(data, budget) {
            Ok(value) => value,
            Err(Error::Syntax { .. }) => return Ok(false),
            Err(other) => return Err(other.into()),
        };
        let data = js::from_value(&parsed, budget)?;
        let state = &mut self.state;
        let chain = (|| -> Result<Option<&J>, Thrown> {
            let candidates = read(Some(&data), "candidates")?;
            let first = read_optional(candidates, "0")?;
            let content = read_optional(first, "content")?;
            read_optional(content, "parts")
        })();
        let Ok(parts) = chain else { return Ok(false) };
        if truthy(parts) {
            let list: &[J] = match parts {
                Some(J::Arr(items)) => items,
                // `for (const part of "text")` visits characters, none of which has a member.
                Some(J::Str(_)) => &[],
                _ => return Ok(false),
            };
            for part in list {
                if nullish(Some(part)) { return Ok(false); }
                let Ok(text) = read(Some(part), "text") else { return Ok(false) };
                if truthy(text) {
                    let Some(J::Str(shown)) = text else { return Err(BuildError::Unsupported("part-text-not-text")) };
                    let thought = read(Some(part), "thought").map(|value| truthy(value)).unwrap_or(false);
                    if state.content.len() + state.thoughts.len() + shown.len_units() > max_units {
                        return Err(Error::Limit("stream-output-units").into());
                    }
                    state.last_thought = thought.then_some(state.thoughts.len());
                    if thought { state.thoughts.extend(shown.units()); } else { state.content.extend(shown.units()); }
                    let signature = read(Some(part), "thoughtSignature").unwrap_or(None);
                    if truthy(signature) && self.save_signatures {
                        return Err(BuildError::Unsupported("signature-response"));
                    }
                    if truthy(signature) { state.sign_text = signature.map(|value| js::clone_j(value, budget)).transpose()?; }
                }
                let call = read(Some(part), "functionCall").unwrap_or(None);
                if truthy(call) {
                    if !self.rounds { return Err(BuildError::Unsupported("tool-round")); }
                    state.calls.push(js::json_round_trip(js::clone_j(call.expect("truthy"), budget)?));
                    let signature = read(Some(part), "thoughtSignature").unwrap_or(None);
                    if truthy(signature) {
                        if self.save_signatures { return Err(BuildError::Unsupported("signature-response")); }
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
        Ok(true)
    }

    fn enqueue(&mut self, budget: &Budget) -> Result<(), Error> {
        let sign = |value: &Option<J>| value.as_ref().map(|value| js::clone_j(value, budget)).transpose();
        let state = &self.state;
        self.shown = Some(Shown { content: state.content.len(), thoughts: state.thoughts.len(), last_thought: state.last_thought,
            meta: state.meta.clone(), status_first: state.status_first, calls: state.calls.len(),
            sign_text: sign(&state.sign_text)?, sign_function: sign(&state.sign_function)? });
        Ok(())
    }

    fn read(&mut self, chunk: &[u8], last: bool, max_output_units: usize, budget: &Budget) -> Result<bool, BuildError> {
        if self.done { return Ok(false); }
        let text = self.decoder.decode(chunk, last, budget)?;
        let mut updated = false;
        for data in self.reader.read(&text, last, budget)? {
            updated |= self.apply(&data, max_output_units, budget)?;
            if self.done { break; }
        }
        self.done |= last;
        if updated { self.enqueue(budget)?; }
        Ok(updated)
    }

    /// Consume one network chunk without copying the cumulative text until the sink is ready: whether there is a new
    /// [`Self::snapshot`].
    pub fn push(&mut self, chunk: &[u8], max_output_units: usize, budget: &Budget) -> Result<bool, BuildError> {
        self.read(chunk, false, max_output_units, budget)
    }

    /// The body ended, which completes an unfinished event: whether there is a new [`Self::snapshot`].
    pub fn end(&mut self, max_output_units: usize, budget: &Budget) -> Result<bool, BuildError> {
        self.read(&[], true, max_output_units, budget)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use risunest_ir::Limits;

    const EVENT: &[u8] = b"data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"A\"}]}}]}\n\n";

    fn budget(max_json_bytes: usize) -> Budget {
        Budget::new(Limits { max_owned_bytes: 2 * 1024 * 1024, max_json_bytes, max_text_units: 4096,
            max_values: 4096, max_depth: 16, max_work: 1024 * 1024 }, Default::default()).unwrap()
    }

    #[test]
    fn a_stream_keeps_its_text_and_is_bounded() {
        let long = budget(64 * 1024);
        let mut session = StreamSession::new(false, false);
        for _ in 0..16 { assert!(session.push(EVENT, 16, &long).unwrap()); }
        assert!(matches!(session.push(EVENT, 16, &long), Err(BuildError::Budget(Error::Limit("stream-output-units")))));
        assert_eq!(session.snapshot(&long).unwrap().as_unicode(), Some("AAAAAAAAAAAAAAAA"));

        let short = budget(4);
        let mut session = StreamSession::new(false, false);
        assert!(!session.push(b"data", 16, &short).unwrap());
        assert!(matches!(session.push(b":", 16, &short), Err(BuildError::Budget(Error::Limit("stream-line-bytes")))));
    }

    #[test]
    fn the_end_of_the_body_completes_the_last_event_once() {
        let budget = budget(64 * 1024);
        let mut session = StreamSession::new(false, false);
        let unfinished = EVENT.strip_suffix(b"\n\n").unwrap();
        assert!(!session.push(unfinished, 16, &budget).unwrap());
        assert_eq!((session.has_value(), session.snapshot(&budget).unwrap().as_unicode()), (false, Some("")));
        assert!(session.end(16, &budget).unwrap());
        assert!(!session.end(16, &budget).unwrap());
        assert_eq!(session.snapshot(&budget).unwrap().as_unicode(), Some("A"));
    }
}
