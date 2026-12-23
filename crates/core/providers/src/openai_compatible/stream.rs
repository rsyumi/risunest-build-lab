//! The SSE decoder of `getTranStream` and the display projection of `wrapToolStream`
//! (`requests.ts:961-1307`).
//!
//! TS re-decodes the whole received buffer on every chunk and rebuilds its state from scratch, so each emitted value
//! is a cumulative snapshot and a failing line is dropped silently. [`SseDecoder`] keeps the state of the complete
//! lines, adds the unfinished last line to it and takes that back when the next chunk arrives, which yields the same
//! snapshots without re-reading old lines. A snapshot is built only when the caller asks for it.

use super::js::{self, J};
use super::response::{nullish, read, read_optional, remove_think_open, split_think, thoughts_block, to_text, truthy, Failed, ToolCallEntry, AssistantMessage};
use super::schema::extract_json;
use super::BuildError;
use risunest_ir::provider::LlmFlag;
use risunest_ir::{json, Budget, Error, OwnedVec, Text};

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
pub struct StreamToolCall {
    pub(crate) id: J,
    pub(crate) name: J,
    pub arguments: Text,
}

/// One value `getTranStream` enqueues: the texts by output index (`"0"` is the displayed text) and the tool calls.
#[derive(Debug)]
pub struct StreamValue {
    pub texts: Vec<(Text, Text)>,
    pub tool_calls: Vec<StreamToolCall>,
    /// Whether `__tool_calls` was present, which can be true with an empty list.
    pub has_tool_calls: bool,
    /// With `extractJson` set, `__tool_calls` went through `extractJSON` and `wrapToolStream` parses the result: this is
    /// the text `JSON.parse` receives when it is not empty (and therefore throws).
    pub unparsable_tool_calls: Option<Text>,
}

#[derive(Debug)]
struct ToolAcc { id: J, name: J, arguments: OwnedVec<u16> }

#[derive(Debug)]
struct State {
    readed: Vec<(Text, OwnedVec<u16>)>,
    tools: Option<Vec<(Text, ToolAcc)>>,
    reasoning: OwnedVec<u16>,
}

/// One change a line made, with what it replaced.
#[derive(Debug)]
enum Change {
    Entry(usize),
    Text { at: usize, length: usize },
    Reasoning { length: usize },
    Tools,
    Tool(usize),
    ToolId(usize, J),
    ToolName(usize, J),
    Arguments { at: usize, length: usize },
}

impl State {
    fn new(budget: &Budget) -> Result<Self, Error> { Ok(Self { readed: Vec::new(), tools: None, reasoning: OwnedVec::new(budget)? }) }

    fn tool(&mut self, at: usize) -> &mut ToolAcc { &mut self.tools.as_mut().expect("tools")[at].1 }

    fn undo(&mut self, change: Change) {
        match change {
            Change::Entry(at) => { self.readed.remove(at); }
            Change::Text { at, length } => self.readed[at].1.truncate(length),
            Change::Reasoning { length } => self.reasoning.truncate(length),
            Change::Tools => self.tools = None,
            Change::Tool(at) => { self.tools.as_mut().expect("tools").remove(at); }
            Change::ToolId(at, id) => self.tool(at).id = id,
            Change::ToolName(at, name) => self.tool(at).name = name,
            Change::Arguments { at, length } => self.tool(at).arguments.truncate(length),
        }
    }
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

#[derive(Debug)]
pub struct SseDecoder {
    context: StreamContext,
    /// The received bytes from the unfinished line on, and how many came before them.
    buffer: Vec<u8>,
    dropped: usize,
    /// The part of `buffer` known to have no line end.
    scanned: usize,
    state: State,
    /// What the unfinished line changed, newest last.
    preview: Vec<Change>,
    structured: bool,
    // A provisional final line and its later newline describe the same empty fragment.
    empty_text_at: Option<usize>,
    done: bool,
    /// The last enqueued value, when a later chunk enqueued nothing and took back what it was made of.
    held: Option<StreamValue>,
}

impl SseDecoder {
    pub fn new(context: StreamContext, budget: &Budget) -> Result<Self, Error> {
        Ok(Self { context, buffer: Vec::new(), dropped: 0, scanned: 0, state: State::new(budget)?, preview: Vec::new(), structured: false,
            empty_text_at: None, done: false, held: None })
    }

    /// `transform(chunk, control)`: whether TS enqueues a value for this chunk, which [`Self::value`] builds. It does not
    /// when the chunk threw.
    pub fn push(&mut self, chunk: &[u8], budget: &Budget) -> Result<bool, BuildError> {
        budget.work(chunk.len())?;
        if self.done { return Ok(true); }
        self.buffer.extend_from_slice(chunk);
        if self.splits_thoughts() && self.preview.iter().any(|change| matches!(change, Change::Entry(_))) {
            self.held = match self.value(budget) { Ok(value) => Some(value), Err(Failed::Thrown) => None, Err(other) => return Err(other.into()) };
        }
        self.take_back(0);
        let enqueued = self.read_lines(budget)?;
        if enqueued { self.held = None; }
        Ok(enqueued)
    }

    fn read_lines(&mut self, budget: &Budget) -> Result<bool, BuildError> {
        let mut buffer = std::mem::take(&mut self.buffer);
        let mut start = 0;
        // Complete lines change the state for good.
        while let Some(at) = buffer[self.scanned..].iter().position(|&byte| byte == 10) {
            let end = self.scanned + at;
            let line = String::from_utf8_lossy(&buffer[start..end]);
            self.done = self.line(&line, self.dropped + start, budget)?;
            self.preview.clear();
            if self.done { return Ok(true); }
            start = end + 1;
            self.scanned = start;
        }
        buffer.drain(..start);
        self.dropped += start;
        self.scanned = buffer.len();
        if buffer.len() > budget.limits().max_json_bytes { return Err(Error::Limit("stream-line-bytes").into()); }
        // The unfinished last line is taken back when TS re-reads it on the next chunk. It cannot be an object before it
        // closes, and nothing else changes the state.
        let closed = buffer.iter().rev().find(|byte| !matches!(byte, b' ' | b'\t' | b'\r')) == Some(&b'}');
        if closed && buffer.starts_with(b"data: ") { self.line(&String::from_utf8_lossy(&buffer), self.dropped, budget)?; }
        self.buffer = buffer;
        Ok(self.enqueues())
    }

    /// Reads the line that starts at `offset` of the stream. Whether it ends the stream.
    fn line(&mut self, line: &str, offset: usize, budget: &Budget) -> Result<bool, BuildError> {
        let Some(raw) = line.strip_prefix("data: ") else { return Ok(false) };
        budget.work(raw.len())?;
        if raw == "[DONE]" { return Ok(self.enqueues()); }
        match self.apply(raw, offset, budget) {
            Ok(()) | Err(Failed::Thrown) => Ok(false),
            Err(Failed::Decline(name)) => Err(BuildError::Unsupported(name)),
            Err(Failed::Budget(error)) => Err(error.into()),
        }
    }

    /// Whether the thinking of this stream is a part of the displayed text.
    fn splits_thoughts(&self) -> bool { self.context.flags.contains(&LlmFlag::DeepSeekThinkingOutput) && !self.structured }

    fn displayed(&self) -> Option<&OwnedVec<u16>> { self.state.readed.iter().find(|(name, _)| name.equals_ascii(b"0")).map(|(_, text)| text) }

    /// The split reads the displayed text, which throws before there is one.
    fn enqueues(&self) -> bool { !self.splits_thoughts() || self.displayed().is_some() }

    /// Whether the current value has neither texts nor tool calls.
    fn is_empty(&self) -> bool {
        self.state.readed.is_empty() && self.state.tools.is_none()
            && (self.context.extract_json.is_some() || self.state.reasoning.as_slice().is_empty())
    }

    fn take_back(&mut self, mark: usize) {
        while self.preview.len() > mark { self.state.undo(self.preview.pop().expect("a change after the mark")); }
    }

    fn apply(&mut self, raw: &str, offset: usize, budget: &Budget) -> Result<(), Failed> {
        let parsed = match json::parse(raw, budget) {
            Ok(value) => js::from_value(&value, budget)?,
            Err(Error::Syntax { .. }) => return Err(Failed::Thrown),
            Err(other) => return Err(other.into()),
        };
        let choices = read(Some(&parsed), "choices")?;
        let list: &[J] = match choices {
            Some(J::Arr(items)) => items,
            Some(J::Str(text)) if text.len_units() == 0 => &[],
            _ => return Err(Failed::Thrown),
        };
        for choice in list {
            let delta = read(Some(choice), "delta")?;
            let content = read(delta, "content")?;
            let chunk = if nullish(content) { read(Some(choice), "text")? } else { content };
            if truthy(chunk) {
                let chunk = chunk.expect("truthy");
                let key = if self.context.multi_gen {
                    let index = read(Some(choice), "index")?;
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
                        self.preview.push(Change::Entry(at));
                        at
                    }
                };
                let text = &mut readed[at].1;
                self.preview.push(Change::Text { at, length: text.as_slice().len() });
                append_fragment(text, chunk, budget)?;
            } else if matches!(chunk, Some(J::Str(text)) if text.len_units() == 0) {
                self.empty_text_at = Some(offset);
            }
            let calls = read_optional(read_optional(Some(choice), "delta")?, "tool_calls")?;
            if truthy(calls) {
                let calls = calls.expect("truthy");
                if self.state.tools.is_none() {
                    self.state.tools = Some(Vec::new());
                    self.preview.push(Change::Tools);
                }
                // A string is iterated by character: each character reads `index`, `id` and `function` as `undefined`.
                let character = J::Str(js::text("", budget)?);
                let items: &[J] = match calls {
                    J::Arr(items) => items,
                    J::Str(_) => std::slice::from_ref(&character),
                    _ => return Err(Failed::Thrown),
                };
                // The delta list counts only when every entry went through.
                let mark = self.preview.len();
                for call in items {
                    if let Err(error) = self.add_tool_delta(call, budget) {
                        self.take_back(mark);
                        return Err(error);
                    }
                }
            }
            let message_delta = read_optional(Some(choice), "delta")?;
            let reasoning = {
                let primary = read_optional(message_delta, "reasoning_content")?;
                if nullish(primary) { read_optional(message_delta, "reasoning")? } else { primary }
            };
            if truthy(reasoning) {
                self.structured = true;
                self.preview.push(Change::Reasoning { length: self.state.reasoning.as_slice().len() });
                append_fragment(&mut self.state.reasoning, reasoning.expect("truthy"), budget)?;
            }
        }
        Ok(())
    }

    fn add_tool_delta(&mut self, call: &J, budget: &Budget) -> Result<(), Failed> {
        let index = read(Some(call), "index")?;
        let key = match index { None | Some(J::Null) => js::text("0", budget)?, Some(other) => to_text(other, budget)? };
        if js::reserved_object_key(&key) { return Err(Failed::Decline("stream-inherited-key")); }
        let stored = |value: &J| Ok::<_, Error>(js::json_round_trip(js::clone_j(value, budget)?));
        let id = read(Some(call), "id")?.filter(|id| js::truthy(id));
        let tools = self.state.tools.as_mut().expect("tools");
        let at = match tools.iter().position(|(name, _)| name.equals(&key)) {
            Some(at) => at,
            None => {
                let at = key_position(tools.iter().map(|(name, _)| name), &key);
                tools.insert(at, (key, ToolAcc { id: J::Null, name: J::Null, arguments: OwnedVec::new(budget)? }));
                self.preview.push(Change::Tool(at));
                at
            }
        };
        let tool = &mut tools[at].1;
        if let Some(id) = id { self.preview.push(Change::ToolId(at, std::mem::replace(&mut tool.id, stored(id)?))); }
        let function = read_optional(Some(call), "function")?;
        if let Some(name) = read_optional(function, "name")?.filter(|name| js::truthy(name)) {
            self.preview.push(Change::ToolName(at, std::mem::replace(&mut tool.name, stored(name)?)));
        }
        if let Some(arguments) = read_optional(function, "arguments")?.filter(|arguments| js::truthy(arguments)) {
            self.preview.push(Change::Arguments { at, length: tool.arguments.as_slice().len() });
            append_fragment(&mut tool.arguments, arguments, budget)?;
        }
        Ok(())
    }

    /// The code after the line loop of `transform`, and the `[DONE]` branch that duplicates it: the texts of the value TS
    /// enqueues. It leaves the state alone: TS rebuilds `readed` on every chunk, so the think-tag split is local to one
    /// emission.
    fn texts(&self, budget: &Budget) -> Result<Vec<(Text, Text)>, Failed> {
        let text = |units: &OwnedVec<u16>| js::from_units(units.as_slice(), budget);
        let mut reasoning = text(&self.state.reasoning)?;
        let mut zero: Option<Text> = None;
        if self.splits_thoughts() {
            let current = text(self.displayed().ok_or(Failed::Thrown)?)?;
            if let Some((split, rest)) = split_think(&current, budget)? {
                zero = Some(rest);
                reasoning = split;
            }
            if reasoning.len_units() != 0 { reasoning = remove_think_open(&reasoning, budget)?; }
        }
        let shown = |key: &Text, value: &OwnedVec<u16>| match &zero {
            Some(rest) if key.equals_ascii(b"0") => rest.copy(budget),
            _ => text(value),
        };
        if self.context.extract_json.is_none() && reasoning.len_units() != 0 {
            let answer = match self.state.readed.iter().find(|(name, _)| name.equals_ascii(b"0")) {
                Some((key, value)) => shown(key, value)?,
                None => js::text("", budget)?,
            };
            return Ok(vec![(js::text("0", budget)?, thoughts_block(&reasoning, &answer, budget)?)]);
        }
        self.state.readed.iter().map(|(key, value)| {
            let value = shown(key, value)?;
            Ok((key.copy(budget)?, match &self.context.extract_json { Some(format) => extract_json(&value, format, budget)?, None => value }))
        }).collect()
    }

    /// The last value TS enqueued.
    fn value(&self, budget: &Budget) -> Result<StreamValue, Failed> {
        if let Some(held) = &self.held { return Ok(copy_value(held, budget)?); }
        let texts = self.texts(budget)?;
        let has_tool_calls = self.state.tools.is_some();
        let tools = self.state.tools.as_deref().unwrap_or(&[]);
        let mut value = StreamValue { texts, tool_calls: Vec::new(), has_tool_calls, unparsable_tool_calls: None };
        if let Some(format) = &self.context.extract_json {
            // `__tool_calls` goes through `extractJSON` like every other key, and `wrapToolStream` then parses what comes
            // back: an empty result drops the calls, anything else is not JSON.
            if has_tool_calls {
                let extracted = extract_json(&tool_calls_json(tools, budget)?, format, budget)?;
                if extracted.len_units() != 0 { value.unparsable_tool_calls = Some(extracted); }
            }
            return Ok(value);
        }
        value.tool_calls = tools.iter().map(|(_, tool)| Ok(StreamToolCall {
            id: js::clone_j(&tool.id, budget)?,
            name: js::clone_j(&tool.name, budget)?,
            arguments: js::from_units(tool.arguments.as_slice(), budget)?,
        })).collect::<Result<_, Error>>()?;
        Ok(value)
    }

    /// The displayed text of the last value TS enqueued.
    fn display(&self, budget: &Budget) -> Result<Text, Failed> {
        let texts;
        let texts = match &self.held { Some(held) => &held.texts, None => { texts = self.texts(budget)?; &texts } };
        Ok(display(texts, budget)?)
    }
}

/// `JSON.stringify(toolCallsData)`: the tool calls keyed by index, in the shape `wrapToolStream` reads back.
fn tool_calls_json(list: &[(Text, ToolAcc)], budget: &Budget) -> Result<Text, Failed> {
    let mut object = js::new_object();
    for (key, tool) in list {
        let mut function = js::new_object();
        js::set_str(&mut function, "name", js::clone_j(&tool.name, budget)?, budget)?;
        js::set_str(&mut function, "arguments", J::Str(js::from_units(tool.arguments.as_slice(), budget)?), budget)?;
        let mut entry = js::new_object();
        js::set_str(&mut entry, "id", js::clone_j(&tool.id, budget)?, budget)?;
        js::set_str(&mut entry, "type", js::str_value("function", budget)?, budget)?;
        js::set_str(&mut entry, "function", function, budget)?;
        js::set(&mut object, key.copy(budget)?, entry, budget)?;
    }
    let bytes = super::wire::stringify(&object, budget)?.ok_or(Error::Invariant("tool-calls-json"))?;
    Ok(js::text(std::str::from_utf8(&bytes).map_err(|_| Error::Invariant("tool-calls-utf8"))?, budget)?)
}

fn copy_value(value: &StreamValue, budget: &Budget) -> Result<StreamValue, Error> {
    Ok(StreamValue {
        texts: value.texts.iter().map(|(key, text)| Ok((key.copy(budget)?, text.copy(budget)?))).collect::<Result<_, Error>>()?,
        tool_calls: value.tool_calls.iter().map(|call| Ok(StreamToolCall {
            id: js::clone_j(&call.id, budget)?,
            name: js::clone_j(&call.name, budget)?,
            arguments: call.arguments.copy(budget)?,
        })).collect::<Result<_, Error>>()?,
        has_tool_calls: value.has_tool_calls,
        unparsable_tool_calls: value.unparsable_tool_calls.as_ref().map(|text| text.copy(budget)).transpose()?,
    })
}

/// The tool round a finished stream asks for (`wrapToolStream`, `requests.ts:1163-1296`).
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
    /// `wrapToolStream` threw while reading the tool calls, so the stream errors with `String(error)`.
    Errored(Text),
}

/// Options `wrapToolStream` reads from the database.
#[derive(Debug, Clone, Copy)]
pub struct SessionOptions {
    /// `db.simplifiedToolUse`.
    pub simplified_tool_use: bool,
    /// `db.deepseekThinkingType === 'enabled'`.
    pub deepseek_thinking_enabled: bool,
}

/// What the caller last read since the stream started or a tool round ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shown {
    Nothing,
    /// A value without texts or tool calls after a tool round.
    Blank,
    Value,
}

/// The stream the caller reads: decoder output projected to `{"0": prefix + text}` and the tool-round bookkeeping of
/// `wrapToolStream`.
#[derive(Debug)]
pub struct StreamSession {
    decoder: SseDecoder,
    options: SessionOptions,
    prefix: Text,
    follow_up: bool,
    shown: Shown,
}

fn display(texts: &[(Text, Text)], budget: &Budget) -> Result<Text, Error> {
    match texts.iter().find(|(key, _)| key.equals_ascii(b"0")) {
        Some((_, text)) => text.copy(budget),
        None => js::text("", budget),
    }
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
        Ok(Self { decoder: SseDecoder::new(context, budget)?, options, prefix: js::text("", budget)?, follow_up: false, shown: Shown::Nothing })
    }

    /// One transport chunk. The result is the `{"0": text}` to enqueue for the caller, if any.
    pub fn feed(&mut self, chunk: &[u8], budget: &Budget) -> Result<Option<Text>, BuildError> {
        if self.push(chunk, budget)? { self.snapshot(budget).map(Some) } else { Ok(None) }
    }

    /// Reads one transport chunk without building the text: whether it enqueues one for the caller.
    pub fn push(&mut self, chunk: &[u8], budget: &Budget) -> Result<bool, BuildError> {
        let previous_empty = self.decoder.empty_text_at;
        if !self.decoder.push(chunk, budget)? { return Ok(false); }
        // A call-only round can publish an empty prefix. Only a fresh empty fragment counts as a blank update.
        let blank = self.follow_up && self.shown != Shown::Value && self.decoder.is_empty();
        if blank && self.decoder.empty_text_at == previous_empty { return Ok(false); }
        self.shown = if blank { Shown::Blank } else { Shown::Value };
        Ok(true)
    }

    /// The text enqueued last.
    pub fn snapshot(&self, budget: &Budget) -> Result<Text, BuildError> {
        let content = match self.shown {
            Shown::Nothing => return Ok(self.prefix.copy(budget)?),
            Shown::Blank => js::text("", budget)?,
            Shown::Value => self.decoder.display(budget)?,
        };
        if self.prefix.len_units() == 0 { return Ok(content); }
        Ok(js::join(&[&self.prefix, &content], "\n\n", budget)?)
    }

    /// The reader reached its end: either the stream closes or a tool round follows.
    pub fn finish(&mut self, budget: &Budget) -> Result<StreamEnd, BuildError> {
        if self.shown != Shown::Value { return Ok(StreamEnd::Complete); }
        let value = self.decoder.value(budget)?;
        if let Some(unparsable) = &value.unparsable_tool_calls {
            return Ok(StreamEnd::Errored(super::owner::json_parse_error(unparsable, budget)?));
        }
        let content = display(&value.texts, budget)?;
        if value.tool_calls.is_empty() { return Ok(StreamEnd::Complete); }
        let flags = &self.decoder.context.flags;
        let pass_reasoning = flags.contains(&LlmFlag::DeepSeekThinkingInput)
            || (flags.contains(&LlmFlag::DeepSeekThinkingToggle) && self.options.deepseek_thinking_enabled);
        let (assistant_content, reasoning) = if pass_reasoning {
            let (kept, reasoning) = extract_thoughts(&content, budget)?;
            (kept, Some(reasoning))
        } else { (content.copy(budget)?, None) };
        let mut message = js::new_object();
        js::set_str(&mut message, "role", js::str_value("assistant", budget)?, budget)?;
        let shown = if self.options.simplified_tool_use { js::text("", budget)? } else { assistant_content };
        js::set_str(&mut message, "content", J::Str(shown), budget)?;
        let mut calls = Vec::new();
        for call in &value.tool_calls {
            let mut function = js::new_object();
            js::set_str(&mut function, "name", js::clone_j(&call.name, budget)?, budget)?;
            js::set_str(&mut function, "arguments", J::Str(call.arguments.copy(budget)?), budget)?;
            let mut entry = js::new_object();
            js::set_str(&mut entry, "id", js::clone_j(&call.id, budget)?, budget)?;
            js::set_str(&mut entry, "type", js::str_value("function", budget)?, budget)?;
            js::set_str(&mut entry, "function", function, budget)?;
            calls.push(entry);
        }
        js::set_str(&mut message, "tool_calls", J::Arr(calls), budget)?;
        if let Some(reasoning) = reasoning.filter(|reasoning| reasoning.len_units() != 0) {
            js::set_str(&mut message, "reasoning_content", J::Str(reasoning), budget)?;
        }
        let mut entries = Vec::new();
        for call in &value.tool_calls {
            if !js::truthy(&call.name) || call.arguments.len_units() == 0 { continue; }
            entries.push(ToolCallEntry { id: js::clone_j(&call.id, budget)?, name: js::clone_j(&call.name, budget)?, arguments: call.arguments.copy(budget)? });
        }
        Ok(StreamEnd::ToolRound(StreamToolRound { content, assistant: AssistantMessage(message), calls: entries }))
    }

    /// A fresh decoder for the follow-up response and the `{"0": prefix}` value TS enqueues before reading it.
    /// `call_codes` are the encoded tool calls of `rememberToolUsage`, in call order.
    pub fn continue_after_tools(&mut self, round: &StreamToolRound, call_codes: &[Text], budget: &Budget) -> Result<Text, Error> {
        let context = self.decoder.context.copy(budget)?;
        self.decoder = SseDecoder::new(context, budget)?;
        self.follow_up = true;
        self.shown = Shown::Nothing;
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

/// What the first response of a streaming request decides (`requests.ts:1010-1029`).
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
