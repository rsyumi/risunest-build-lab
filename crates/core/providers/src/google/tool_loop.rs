//! The tool loop of `requestGoogle` (`google.ts:797-937`) and its `wrapToolStream` (`google.ts:1098-1300`) as a
//! [`crate::common::tool_loop`] machine. A round appends the model's parts (or only its calls with
//! `simplifiedToolUse`), merged into a preceding model turn, and one turn of `functionResponse` parts, then sends the
//! same body again. A failed follow-up is sent again while `attempt <= db.requestRetrys`, counted per round. A tool or
//! `encodeToolCall` that throws ends the request.

use super::response::{read_buffered_round, read_stream_start, Buffered, GoogleRead, ReplyContext};
use super::stream::StreamSession;
use super::BuildError;
use crate::common::built::{wire_headers, BuiltRequest};
use crate::common::js::{self, J};
use crate::common::jsprop::{to_text, Failed};
use crate::common::tool_loop::{out_of_order, texts, tool_call_code, KeptParts, Outcome, Reply, Step, ToolCallRecord, ToolInvocation, ToolLoop};
use crate::common::wire;
use risunest_ir::provider::{HttpRequestSpec, ProviderFailure, ResponseKind};
use risunest_ir::{json, Budget, Error, Text};

const FOLLOW_UP_FAILED: &str = "Failed to fetch model response after tool execution";

/// What the machine reads from the request arguments and the database.
#[derive(Debug)]
pub struct GoogleLoopOptions {
    /// The names of `arg.tools`.
    pub tool_names: Vec<Text>,
    /// `arg.rememberToolUsage`.
    pub remember_tool_usage: bool,
    /// `db.simplifiedToolUse`.
    pub simplified_tool_use: bool,
    /// `db.requestRetrys`.
    pub request_retries: f64,
    /// The reader's settings. `aborted` is overwritten before every read with what [`ToolLoop::abort`] reported.
    pub context: ReplyContext,
    /// `db.streamGeminiThoughts`.
    pub stream_thoughts: bool,
}

/// What a round's result starts with.
enum Lead {
    /// `processTextResponse(rDatas)` of a buffered reply.
    Buffered(Text),
    /// The streamed text and thoughts of the last value.
    Stream { content: Text, thoughts: Text },
}

struct Round {
    lead: Lead,
    calls: Vec<J>,
    index: usize,
    /// The `functionResponse` parts.
    parts: Vec<J>,
    codes: Vec<Text>,
    /// The text results of the call waiting for its record.
    pending: Option<Vec<Text>>,
}

enum State {
    Idle,
    Fetching,
    Calling(Round),
    Remembering(Round),
    Alerting(Text),
    Opening,
    Body { status: u16 },
    Reading,
    Showing,
    Closing,
    Done,
}

/// The machine for one `requestGoogle` call.
pub struct GoogleToolLoop {
    request: BuiltRequest,
    options: GoogleLoopOptions,
    stream: bool,
    session: StreamSession,
    /// Whether `session` has given a snapshot. The wrapper keeps its last value until a new reader gives one, so a
    /// body that ends without one reads `previous`.
    shown: bool,
    previous: Option<StreamSession>,
    /// `prefix` of the stream wrapper.
    prefix: Text,
    /// Each buffered round whose follow-up is in flight, with its result so far and attempt count, innermost last.
    waiting: Vec<(Text, u32)>,
    aborted: bool,
    state: State,
}

fn s(value: &str, budget: &Budget) -> Result<Text, Error> { js::text(value, budget) }

fn object(pairs: Vec<(&str, J)>, budget: &Budget) -> Result<J, Error> {
    let mut value = js::new_object();
    for (key, item) in pairs { js::set_str(&mut value, key, item, budget)?; }
    Ok(value)
}

fn field(value: &J, key: &str, budget: &Budget) -> Result<J, Error> { js::clone_j(js::get(value, key).unwrap_or(&J::Undefined), budget) }

/// `{ functionResponse: { name: call.name, response } }`.
fn function_response(call: &J, response: J, budget: &Budget) -> Result<J, Error> {
    let inner = object(vec![("name", field(call, "name", budget)?), ("response", response)], budget)?;
    object(vec![("functionResponse", inner)], budget)
}

/// `{ data: JSON.parse(text) }`, or `{ data: text }` when it is not JSON.
fn data_response(text: &Text, budget: &Budget) -> Result<J, BuildError> {
    let data = match json::parse_json_text(text, budget) {
        Ok(value) => js::from_value(&value, budget)?,
        Err(Error::Syntax { .. }) => J::Str(text.copy(budget)?),
        Err(other) => return Err(other.into()),
    };
    Ok(object(vec![("data", data)], budget)?)
}

impl GoogleToolLoop {
    /// `stream` is `arg.useStreaming`: each [`Step::Send`] is then answered with [`Reply::Opened`], otherwise with
    /// [`Reply::Response`].
    pub fn new(request: BuiltRequest, options: GoogleLoopOptions, stream: bool, budget: &Budget) -> Result<Self, Error> {
        let session = StreamSession::with_tool_calls(options.stream_thoughts, options.context.save_signatures);
        Ok(Self { request, options, stream, session, shown: false, previous: None, prefix: s("", budget)?, waiting: Vec::new(), aborted: false, state: State::Idle })
    }

    /// The request a [`Step::Send`] sends.
    pub fn request(&self) -> &BuiltRequest { &self.request }

    /// The reader's settings with the abort state of this read.
    fn context(&mut self) -> &ReplyContext {
        self.options.context.aborted = self.aborted;
        &self.options.context
    }
}

impl ToolLoop for GoogleToolLoop {
    fn start(&mut self) -> Result<Step, BuildError> {
        if !matches!(self.state, State::Idle) { return Err(out_of_order()); }
        self.state = if self.stream { State::Opening } else { State::Fetching };
        Ok(Step::Send)
    }

    fn spec(&self) -> &HttpRequestSpec { &self.request.spec }

    fn abort(&mut self) { self.aborted = true; }

    fn resume(&mut self, reply: Reply<'_>, budget: &Budget) -> Result<Step, BuildError> {
        match (std::mem::replace(&mut self.state, State::Done), reply) {
            // `fetchNative` threw: nothing catches it, so the request throws; a stream follow-up errors the caller's stream.
            (State::Fetching, Reply::Rejected(error)) => Ok(Step::Done(Outcome::Raised(error.copy(budget)?))),
            (State::Opening, Reply::Rejected(error)) => {
                let error = error.copy(budget)?;
                Ok(Step::Done(if self.waiting.is_empty() { Outcome::Raised(error) } else { Outcome::Errored(error) }))
            }
            (State::Body { .. }, Reply::ReadFailed(error)) => Ok(Step::Done(Outcome::Raised(error.copy(budget)?))),
            (State::Reading, Reply::ReadFailed(error)) => Ok(Step::Done(Outcome::Errored(error.copy(budget)?))),
            (State::Fetching, Reply::Response { status, body }) => match read_buffered_round(status, body, self.context(), budget)? {
                GoogleRead::Done(Buffered::Retry) => { self.state = State::Fetching; Ok(Step::Send) }
                GoogleRead::Done(Buffered::Success { text, .. }) => self.settle(Ok(text), budget),
                GoogleRead::Done(Buffered::Fail { text, server_error, failure }) => self.settle(Err((text, server_error, failure)), budget),
                GoogleRead::Round(round) => {
                    let model = if self.options.simplified_tool_use { self.call_parts(&round.calls, None, budget)? } else {
                        round.parts.iter().filter(|part| !js::get(part, "thought").is_some_and(js::truthy)).map(|part| js::clone_j(part, budget)).collect::<Result<_, _>>()?
                    };
                    self.push_model(model, budget)?;
                    self.answer(Round { lead: Lead::Buffered(round.text), calls: round.calls, index: 0, parts: Vec::new(), codes: Vec::new(), pending: None }, budget)
                }
            },
            (State::Calling(mut round), Reply::Tool(result)) => {
                let parts = match result { Ok(parts) => parts, Err(error) => return self.raised(error) };
                let used = texts(&parts, budget)?;
                let call = &round.calls[round.index];
                if used.is_empty() { round.parts.push(function_response(call, J::Str(s("No response from tool.", budget)?), budget)?); }
                if self.options.remember_tool_usage {
                    let value = |key: &str| wire::to_value(js::get(call, key).unwrap_or(&J::Undefined), budget);
                    let name = match js::get(call, "name") { Some(J::Str(name)) => name.copy(budget)?, _ => return Err(out_of_order()) };
                    let record = ToolCallRecord { id: value("id")?, name, arg: value("args")?, response: KeptParts::Text };
                    round.pending = Some(used);
                    self.state = State::Remembering(round);
                    return Ok(Step::Remember(record));
                }
                self.respond(round, used, budget)
            }
            (State::Remembering(mut round), Reply::Remembered(key)) => {
                let key = match key { Ok(key) => key, Err(error) => return self.raised(error) };
                let Some(J::Str(name)) = js::get(&round.calls[round.index], "name") else { return Err(out_of_order()) };
                round.codes.push(tool_call_code(&key, name, budget)?);
                let used = round.pending.take().ok_or_else(out_of_order)?;
                self.respond(round, used, budget)
            }
            (State::Alerting(result), Reply::Ack) => self.settle(Ok(result), budget),
            (State::Opening, Reply::Opened { status, .. }) => self.opened(status, budget),
            (State::Body { status }, Reply::Body(body)) => match read_stream_start(status, body, self.context(), budget)? {
                Buffered::Retry => { self.state = State::Opening; Ok(Step::Send) }
                Buffered::Fail { text, server_error, failure } => Ok(Step::Done(Outcome::Fail { text, failure: Some(failure), server_error: server_error.then_some(true) })),
                Buffered::Success { .. } => Err(out_of_order()),
            },
            (State::Reading, Reply::Chunk(chunk)) => match self.session.feed(chunk, budget)? {
                Some(snapshot) => {
                    self.shown = true;
                    let shown = if self.prefix.len_units() == 0 { snapshot } else { js::join(&[&self.prefix, &snapshot], "\n\n", budget)? };
                    self.state = State::Showing;
                    Ok(Step::Show(shown))
                }
                None => { self.state = State::Reading; Ok(Step::Read) }
            },
            (State::Reading, Reply::Ended) => self.ended(budget),
            (State::Showing, Reply::Ack) => { self.state = State::Reading; Ok(Step::Read) }
            (State::Closing, Reply::Ack) => Ok(Step::Done(Outcome::Closed)),
            _ => Err(out_of_order()),
        }
    }
}

impl GoogleToolLoop {
    /// What a tool or `encodeToolCall` that threw does: the buffered request throws, the stream errors.
    fn raised(&mut self, error: Text) -> Result<Step, BuildError> {
        Ok(Step::Done(if self.stream { Outcome::Errored(error) } else { Outcome::Raised(error) }))
    }

    /// `calls.map((call, index) => ({ functionCall: { name, args }, ...signature }))`.
    fn call_parts(&self, calls: &[J], signature: Option<&J>, budget: &Budget) -> Result<Vec<J>, Error> {
        let mut parts = Vec::new();
        for (index, call) in calls.iter().enumerate() {
            let function_call = object(vec![("name", field(call, "name", budget)?), ("args", field(call, "args", budget)?)], budget)?;
            let mut part = object(vec![("functionCall", function_call)], budget)?;
            if let Some(signature) = signature.filter(|_| index == 0) { js::set_str(&mut part, "thoughtSignature", js::clone_j(signature, budget)?, budget)?; }
            parts.push(part);
        }
        Ok(parts)
    }

    /// Pushes the model turn, merged into the turn before it when that is a model turn too.
    fn push_model(&mut self, parts: Vec<J>, budget: &Budget) -> Result<(), BuildError> {
        let Some(J::Arr(chat)) = js::get_mut(&mut self.request.body, "contents") else { return Err(BuildError::Unsupported("body-contents")) };
        let is_model = |turn: &J| matches!(js::get(turn, "role"), Some(J::Str(role)) if role.equals_ascii(b"model"));
        match chat.last_mut() {
            Some(previous) if is_model(previous) => {
                let Some(J::Arr(existing)) = js::get_mut(previous, "parts") else { return Err(BuildError::Unsupported("body-contents")) };
                existing.extend(parts);
            }
            _ => chat.push(object(vec![("role", J::Str(s("model", budget)?)), ("parts", J::Arr(parts))], budget)?),
        }
        Ok(())
    }

    /// The `functionResponse` parts of the call's text results, then the next call.
    fn respond(&mut self, mut round: Round, used: Vec<Text>, budget: &Budget) -> Result<Step, BuildError> {
        for text in &used {
            let response = data_response(text, budget)?;
            round.parts.push(function_response(&round.calls[round.index], response, budget)?);
        }
        round.index += 1;
        self.answer(round, budget)
    }

    fn answer(&mut self, mut round: Round, budget: &Budget) -> Result<Step, BuildError> {
        while let Some(call) = round.calls.get(round.index) {
            let tool = match js::get(call, "name") { Some(J::Str(name)) => self.options.tool_names.iter().find(|tool| tool.equals(name)), _ => None };
            if let Some(tool) = tool {
                let arguments = wire::to_value(js::get(call, "args").unwrap_or(&J::Undefined), budget)?;
                let invocation = ToolInvocation { name: tool.copy(budget)?, arguments };
                self.state = State::Calling(round);
                return Ok(Step::CallTool(invocation));
            }
            let label = match to_text(js::get(call, "name").unwrap_or(&J::Undefined), budget) {
                Ok(label) => label,
                // The conversion throws a TypeError: the buffered request throws it, the stream errors with it.
                Err(Failed::Thrown) => {
                    let message = s("Cannot convert object to primitive value", budget)?;
                    if !self.stream { return Err(BuildError::Thrown(message)); }
                    return Ok(Step::Done(Outcome::Errored(js::concat(&s("TypeError: ", budget)?, &message, budget)?)));
                }
                Err(Failed::Decline(name)) => return Err(BuildError::Unsupported(name)),
                Err(Failed::Budget(error)) => return Err(error.into()),
            };
            let mut text = s("Tool ", budget)?;
            text.append(&label)?;
            text.append(&s(" not found.", budget)?)?;
            round.parts.push(function_response(call, J::Str(text), budget)?);
            round.index += 1;
        }
        let Some(J::Arr(chat)) = js::get_mut(&mut self.request.body, "contents") else { return Err(BuildError::Unsupported("body-contents")) };
        chat.push(object(vec![("parts", J::Arr(std::mem::take(&mut round.parts)))], budget)?);
        let codes: Vec<&Text> = round.codes.iter().collect();
        let codes = js::join(&codes, "\n\n", budget)?;
        match round.lead {
            Lead::Buffered(text) => {
                let mut result = if self.options.simplified_tool_use { s("", budget)? } else { js::concat(&text, &s("\n\n", budget)?, budget)? };
                result.append(&codes)?;
                self.waiting.push((result, 1));
                self.state = State::Fetching;
            }
            Lead::Stream { content, thoughts } => {
                if !self.options.simplified_tool_use {
                    if thoughts.len_units() != 0 {
                        self.prefix.append(&s("<Thoughts>\n\n", budget)?)?;
                        self.prefix.append(&thoughts)?;
                        self.prefix.append(&s("\n\n</Thoughts>\n\n", budget)?)?;
                    }
                    if content.len_units() != 0 {
                        self.prefix.append(&content)?;
                        self.prefix.append(&s("\n\n", budget)?)?;
                    }
                }
                self.prefix.append(&codes)?;
                let headers = &mut self.request.headers;
                js::set_str(headers, "Content-Type", J::Str(s("application/json", budget)?), budget)?;
                self.request.spec.headers = wire_headers(headers, ResponseKind::Sse)?;
                self.waiting.push((s("", budget)?, 1));
                self.state = State::Opening;
            }
        }
        self.request.spec.body = wire::stringify(&self.request.body, budget)?.ok_or(BuildError::Unsupported("undefined-body"))?;
        Ok(Step::Send)
    }

    /// A buffered result for the innermost request in flight: retried, composed into the round that asked for it, or
    /// the outcome.
    fn settle(&mut self, mut result: Result<Text, (Text, bool, ProviderFailure)>, budget: &Budget) -> Result<Step, BuildError> {
        loop {
            let Some((_, attempt)) = self.waiting.last_mut() else {
                return Ok(Step::Done(match result {
                    Ok(text) => Outcome::Success(text),
                    Err((text, server_error, failure)) => Outcome::Fail { text, failure: Some(failure), server_error: server_error.then_some(true) },
                }));
            };
            if result.is_err() && f64::from(*attempt) <= self.options.request_retries {
                *attempt += 1;
                self.state = State::Fetching;
                return Ok(Step::Send);
            }
            let (mut composed, _) = self.waiting.pop().ok_or_else(out_of_order)?;
            match result {
                Ok(rest) => {
                    composed.append(&s("\n\n", budget)?)?;
                    composed.append(&rest)?;
                    result = Ok(composed);
                }
                Err(_) => {
                    self.state = State::Alerting(composed);
                    return Ok(Step::Alert(s(FOLLOW_UP_FAILED, budget)?));
                }
            }
        }
    }

    fn opened(&mut self, status: u16, budget: &Budget) -> Result<Step, BuildError> {
        let Some((_, attempt)) = self.waiting.last_mut() else {
            self.state = if status == 200 { State::Reading } else { State::Body { status } };
            return Ok(if status == 200 { Step::Read } else { Step::ReadBody });
        };
        if status != 200 {
            if f64::from(*attempt) <= self.options.request_retries {
                *attempt += 1;
                self.state = State::Opening;
                return Ok(Step::Send);
            }
            self.state = State::Closing;
            return Ok(Step::Alert(s(FOLLOW_UP_FAILED, budget)?));
        }
        self.waiting.pop();
        let old = std::mem::replace(&mut self.session, StreamSession::with_tool_calls(self.options.stream_thoughts, self.options.context.save_signatures));
        if self.shown { self.previous = Some(old); }
        self.shown = false;
        self.state = State::Showing;
        Ok(Step::Show(self.prefix.copy(budget)?))
    }

    /// The body ended: the stream closes, or the calls of its last value run.
    fn ended(&mut self, budget: &Budget) -> Result<Step, BuildError> {
        let source = if self.shown { &self.session } else { self.previous.as_ref().unwrap_or(&self.session) };
        let last = source.round(budget)?;
        if last.calls.is_empty() { return Ok(Step::Done(Outcome::Closed)); }
        let model = if self.options.simplified_tool_use { self.call_parts(&last.calls, None, budget)? } else {
            let mut text = object(vec![("text", J::Str(last.content.copy(budget)?))], budget)?;
            if let Some(signature) = last.sign_text.as_ref().filter(|value| js::truthy(value)) { js::set_str(&mut text, "thoughtSignature", js::clone_j(signature, budget)?, budget)?; }
            let signature = last.sign_function.as_ref().filter(|value| js::truthy(value));
            std::iter::once(Ok(text)).chain(self.call_parts(&last.calls, signature, budget)?.into_iter().map(Ok)).collect::<Result<Vec<_>, Error>>()?
        };
        self.push_model(model, budget)?;
        let lead = Lead::Stream { content: last.content, thoughts: last.thoughts };
        self.answer(Round { lead, calls: last.calls, index: 0, parts: Vec::new(), codes: Vec::new(), pending: None }, budget)
    }
}
