//! The event-stream reader of `requestOpenAIResponseAPI` (`getResponsesTranStream` and the display part of
//! `wrapResponsesToolStream`, `responses.ts:587-770`). A stream that ends with function calls is declined at its end,
//! when TS would run the tools; the tool loop runs those calls instead.

use super::js::{self, J};
use super::responses_response::{extract_text, function_calls, has_function_calls};
use super::BuildError;
use crate::common::event_stream::EventReader;
use crate::common::jsprop::{read_optional, stringify, to_text, truthy, Failed, Prop};
use risunest_ir::utf8::Utf8Decoder;
use risunest_ir::{json, Budget, Error, Text};

fn ends_with(text: &[u16], suffix: &[u16]) -> bool { text.ends_with(suffix) }

pub struct StreamSession {
    decoder: Utf8Decoder,
    reader: EventReader,
    text: Vec<u16>,
    reasoning: Vec<u16>,
    error: Vec<u16>,
    /// `finishReason`, and the last one that `wrapResponsesToolStream` passed on.
    finish: Option<Text>,
    passed_finish: Option<Text>,
    has_calls: bool,
    extract_json: Option<Text>,
    /// The `calls` record of `getResponsesTranStream`.
    calls: J,
}

/// `String(value)` failing: a thrown conversion is swallowed by `applyEvent`'s caller like any other exception.
fn failed(failed: Failed, budget: &Budget) -> BuildError {
    match failed {
        Failed::Decline(name) => BuildError::Unsupported(name),
        Failed::Budget(error) => BuildError::Budget(error),
        Failed::Thrown => match js::text("Cannot convert object to primitive value", budget) { Ok(text) => BuildError::Thrown(text), Err(error) => BuildError::Budget(error) },
    }
}

fn present(value: Prop<'_>) -> bool { !matches!(value, None | Some(J::Null | J::Undefined)) }

/// `JSON.parse(JSON.stringify(value))` for the values a call record holds.
fn json_copy(value: &J, budget: &Budget) -> Result<J, Error> {
    Ok(match value {
        J::Arr(items) => J::Arr(items.iter().map(|item| match item { J::Undefined => Ok(J::Null), item => json_copy(item, budget) }).collect::<Result<_, _>>()?),
        J::Obj(entries) => J::Obj(entries.iter().filter(|(_, item)| !matches!(item, J::Undefined)).map(|(key, item)| Ok((key.copy(budget)?, json_copy(item, budget)?))).collect::<Result<_, Error>>()?),
        other => js::json_round_trip(js::clone_j(other, budget)?),
    })
}

fn string_of<'a>(value: Prop<'a>) -> Result<Option<&'a Text>, BuildError> {
    match value {
        None | Some(J::Null | J::Undefined) => Ok(None),
        Some(J::Str(text)) => Ok(Some(text)),
        Some(_) => Err(BuildError::Unsupported("stream-value-not-text")),
    }
}

impl StreamSession {
    /// `extract_json` is `arg.extractJson` run through `risuChatParser`, when `arg.extractJson && (db.jsonSchemaEnabled ||
    /// arg.schema)` holds.
    pub fn new(extract_json: Option<Text>) -> Self {
        Self {
            decoder: Utf8Decoder::new(), reader: EventReader::new(), text: Vec::new(), reasoning: Vec::new(), error: Vec::new(),
            finish: None, passed_finish: None, has_calls: false, extract_json, calls: js::new_object(),
        }
    }

    /// `Object.values(JSON.parse(lastValue.__tool_calls))` after the body ended, which `wrapResponsesToolStream` runs. The
    /// end emits a snapshot, so the last one carries every call.
    pub(crate) fn last_calls(&self, budget: &Budget) -> Result<Vec<J>, Error> {
        Ok(match json_copy(&self.calls, budget)? { J::Obj(entries) => entries.into_iter().map(|(_, call)| call).collect(), _ => Vec::new() })
    }

    /// The text and the reasoning stay within what one text can hold.
    fn within_limit(&self, budget: &Budget) -> Result<(), BuildError> {
        if self.text.len() + self.reasoning.len() > budget.limits().max_text_units { return Err(Error::Limit("text-units").into()); }
        Ok(())
    }

    /// `calls[key] ??= {...}; calls[key].arguments += event.delta ?? ''` for `response.function_call_arguments.delta`.
    fn track_delta(&mut self, event: &J, budget: &Budget) -> Result<(), BuildError> {
        let field = |key: &str| read_optional(Some(event), key).unwrap_or(None);
        let raw = match (field("call_id"), field("item_id"), field("output_index")) {
            (call_id, _, _) if present(call_id) => js::clone_j(call_id.expect("present"), budget)?,
            (_, item_id, _) if present(item_id) => js::clone_j(item_id.expect("present"), budget)?,
            (_, _, index) if present(index) => J::Str(to_text(index.expect("present"), budget).map_err(|error| failed(error, budget))?),
            _ => J::Str(js::text("0", budget)?),
        };
        let key = to_text(&raw, budget).map_err(|error| failed(error, budget))?;
        let J::Obj(entries) = &mut self.calls else { return Err(BuildError::Unsupported("stream-calls")) };
        let missing = js::find(entries, &key).is_none_or(|at| matches!(entries[at].1, J::Null | J::Undefined));
        if missing {
            let call_id = match field("call_id") { value if present(value) => js::clone_j(value.expect("present"), budget)?, _ => raw };
            let mut call = js::new_object();
            js::set_str(&mut call, "type", J::Str(js::text("function_call", budget)?), budget)?;
            js::set_str(&mut call, "call_id", call_id, budget)?;
            js::set_str(&mut call, "name", J::Str(js::text("", budget)?), budget)?;
            js::set_str(&mut call, "arguments", J::Str(js::text("", budget)?), budget)?;
            js::set(&mut self.calls, key.copy(budget)?, call, budget)?;
        }
        let J::Obj(entries) = &mut self.calls else { return Err(BuildError::Unsupported("stream-calls")) };
        let at = js::find(entries, &key).expect("set above");
        let call = &mut entries[at].1;
        let delta = field("delta").filter(|value| present(Some(value)));
        if let J::Obj(fields) = &mut *call {
            if let Some((_, J::Str(arguments))) = fields.iter_mut().find(|(name, _)| name.equals_ascii(b"arguments")) {
                if let Some(delta) = delta { arguments.append(&to_text(delta, budget).map_err(|error| failed(error, budget))?)?; }
                return Ok(());
            }
        }
        let mut arguments = to_text(js::get(call, "arguments").unwrap_or(&J::Undefined), budget).map_err(|error| failed(error, budget))?;
        if let Some(delta) = delta { arguments.append(&to_text(delta, budget).map_err(|error| failed(error, budget))?)?; }
        if !matches!(call, J::Obj(_)) { return Err(BuildError::Unsupported("stream-calls")); }
        js::set_str(call, "arguments", J::Str(arguments), budget)?;
        Ok(())
    }

    /// `response.output_item.done` for a `function_call` item.
    fn track_done(&mut self, item: &J, budget: &Budget) -> Result<(), BuildError> {
        let field = |key: &str| read_optional(Some(item), key).unwrap_or(None).map(|value| js::clone_j(value, budget)).transpose();
        if truthy(read_optional(Some(item), "id").unwrap_or(None)) {
            let id = to_text(js::get(item, "id").expect("truthy"), budget).map_err(|error| failed(error, budget))?;
            js::delete_text(&mut self.calls, &id);
        }
        let call_id = field("call_id")?.unwrap_or(J::Undefined);
        let key = to_text(&call_id, budget).map_err(|error| failed(error, budget))?;
        let arguments = match field("arguments")? { Some(value) if !matches!(value, J::Null | J::Undefined) => value, _ => J::Str(js::text("", budget)?) };
        let mut call = js::new_object();
        js::set_str(&mut call, "type", J::Str(js::text("function_call", budget)?), budget)?;
        js::set_str(&mut call, "call_id", call_id, budget)?;
        js::set_str(&mut call, "name", field("name")?.unwrap_or(J::Undefined), budget)?;
        js::set_str(&mut call, "arguments", arguments, budget)?;
        js::set_str(&mut call, "status", field("status")?.unwrap_or(J::Undefined), budget)?;
        js::set(&mut self.calls, key, call, budget)?;
        Ok(())
    }

    fn append_reasoning(&mut self, incoming: Prop<'_>) -> Result<(), BuildError> {
        if !truthy(incoming) { return Ok(()); }
        let Some(J::Str(incoming)) = incoming else { return Err(BuildError::Unsupported("stream-value-not-text")) };
        let incoming = js::units(incoming);
        if ends_with(&self.reasoning, &incoming) { return Ok(()); }
        if !self.reasoning.is_empty() { self.reasoning.extend(js::utf16("\n\n")); }
        self.reasoning.extend(incoming);
        Ok(())
    }

    /// `applyEvent`; an exception inside it is swallowed by the caller, with the changes made before it kept.
    fn apply_event(&mut self, event: &J, budget: &Budget) -> Result<(), BuildError> {
        let kind = match read_optional(Some(event), "type").unwrap_or(None) { Some(J::Str(text)) => js::units(text), _ => return Ok(()) };
        let is = |name: &str| kind == js::utf16(name);
        let prop = |key: &str| read_optional(Some(event), key).unwrap_or(None);
        if is("response.output_text.delta") || is("response.refusal.delta") {
            if let Some(delta) = string_of(prop("delta"))? { self.text.extend(js::units(delta)); }
        } else if is("response.output_text.done") && truthy(prop("text")) {
            let Some(J::Str(done)) = prop("text") else { return Err(BuildError::Unsupported("stream-value-not-text")) };
            let done = js::units(done);
            if !ends_with(&self.text, &done) { self.text = done; }
        } else if is("response.reasoning_summary_text.delta") || is("response.reasoning_text.delta") || is("response.reasoning.delta") {
            self.append_reasoning(prop("delta"))?;
        } else if (is("response.reasoning_summary_text.done") || is("response.reasoning_text.done")) && truthy(prop("text")) {
            let Some(J::Str(done)) = prop("text") else { return Err(BuildError::Unsupported("stream-value-not-text")) };
            let done = js::units(done);
            if !ends_with(&self.reasoning, &done) { self.reasoning = done; }
        } else if is("response.function_call_arguments.delta")
            || is("response.output_item.done") && matches!(prop("item"), Some(item) if matches!(read_optional(Some(item), "type").unwrap_or(None), Some(J::Str(kind)) if kind.equals_ascii(b"function_call")))
        {
            self.has_calls = true;
            if is("response.function_call_arguments.delta") { self.track_delta(event, budget)?; } else if let Some(item) = prop("item") { self.track_done(item, budget)?; }
        } else if is("response.failed") || is("response.error") || is("error") {
            let shown = match prop("error") { Some(value) if !matches!(value, J::Null | J::Undefined) => value, _ => event };
            self.error = js::units(&stringify(shown, budget)?);
        } else if is("response.incomplete") {
            let details = read_optional(prop("response"), "incomplete_details").unwrap_or(None);
            self.finish = match read_optional(details, "reason").unwrap_or(None) {
                Some(J::Str(reason)) if reason.len_units() != 0 => Some(reason.copy(budget)?),
                _ => None,
            };
        } else if is("response.completed") {
            let response = prop("response");
            let final_text = extract_text(response, self.extract_json.as_ref(), budget)?;
            if final_text.len_units() != 0 {
                self.text = js::units(&final_text);
                if js::starts_with(&final_text, "<Thoughts>") { self.reasoning.clear(); }
            }
            if has_function_calls(response)? { self.has_calls = true; }
            for call in function_calls(response, budget)? {
                let key = to_text(js::get(&call, "call_id").unwrap_or(&J::Undefined), budget).map_err(|error| failed(error, budget))?;
                js::set(&mut self.calls, key, call, budget)?;
            }
        }
        Ok(())
    }

    /// `emit`: the snapshot for the current state, which TS enqueues after every data event.
    pub fn snapshot(&self, budget: &Budget) -> Result<Text, BuildError> {
        budget.work(self.text.len() + self.reasoning.len())?;
        let mut result = self.text.clone();
        if !self.reasoning.is_empty() {
            let mut shown = js::utf16("<Thoughts>\n\n");
            shown.extend(&self.reasoning);
            shown.extend(js::utf16("\n\n</Thoughts>\n"));
            shown.extend(&result);
            result = shown;
        }
        if let Some(format) = &self.extract_json {
            result = js::units(&crate::common::schema::extract_json(&js::from_units(&result, budget)?, format, budget)?);
        }
        let shown = if self.error.is_empty() { result } else { self.error.clone() };
        Ok(js::from_units(&shown, budget)?)
    }

    /// The last `__finish_reason` the caller was sent. An answer that asks for tools has none.
    pub fn finish_reason(&self) -> Option<&Text> { self.passed_finish.as_ref() }

    /// Applies the events that the chunk completes, with the snapshot after each one when `every_event` collects them.
    /// Whether there was an event.
    fn read(&mut self, chunk: &[u8], last: bool, mut every_event: Option<&mut Vec<Text>>, budget: &Budget) -> Result<bool, BuildError> {
        let decoded = self.decoder.decode(chunk, last, budget)?;
        let events = self.reader.read(&decoded, last, budget)?;
        let emitted = !events.is_empty();
        for data in events {
            if !data.equals_ascii(b"[DONE]") {
                match json::parse_text(&data, budget) {
                    Ok(parsed) => {
                        let event = js::from_value(&parsed, budget)?;
                        match self.apply_event(&event, budget) {
                            Ok(()) | Err(BuildError::Thrown(_)) => {}
                            Err(other) => return Err(other),
                        }
                        self.within_limit(budget)?;
                    }
                    Err(Error::Syntax { .. }) => {}
                    Err(other) => return Err(other.into()),
                }
            }
            if let (Some(reason), true) = (&self.finish, matches!(&self.calls, J::Obj(calls) if calls.is_empty())) {
                self.passed_finish = Some(reason.copy(budget)?);
            }
            if let Some(snapshots) = every_event.as_deref_mut() { snapshots.push(self.snapshot(budget)?); }
        }
        Ok(emitted)
    }

    /// One chunk of the body; the snapshots TS enqueues for it.
    pub fn feed(&mut self, chunk: &[u8], budget: &Budget) -> Result<Vec<Text>, BuildError> {
        let mut snapshots = Vec::new();
        self.read(chunk, false, Some(&mut snapshots), budget)?;
        Ok(snapshots)
    }

    /// Reads one chunk without building the text, for callers pacing live output: whether TS enqueues something for it,
    /// of which [`Self::snapshot`] is the latest.
    pub fn push(&mut self, chunk: &[u8], budget: &Budget) -> Result<bool, BuildError> { self.read(chunk, false, None, budget) }

    /// At EOF, flush any remaining data event or emit the current state again.
    /// A stream whose last snapshot carried function calls ends with a decline, since TS runs the tools then.
    pub fn finish(&mut self, budget: &Budget) -> Result<StreamEnd, BuildError> {
        self.finish_stream(true, budget)
    }

    /// The final cumulative snapshot, without materializing interim trailing events.
    pub fn finish_latest(&mut self, budget: &Budget) -> Result<StreamEnd, BuildError> {
        self.finish_stream(false, budget)
    }

    fn finish_stream(&mut self, every_event: bool, budget: &Budget) -> Result<StreamEnd, BuildError> {
        let mut snapshots = Vec::new();
        let final_event = self.read(&[], true, every_event.then_some(&mut snapshots), budget)?;
        if snapshots.is_empty() { snapshots.push(self.snapshot(budget)?); }
        Ok(StreamEnd { snapshots, final_event, decline: self.has_calls.then_some("tool-round") })
    }
}

/// What the end of the body gives.
#[derive(Debug)]
pub struct StreamEnd {
    pub snapshots: Vec<Text>,
    /// Whether EOF consumed a data event, even if its text matched the last snapshot.
    pub final_event: bool,
    /// Set when the stream asks for tools, which the native path leaves to the TS one.
    pub decline: Option<&'static str>,
}
