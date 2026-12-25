//! The SSE decoder of `getTranStream` and the display projection of `wrapToolStream` (`openAI/requests.ts`).
//!
//! Every value TS enqueues is cumulative. [`StreamSession`] keeps the state the events have built and what of it was
//! enqueued last, so a value is built only when the caller asks for it.

use super::js::{self, J};
use super::response::{nullish, read, read_optional, remove_think_open, split_think, thoughts_block, to_text, Failed, ToolCallEntry, AssistantMessage};
use super::schema::extract_json;
use super::BuildError;
use crate::common::event_stream::EventReader;
use risunest_ir::provider::LlmFlag;
use risunest_ir::{json, text::is_whitespace, Budget, Error, OwnedVec, Text, Utf8Decoder};

/// What the decoder reads from the request.
#[derive(Debug)]
pub struct StreamContext {
    /// `modelInfo.flags`.
    pub flags: Vec<LlmFlag>,
    /// `arg.multiGen`.
    pub multi_gen: bool,
    /// `arg.extractJson` after `risuChatParser`, when `arg.extractJson && (db.jsonSchemaEnabled || arg.schema)`.
    pub extract_json: Option<Text>,
}

impl StreamContext {
    pub(crate) fn copy(&self, budget: &Budget) -> Result<Self, Error> {
        Ok(Self { flags: self.flags.clone(), multi_gen: self.multi_gen, extract_json: self.extract_json.as_ref().map(|text| text.copy(budget)).transpose()? })
    }
}

/// One tool call accumulated from `delta.tool_calls`. `id` and `name` hold the JSON value a delta carried (`null` until
/// one does), which can be any truthy JSON value.
#[derive(Debug)]
struct ToolAcc { id: J, name: J, arguments: OwnedVec<u16> }

#[derive(Debug)]
struct State {
    /// The texts of `readed` by output index.
    readed: Vec<(Text, OwnedVec<u16>)>,
    tools: Vec<(Text, ToolAcc)>,
    reasoning: OwnedVec<u16>,
    /// `reasoningFromStructured`.
    structured: bool,
    /// `readed.__finish_reason`.
    finish: Option<Text>,
}

/// One change an event made, with what it replaced.
#[derive(Debug)]
enum Change {
    Entry(usize),
    Text { at: usize, length: usize },
    Finish(Option<Text>),
    Reasoning { length: usize, structured: bool },
    Tool(usize),
    ToolId(usize, J),
    ToolName(usize, J),
    Arguments { at: usize, length: usize },
}

impl State {
    fn new(budget: &Budget) -> Result<Self, Error> {
        Ok(Self { readed: Vec::new(), tools: Vec::new(), reasoning: OwnedVec::new(budget)?, structured: false, finish: None })
    }

    fn undo(&mut self, change: Change) {
        match change {
            Change::Entry(at) => { self.readed.remove(at); }
            Change::Text { at, length } => self.readed[at].1.truncate(length),
            Change::Finish(finish) => self.finish = finish,
            Change::Reasoning { length, structured } => { self.reasoning.truncate(length); self.structured = structured; }
            Change::Tool(at) => { self.tools.remove(at); }
            Change::ToolId(at, id) => self.tools[at].1.id = id,
            Change::ToolName(at, name) => self.tools[at].1.name = name,
            Change::Arguments { at, length } => self.tools[at].1.arguments.truncate(length),
        }
    }

    /// `readed["0"]`, the displayed text.
    fn displayed(&self) -> Option<&[u16]> { self.readed.iter().find(|(name, _)| name.equals_ascii(b"0")).map(|(_, text)| text.as_slice()) }
}

/// `appendStreamingFragment(current, incoming)` for an `incoming` value that is already known truthy. An incoming text
/// that starts with the current one replaces it, which adds what follows.
fn append_fragment(current: &mut OwnedVec<u16>, incoming: &J, budget: &Budget) -> Result<(), Failed> {
    let held = current.as_slice();
    let incoming = match incoming {
        J::Str(text) => {
            let mut incoming = js::units(text);
            if incoming.len() > held.len() && incoming.starts_with(held) { incoming.drain(..held.len()); }
            incoming
        }
        J::Arr(items) if items.len() > held.len() => return Err(Failed::Thrown),
        other => js::units(&to_text(other, budget)?),
    };
    if held.len() + incoming.len() > budget.limits().max_text_units { return Err(Error::Limit("text-units").into()); }
    Ok(current.extend(&incoming)?)
}

/// Where a new `key` goes in an object kept in JavaScript key order.
fn key_position<'a>(names: impl ExactSizeIterator<Item = &'a Text>, key: &Text) -> usize {
    let count = names.len();
    let Some(index) = js::array_index(key) else { return count };
    names.enumerate().find(|(_, name)| js::array_index(name).is_none_or(|old| old > index)).map_or(count, |(at, _)| at)
}

/// How much of the growing texts the value enqueued last has.
#[derive(Debug, Clone, Copy)]
struct Shown { text: Option<usize>, reasoning: usize, structured: bool }

/// `getTranStream`.
#[derive(Debug)]
struct SseDecoder {
    context: StreamContext,
    reader: EventReader,
    state: State,
    /// What the events after the value enqueued last changed, newest last. An event that throws keeps the changes it made,
    /// which only the next value shows.
    changes: Vec<Change>,
    /// The value enqueued last.
    shown: Option<Shown>,
    done: bool,
}

impl SseDecoder {
    fn new(context: StreamContext, budget: &Budget) -> Result<Self, Error> {
        Ok(Self { context, reader: EventReader::new(), state: State::new(budget)?, changes: Vec::new(), shown: None, done: false })
    }

    /// `processEvents(control, text, last)`: whether TS enqueues a value, one for all the events of the text.
    fn read(&mut self, text: &Text, last: bool, budget: &Budget) -> Result<bool, BuildError> {
        let mut updated = false;
        let mut events = self.reader.read(text, last, budget)?.into_iter();
        let result = loop {
            let Some(data) = events.next() else { break Ok(()) };
            if data.units().find(|&unit| !is_whitespace(unit)) == Some(0x5b) && data.trim(budget)?.equals_ascii(b"[DONE]") {
                self.done = true;
                updated = true;
                break Ok(());
            }
            match self.apply(&data, budget) {
                Ok(()) => updated = true,
                Err(Failed::Thrown) => {}
                Err(Failed::Decline(name)) => break Err(BuildError::Unsupported(name)),
                Err(Failed::Budget(error)) => break Err(error.into()),
            }
        };
        if updated {
            self.changes.clear();
            self.shown = Some(Shown { text: self.state.displayed().map(<[u16]>::len), reasoning: self.state.reasoning.as_slice().len(),
                structured: self.state.structured });
        }
        result.map(|()| updated)
    }

    /// `applyStreamData(data)` for data other than `[DONE]`.
    fn apply(&mut self, data: &Text, budget: &Budget) -> Result<(), Failed> {
        let parsed = match json::parse_text(data, budget) {
            Ok(value) => js::from_value(&value, budget)?,
            Err(Error::Syntax { .. }) => return Err(Failed::Thrown),
            Err(other) => return Err(other.into()),
        };
        let choices = read(Some(&parsed), "choices")?;
        let list: &[J] = match choices {
            Some(J::Arr(items)) => items,
            // The characters of a string have none of the fields.
            Some(J::Str(_)) => &[],
            _ => return Err(Failed::Thrown),
        };
        for choice in list {
            let choice = Some(choice);
            let delta = read(choice, "delta")?;
            let content = read_optional(delta, "content")?;
            let chunk = if nullish(content) { read(choice, "text")? } else { content };
            if let Some(chunk) = chunk.filter(|chunk| js::truthy(chunk)) { self.add_text(choice, chunk, budget)?; }
            // Only the first of several answers is shown.
            if let Some(J::Str(reason)) = read(choice, "finish_reason")?.filter(|reason| js::truthy(reason)) {
                if !self.context.multi_gen || matches!(read(choice, "index")?, Some(J::Num(index)) if *index == 0.0) {
                    let reason = reason.copy(budget)?;
                    self.changes.push(Change::Finish(self.state.finish.replace(reason)));
                }
            }
            if let Some(calls) = read_optional(delta, "tool_calls")?.filter(|calls| js::truthy(calls)) {
                // A string is iterated by character: each character reads `index`, `id` and `function` as `undefined`.
                let character = J::Str(js::text("", budget)?);
                let items: &[J] = match calls {
                    J::Arr(items) => items,
                    J::Str(_) => std::slice::from_ref(&character),
                    _ => return Err(Failed::Thrown),
                };
                for call in items { self.add_tool_delta(call, budget)?; }
            }
            let primary = read_optional(delta, "reasoning_content")?;
            let reasoning = if nullish(primary) { read_optional(delta, "reasoning")? } else { primary };
            if let Some(reasoning) = reasoning.filter(|reasoning| js::truthy(reasoning)) {
                self.changes.push(Change::Reasoning { length: self.state.reasoning.as_slice().len(), structured: self.state.structured });
                self.state.structured = true;
                append_fragment(&mut self.state.reasoning, reasoning, budget)?;
            }
        }
        Ok(())
    }

    fn add_text(&mut self, choice: Option<&J>, chunk: &J, budget: &Budget) -> Result<(), Failed> {
        let key = if self.context.multi_gen {
            let index = read(choice, "index")?;
            if nullish(index) { return Err(Failed::Thrown); }
            let key = to_text(index.expect("present"), budget)?;
            if js::reserved_object_key(&key) { return Err(Failed::Decline("stream-inherited-key")); }
            key
        } else { js::text("0", budget)? };
        let readed = &mut self.state.readed;
        let at = match readed.iter().position(|(name, _)| name.equals(&key)) {
            Some(at) => at,
            None => {
                let at = key_position(readed.iter().map(|(name, _)| name), &key);
                readed.insert(at, (key, OwnedVec::new(budget)?));
                self.changes.push(Change::Entry(at));
                at
            }
        };
        let text = &mut readed[at].1;
        self.changes.push(Change::Text { at, length: text.as_slice().len() });
        append_fragment(text, chunk, budget)
    }

    fn add_tool_delta(&mut self, call: &J, budget: &Budget) -> Result<(), Failed> {
        let index = read(Some(call), "index")?;
        let key = match index { None | Some(J::Null) => js::text("0", budget)?, Some(other) => to_text(other, budget)? };
        if js::reserved_object_key(&key) { return Err(Failed::Decline("stream-inherited-key")); }
        let stored = |value: &J| Ok::<_, Error>(js::json_round_trip(js::clone_j(value, budget)?));
        let id = read(Some(call), "id")?.filter(|id| js::truthy(id));
        let tools = &mut self.state.tools;
        let at = match tools.iter().position(|(name, _)| name.equals(&key)) {
            Some(at) => at,
            None => {
                let at = key_position(tools.iter().map(|(name, _)| name), &key);
                tools.insert(at, (key, ToolAcc { id: J::Null, name: J::Null, arguments: OwnedVec::new(budget)? }));
                self.changes.push(Change::Tool(at));
                at
            }
        };
        let tool = &mut tools[at].1;
        if let Some(id) = id { self.changes.push(Change::ToolId(at, std::mem::replace(&mut tool.id, stored(id)?))); }
        let function = read_optional(Some(call), "function")?;
        if let Some(name) = read_optional(function, "name")?.filter(|name| js::truthy(name)) {
            self.changes.push(Change::ToolName(at, std::mem::replace(&mut tool.name, stored(name)?)));
        }
        if let Some(arguments) = read_optional(function, "arguments")?.filter(|arguments| js::truthy(arguments)) {
            self.changes.push(Change::Arguments { at, length: tool.arguments.as_slice().len() });
            append_fragment(&mut tool.arguments, arguments, budget)?;
        }
        Ok(())
    }

    /// The state as of the value enqueued last.
    fn last_value(&mut self) -> &State {
        while let Some(change) = self.changes.pop() { self.state.undo(change); }
        &self.state
    }

    /// `emit`: the displayed text of the value enqueued last, empty before one.
    fn display(&self, budget: &Budget) -> Result<Text, BuildError> {
        let Some(shown) = self.shown else { return Ok(js::text("", budget)?) };
        let answer = self.state.displayed().zip(shown.text).map_or(&[][..], |(text, length)| &text[..length]);
        let mut answer = js::from_units(answer, budget)?;
        let mut reasoning = js::from_units(&self.state.reasoning.as_slice()[..shown.reasoning], budget)?;
        if self.context.flags.contains(&LlmFlag::DeepSeekThinkingOutput) && !shown.structured {
            if let Some((split, rest)) = split_think(&answer, budget)? {
                answer = rest;
                reasoning = remove_think_open(&split, budget)?;
            }
        }
        if let Some(format) = &self.context.extract_json { return extract_json(&answer, format, budget); }
        if reasoning.len_units() == 0 { return Ok(answer); }
        Ok(thoughts_block(&reasoning, &answer, budget)?)
    }
}

/// The tool round a finished stream asks for (`wrapToolStream`).
#[derive(Debug)]
pub struct StreamToolRound {
    /// The text shown so far (`value['0']`), which the follow-up prefixes.
    pub content: Text,
    /// The assistant message pushed onto `messages`.
    pub assistant: AssistantMessage,
    /// The calls TS runs: those with a name and non-empty arguments.
    pub calls: Vec<ToolCallEntry>,
}

#[derive(Debug)]
pub enum StreamEnd {
    /// `controller.close()`.
    Complete,
    ToolRound(StreamToolRound),
}

/// Options `wrapToolStream` reads from the database.
#[derive(Debug, Clone, Copy)]
pub struct SessionOptions {
    /// `db.simplifiedToolUse`.
    pub simplified_tool_use: bool,
    /// `db.deepseekThinkingType === 'enabled'`.
    pub deepseek_thinking_enabled: bool,
}

/// The stream the caller reads: decoder output projected to `{"0": prefix + text}` and the tool-round bookkeeping of
/// `wrapToolStream`.
pub struct StreamSession {
    bytes: Utf8Decoder,
    decoder: SseDecoder,
    options: SessionOptions,
    prefix: Text,
    /// The reason of an earlier response of the tool loop.
    finish: Option<Text>,
}

/// `extractThoughts(text)`: removes every `<Thoughts>...</Thoughts>` block and joins the reasoning with a newline.
fn extract_thoughts(content: &Text, budget: &Budget) -> Result<(Text, Text), Error> {
    let all = js::units(content);
    let open = js::utf16("<Thoughts>");
    let close = js::utf16("</Thoughts>");
    let mut kept: Vec<u16> = Vec::new();
    let mut reasoning: Vec<u16> = Vec::new();
    let mut at = 0;
    while at < all.len() {
        if all[at..].starts_with(&open) {
            let mut start = at + open.len();
            if all.get(start) == Some(&10) { start += 1; }
            let mut found = None;
            for end in start..=all.len() {
                if all[end..].starts_with(&close) { found = Some((end, end + close.len())); break; }
                if all.get(end) == Some(&10) && all[end + 1..].starts_with(&close) { found = Some((end, end + 1 + close.len())); break; }
            }
            if let Some((capture_end, mut after)) = found {
                if !reasoning.is_empty() { reasoning.push(10); }
                reasoning.extend_from_slice(&all[start..capture_end]);
                while all.get(after) == Some(&10) { after += 1; }
                at = after;
                continue;
            }
        }
        kept.push(all[at]);
        at += 1;
    }
    Ok((js::from_units(&kept, budget)?, js::from_units(&reasoning, budget)?))
}

impl StreamSession {
    pub fn new(context: StreamContext, options: SessionOptions, budget: &Budget) -> Result<Self, Error> {
        Ok(Self { bytes: Utf8Decoder::new(), decoder: SseDecoder::new(context, budget)?, options, prefix: js::text("", budget)?, finish: None })
    }

    /// One transport chunk. The result is the `{"0": text}` to enqueue for the caller, if any.
    pub fn feed(&mut self, chunk: &[u8], budget: &Budget) -> Result<Option<Text>, BuildError> {
        if self.push(chunk, budget)? { self.snapshot(budget).map(Some) } else { Ok(None) }
    }

    /// Reads one transport chunk without building the text: whether it enqueues one for the caller.
    pub fn push(&mut self, chunk: &[u8], budget: &Budget) -> Result<bool, BuildError> { self.read(chunk, false, budget) }

    /// The body ended, which completes an unfinished event: whether that enqueues one more text. [`Self::finish`] follows.
    pub fn end(&mut self, budget: &Budget) -> Result<bool, BuildError> { self.read(&[], true, budget) }

    fn read(&mut self, chunk: &[u8], last: bool, budget: &Budget) -> Result<bool, BuildError> {
        if self.decoder.done { return Ok(false); }
        let text = self.bytes.decode(chunk, last, budget)?;
        self.decoder.read(&text, last, budget)
    }

    /// The text enqueued last.
    pub fn snapshot(&self, budget: &Budget) -> Result<Text, BuildError> {
        if self.decoder.shown.is_none() { return Ok(self.prefix.copy(budget)?); }
        let content = self.decoder.display(budget)?;
        if self.prefix.len_units() == 0 { return Ok(content); }
        Ok(js::join(&[&self.prefix, &content], "\n\n", budget)?)
    }

    /// The last `__finish_reason` the caller was sent, once [`Self::finish`] has run. A response without one leaves that of
    /// the response before it.
    pub fn finish_reason(&self) -> Option<&Text> { self.decoder.state.finish.as_ref().or(self.finish.as_ref()) }

    /// The reader reached its end: either the stream closes or a tool round follows.
    pub fn finish(&mut self, budget: &Budget) -> Result<StreamEnd, BuildError> {
        let flags = &self.decoder.context.flags;
        let pass_reasoning = flags.contains(&LlmFlag::DeepSeekThinkingInput)
            || (flags.contains(&LlmFlag::DeepSeekThinkingToggle) && self.options.deepseek_thinking_enabled);
        if self.decoder.last_value().tools.is_empty() { return Ok(StreamEnd::Complete); }
        let content = self.decoder.display(budget)?;
        let tools = &self.decoder.state.tools;
        let (assistant_content, reasoning) = if pass_reasoning {
            let (kept, reasoning) = extract_thoughts(&content, budget)?;
            (kept, Some(reasoning))
        } else { (content.copy(budget)?, None) };
        let mut message = js::new_object();
        js::set_str(&mut message, "role", js::str_value("assistant", budget)?, budget)?;
        let shown = if self.options.simplified_tool_use { js::text("", budget)? } else { assistant_content };
        js::set_str(&mut message, "content", J::Str(shown), budget)?;
        let mut entries = Vec::new();
        let mut calls = Vec::new();
        for (_, call) in tools {
            let arguments = js::from_units(call.arguments.as_slice(), budget)?;
            let mut function = js::new_object();
            js::set_str(&mut function, "name", js::clone_j(&call.name, budget)?, budget)?;
            js::set_str(&mut function, "arguments", J::Str(arguments.copy(budget)?), budget)?;
            let mut entry = js::new_object();
            js::set_str(&mut entry, "id", js::clone_j(&call.id, budget)?, budget)?;
            js::set_str(&mut entry, "type", js::str_value("function", budget)?, budget)?;
            js::set_str(&mut entry, "function", function, budget)?;
            entries.push(entry);
            if !js::truthy(&call.name) || arguments.len_units() == 0 { continue; }
            calls.push(ToolCallEntry { id: js::clone_j(&call.id, budget)?, name: js::clone_j(&call.name, budget)?, arguments });
        }
        js::set_str(&mut message, "tool_calls", J::Arr(entries), budget)?;
        if let Some(reasoning) = reasoning.filter(|reasoning| reasoning.len_units() != 0) {
            js::set_str(&mut message, "reasoning_content", J::Str(reasoning), budget)?;
        }
        Ok(StreamEnd::ToolRound(StreamToolRound { content, assistant: AssistantMessage(message), calls }))
    }

    /// A fresh decoder for the follow-up response and the `{"0": prefix}` value TS enqueues before reading it.
    /// `call_codes` are the encoded tool calls of `rememberToolUsage`, in call order.
    pub fn continue_after_tools(&mut self, round: &StreamToolRound, call_codes: &[Text], budget: &Budget) -> Result<Text, Error> {
        let context = self.decoder.context.copy(budget)?;
        let answered = std::mem::replace(&mut self.decoder, SseDecoder::new(context, budget)?);
        if let Some(reason) = answered.state.finish { self.finish = Some(reason); }
        self.bytes = Utf8Decoder::new();
        let mut addition = js::text("", budget)?;
        if round.content.len_units() != 0 && !self.options.simplified_tool_use {
            addition.append(&round.content)?;
            addition.append(&js::text("\n\n", budget)?)?;
        }
        let codes: Vec<&Text> = call_codes.iter().collect();
        addition.append(&js::join(&codes, "\n\n", budget)?)?;
        self.prefix = js::concat(&self.prefix, &addition, budget)?;
        self.prefix.copy(budget)
    }
}

/// What the first response of a streaming request decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamStart {
    /// A 200 response whose content type contains `text/event-stream`.
    Accept,
    /// Any other response: the request fails with the body text.
    Reject,
}

/// `da.status !== 200` and `da.headers.get('Content-Type').includes('text/event-stream')`. A response without a
/// content type throws in TS.
pub fn stream_start(status: u16, content_type: Option<&Text>, budget: &Budget) -> Result<StreamStart, BuildError> {
    if status != 200 { return Ok(StreamStart::Reject); }
    let Some(content_type) = content_type else {
        return Err(BuildError::Thrown(js::text("Cannot read properties of null (reading 'includes')", budget)?));
    };
    let wanted = js::utf16("text/event-stream");
    Ok(if js::find_units(&js::units(content_type), &wanted, 0).is_some() { StreamStart::Accept } else { StreamStart::Reject })
}
