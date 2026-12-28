//! The tool loop of `requestHTTPResponsesAPI` (`responses.ts:520-578`) and `wrapResponsesToolStream`
//! (`responses.ts:712-788`) as a [`crate::common::tool_loop`] machine. A round appends the response's output items and
//! one `function_call_output` per call to the same body and sends it again. A failed follow-up is sent again while
//! `attempt <= db.requestRetrys`; a buffered failure that outlasts its retries is the parent round's result as well, so
//! the parent retries it with the body as the child left it.

use super::js::{self, J};
use super::owner::{stream_start_failure, tool_arguments_error};
use super::responses_request::{push_tool_outputs, sanitize_continuation};
use super::responses_response::{read_buffered_round, ResponsesContext, ResponsesOutcome, ResponsesRead, ResponsesRound};
use super::responses_stream::StreamSession;
use super::BuildError;
use crate::common::built::BuiltRequest;
use crate::common::jsprop::{to_text, Failed};
use crate::common::tool_loop::{out_of_order, texts, tool_call_code, Fetched, KeptParts, Outcome, Reply, ReplyFilter, Step, ToolCallRecord, ToolInvocation, ToolLoop};
use crate::common::wire;
use risunest_ir::provider::{HttpRequestSpec, ProviderFailure};
use risunest_ir::{json, Budget, Error, Text, Value};
use std::collections::VecDeque;

const FOLLOW_UP_FAILED: &str = "Failed to fetch model response after tool execution";

/// What the machine reads from the request arguments and the database.
#[derive(Debug)]
pub struct ResponsesLoopOptions {
    /// The names of `arg.tools`.
    pub tool_names: Vec<Text>,
    /// `arg.rememberToolUsage`.
    pub remember_tool_usage: bool,
    /// `db.simplifiedToolUse`.
    pub simplified_tool_use: bool,
    /// `db.requestRetrys`.
    pub request_retries: f64,
    /// See [`ResponsesContext::extract_json`].
    pub extract_json: Option<Text>,
    /// `language.errors.httpError`.
    pub http_error_prefix: Text,
}

/// `appendResponsesToolOutputs` for one round.
struct Round {
    /// The assistant text the round's prefix starts with.
    text: Text,
    calls: Vec<J>,
    /// The continuation item for each call. Incomplete streamed calls may have none.
    call_items: Vec<Option<usize>>,
    index: usize,
    /// What the follow-up appends to `body.input`.
    items: Vec<J>,
    codes: Vec<Text>,
    /// The output of the call in progress and the tool it runs.
    output: Option<Text>,
    name: Option<Text>,
}

enum State {
    Idle,
    Fetching,
    Calling(Round),
    Remembering(Round),
    Opening,
    Body { status: u16 },
    Reading,
    /// Snapshots waiting to be shown; `ended` when the body is over once they are.
    Showing { ended: bool },
    /// The tool round's prefix is shown; the follow-up is sent next.
    Prefixed,
    Closing,
    Done,
}

/// The machine for one `requestHTTPResponsesAPI` call or one `wrapResponsesToolStream`.
pub struct ResponsesToolLoop {
    request: BuiltRequest,
    options: ResponsesLoopOptions,
    reply_filter: ReplyFilter,
    stream: bool,
    paced: bool,
    session: StreamSession,
    /// `prefix` of the stream wrapper.
    prefix: Text,
    /// `lastValue["0"]` of the stream wrapper.
    last_shown: Text,
    pending: VecDeque<Text>,
    /// The last `__finish_reason` of the answers before this one.
    finish: Option<Text>,
    /// The prefix and attempt count of each round whose follow-up is in flight, innermost last.
    waiting: Vec<(Text, u32)>,
    aborted: bool,
    state: State,
}

fn s(value: &str, budget: &Budget) -> Result<Text, Error> { js::text(value, budget) }

/// `String(value)`; the inner `Err` is the message of what the conversion threw, which the call's `catch` reports.
fn string_of(value: &J, budget: &Budget) -> Result<Result<Text, Text>, BuildError> {
    match to_text(value, budget) {
        Ok(text) => Ok(Ok(text)),
        Err(Failed::Thrown) => Ok(Err(s("TypeError: Cannot convert object to primitive value", budget)?)),
        Err(Failed::Decline(name)) => Err(BuildError::Unsupported(name)),
        Err(Failed::Budget(error)) => Err(BuildError::Budget(error)),
    }
}

fn with_error(error: &Text, budget: &Budget) -> Result<Text, Error> { js::concat(&s("Tool call failed with error: ", budget)?, error, budget) }

impl ResponsesToolLoop {
    /// `stream` is `arg.useStreaming`: each [`Step::Send`] is then answered with [`Reply::Opened`], otherwise with
    /// [`Reply::Response`].
    pub fn new(request: BuiltRequest, options: ResponsesLoopOptions, stream: bool, budget: &Budget) -> Result<Self, Error> {
        let session = StreamSession::new(options.extract_json.as_ref().map(|text| text.copy(budget)).transpose()?);
        Ok(Self { request, options, reply_filter: ReplyFilter::default(), stream, paced: false, session, prefix: s("", budget)?, last_shown: s("", budget)?, pending: VecDeque::new(), finish: None, waiting: Vec::new(), aborted: false, state: State::Idle })
    }

    /// Filters provider echoes before sharing a tool round with the host or follow-up request.
    pub fn set_reply_filter(&mut self, filter: ReplyFilter) { self.reply_filter = filter; }

    /// Keep only the latest cumulative snapshot per read for a paced consumer.
    pub fn pace_stream(&mut self) { self.paced = true; }

    /// The request a [`Step::Send`] sends.
    pub fn request(&self) -> &BuiltRequest { &self.request }

    /// The next send. `globalFetch` answers `aborted` without sending once the signal has fired.
    fn send(&mut self, budget: &Budget) -> Result<Step, BuildError> {
        if self.aborted && !self.stream { return self.fetched(Fetched::Aborted, budget); }
        self.state = if self.stream { State::Opening } else { State::Fetching };
        Ok(Step::Send)
    }

    fn fetched(&mut self, fetched: Fetched, budget: &Budget) -> Result<Step, BuildError> {
        let context = ResponsesContext { extract_json: self.options.extract_json.as_ref(), http_error_prefix: &self.options.http_error_prefix };
        match read_buffered_round(&fetched.reply(), &context, budget)? {
            ResponsesRead::Done(read) => self.settle(read.result, read.failure, budget),
            ResponsesRead::Round(round) => self.begin(round.text, round.output, round.calls, budget),
        }
    }

    /// Starts a buffered loop when the transport has already decoded the first response.
    pub fn start_buffered_round(&mut self, round: ResponsesRound, budget: &Budget) -> Result<Step, BuildError> {
        if self.stream || !matches!(self.state, State::Idle) { return Err(out_of_order()); }
        self.state = State::Done;
        self.begin(round.text, round.output, round.calls, budget)
    }

    /// Starts a round: the response's output items first, then the calls one by one. `body.input` must take them
    /// before the first tool runs, where TS pushes the first item.
    fn begin(&mut self, mut text: Text, output: Vec<J>, mut calls: Vec<J>, budget: &Budget) -> Result<Step, BuildError> {
        if !matches!(js::get(&self.request.body, "input"), Some(J::Arr(_))) { return Err(BuildError::Unsupported("body-input")); }
        self.reply_filter.text(&mut text, budget)?;
        for call in &mut calls { self.reply_filter.json(call, budget)?; }
        let mut items = Vec::new();
        let mut call_items = Vec::with_capacity(calls.len());
        for item in &output {
            let Some(mut sanitized) = sanitize_continuation(item, budget)? else {
                if self.stream { call_items.push(None); }
                continue;
            };
            if matches!(js::get(item, "type"), Some(J::Str(kind)) if kind.equals_ascii(b"function_call")) {
                call_items.push(Some(items.len()));
            }
            if self.options.simplified_tool_use && matches!(js::get(item, "type"), Some(J::Str(kind)) if kind.equals_ascii(b"message")) {
                js::set_str(&mut sanitized, "content", J::Arr(Vec::new()), budget)?;
            }
            self.reply_filter.json(&mut sanitized, budget)?;
            items.push(sanitized);
        }
        self.answer(Round { text, calls, call_items, index: 0, items, codes: Vec::new(), output: None, name: None }, budget)
    }

    fn answer(&mut self, mut round: Round, budget: &Budget) -> Result<Step, BuildError> {
        while round.index < round.calls.len() {
            let call = &mut round.calls[round.index];
            round.output = Some(s("Tool call failed with no text response", budget)?);
            let arguments = js::get(call, "arguments").unwrap_or(&J::Undefined);
            let parsed = if js::truthy(arguments) {
                match string_of(arguments, budget)? {
                    Err(thrown) => { round.output = Some(with_error(&thrown, budget)?); None }
                    Ok(source) => {
                        match json::parse_text(&source, budget) {
                            Ok(value) => Some(value),
                            Err(Error::Syntax { .. }) => { round.output = Some(with_error(&tool_arguments_error(&source, budget)?, budget)?); None }
                            Err(other) => return Err(other.into()),
                        }
                    }
                }
            } else { Some(Value::Object(risunest_ir::OwnedVec::new(budget)?)) };
            if let Some(mut parsed) = parsed {
                // A JSON escape can hide a match in the argument string. Only rewrite changed arguments.
                if self.reply_filter.value(&mut parsed, budget)? {
                    let safe = json::stringify(&parsed, budget)?.ok_or_else(out_of_order)?;
                    if let Some(item) = round.call_items[round.index] {
                        js::set_str(&mut round.items[item], "arguments", J::Str(safe.copy(budget)?), budget)?;
                    }
                    js::set_str(call, "arguments", J::Str(safe), budget)?;
                }
                let name = match js::get(call, "name") { Some(J::Str(name)) => self.options.tool_names.iter().find(|tool| tool.equals(name)), _ => None };
                match name {
                    Some(name) => {
                        let name = name.copy(budget)?;
                        round.name = Some(name.copy(budget)?);
                        self.state = State::Calling(round);
                        return Ok(Step::CallTool(ToolInvocation { name, arguments: parsed }));
                    }
                    None => round.output = Some(match string_of(js::get(call, "name").unwrap_or(&J::Undefined), budget)? {
                        Ok(label) => js::concat(&s("No tool found with name: ", budget)?, &label, budget)?,
                        Err(thrown) => with_error(&thrown, budget)?,
                    }),
                }
            }
            round = self.push_output(round, budget)?;
        }
        let codes: Vec<&Text> = round.codes.iter().collect();
        let codes = js::join(&codes, "\n\n", budget)?;
        let lead = if round.text.len_units() != 0 && !self.options.simplified_tool_use { Some(&round.text) } else { None };
        let parts: Vec<&Text> = lead.into_iter().chain(Some(&codes).filter(|codes| codes.len_units() != 0)).collect();
        let call_prefix = js::join(&parts, "\n\n", budget)?;
        push_tool_outputs(&mut self.request, round.items, self.stream, budget)?;
        if !self.stream {
            self.waiting.push((call_prefix, 1));
            return self.send(budget);
        }
        if self.prefix.len_units() != 0 && call_prefix.len_units() != 0 { self.prefix.append(&s("\n\n", budget)?)?; }
        self.prefix.append(&call_prefix)?;
        self.waiting.push((s("", budget)?, 1));
        if self.prefix.len_units() == 0 { self.state = State::Opening; return Ok(Step::Send); }
        self.state = State::Prefixed;
        Ok(Step::Show(self.prefix.copy(budget)?))
    }

    /// The `function_call_output` of the call in progress.
    fn push_output(&mut self, mut round: Round, budget: &Budget) -> Result<Round, BuildError> {
        let call = &round.calls[round.index];
        let mut item = js::new_object();
        js::set_str(&mut item, "type", J::Str(s("function_call_output", budget)?), budget)?;
        js::set_str(&mut item, "call_id", js::clone_j(js::get(call, "call_id").unwrap_or(&J::Undefined), budget)?, budget)?;
        js::set_str(&mut item, "output", J::Str(round.output.take().ok_or_else(out_of_order)?), budget)?;
        round.items.push(item);
        round.index += 1;
        round.name = None;
        Ok(round)
    }

    fn finish_call(&mut self, round: Round, budget: &Budget) -> Result<Step, BuildError> {
        let round = self.push_output(round, budget)?;
        self.answer(round, budget)
    }

    /// A buffered result for the innermost request in flight: retried, or the result of the round that asked for it.
    fn settle(&mut self, mut result: ResponsesOutcome, mut failure: Option<ProviderFailure>, budget: &Budget) -> Result<Step, BuildError> {
        loop {
            let Some((_, attempt)) = self.waiting.last_mut() else {
                return Ok(Step::Done(match result {
                    ResponsesOutcome::Success(text) => Outcome::Success(text),
                    ResponsesOutcome::Fail(text) => Outcome::Fail { text, failure, server_error: None },
                }));
            };
            // A stopped request cannot send again, even when an outer round has retries left.
            if !self.aborted && matches!(result, ResponsesOutcome::Fail(_)) && f64::from(*attempt) <= self.options.request_retries {
                *attempt += 1;
                return self.send(budget);
            }
            let (prefix, _) = self.waiting.pop().ok_or_else(out_of_order)?;
            if let ResponsesOutcome::Success(rest) = &result {
                let joined = if prefix.len_units() == 0 { rest.copy(budget)? } else { js::join(&[&prefix, rest], "\n\n", budget)? };
                result = ResponsesOutcome::Success(joined);
                failure = None;
            }
        }
    }

    fn opened(&mut self, status: u16, content_type: Option<&Text>, budget: &Budget) -> Result<Step, BuildError> {
        let event_stream = content_type.is_some_and(|value| js::find_units(&js::units(value), &js::utf16("text/event-stream"), 0).is_some());
        let ok = status == 200 && event_stream;
        let Some((_, attempt)) = self.waiting.last_mut() else {
            self.state = if ok { State::Reading } else { State::Body { status } };
            return Ok(if ok { Step::Read } else { Step::ReadBody });
        };
        if !ok {
            if f64::from(*attempt) <= self.options.request_retries {
                *attempt += 1;
                self.state = State::Opening;
                return Ok(Step::Send);
            }
            self.state = State::Closing;
            return Ok(Step::Alert(s(FOLLOW_UP_FAILED, budget)?));
        }
        self.waiting.pop();
        if let Some(reason) = self.session.finish_reason() { self.finish = Some(reason.copy(budget)?); }
        self.session = StreamSession::new(self.options.extract_json.as_ref().map(|text| text.copy(budget)).transpose()?);
        self.last_shown = s("", budget)?;
        self.state = State::Reading;
        Ok(Step::Read)
    }

    fn prefixed(&self, snapshot: &Text, budget: &Budget) -> Result<Text, Error> {
        if self.prefix.len_units() == 0 { snapshot.copy(budget) } else { js::join(&[&self.prefix, snapshot], "\n\n", budget) }
    }

    /// Shows the next pending snapshot, or reads on; at the end of the body, runs the tools the last snapshot carried.
    fn show(&mut self, ended: bool, budget: &Budget) -> Result<Step, BuildError> {
        if let Some(snapshot) = self.pending.pop_front() {
            let shown = self.prefixed(&snapshot, budget)?;
            self.last_shown = snapshot;
            self.state = State::Showing { ended };
            return Ok(Step::Show(shown));
        }
        if !ended { self.state = State::Reading; return Ok(Step::Read); }
        let calls = self.session.last_calls(budget)?;
        if calls.is_empty() { return Ok(Step::Done(Outcome::Closed)); }
        let mut output = Vec::new();
        for call in &calls {
            let mut item = js::new_object();
            js::set_str(&mut item, "type", J::Str(s("function_call", budget)?), budget)?;
            for key in ["call_id", "name", "arguments"] {
                js::set_str(&mut item, key, js::clone_j(js::get(call, key).unwrap_or(&J::Undefined), budget)?, budget)?;
            }
            js::set_str(&mut item, "status", J::Str(s("completed", budget)?), budget)?;
            output.push(item);
        }
        let text = self.last_shown.copy(budget)?;
        self.begin(text, output, calls, budget)
    }
}

impl ToolLoop for ResponsesToolLoop {
    fn start(&mut self) -> Result<Step, BuildError> {
        if !matches!(self.state, State::Idle) { return Err(out_of_order()); }
        self.state = if self.stream { State::Opening } else { State::Fetching };
        Ok(Step::Send)
    }

    fn resume(&mut self, reply: Reply<'_>, budget: &Budget) -> Result<Step, BuildError> {
        match (std::mem::replace(&mut self.state, State::Done), reply) {
            (State::Fetching, reply) => match Fetched::read(&reply, budget)? {
                Some(fetched) => self.fetched(fetched, budget),
                None => Err(out_of_order()),
            },
            (State::Calling(mut round), Reply::Tool(result)) => {
                match result {
                    Err(error) => round.output = Some(with_error(&error, budget)?),
                    Ok(parts) => {
                        let used = texts(&parts, budget)?;
                        if let Some(first) = used.first() {
                            round.output = Some(first.copy(budget)?);
                            if self.options.remember_tool_usage {
                                let call = &round.calls[round.index];
                                let field = |key: &str| js::get(call, key).map_or(Ok(Value::Undefined), |value| wire::to_value(value, budget));
                                let name = round.name.as_ref().ok_or_else(out_of_order)?.copy(budget)?;
                                let record = ToolCallRecord { id: field("call_id")?, name, arg: field("arguments")?, response: KeptParts::Text };
                                self.state = State::Remembering(round);
                                return Ok(Step::Remember(record));
                            }
                        }
                    }
                }
                self.finish_call(round, budget)
            }
            (State::Remembering(mut round), Reply::Remembered(key)) => {
                match key {
                    Ok(key) => round.codes.push(tool_call_code(&key, round.name.as_ref().ok_or_else(out_of_order)?, budget)?),
                    Err(error) => round.output = Some(with_error(&error, budget)?),
                }
                self.finish_call(round, budget)
            }
            (State::Opening, Reply::Opened { status, content_type }) => self.opened(status, content_type, budget),
            // `fetchNative` threw: the first request throws, a follow-up errors the caller's stream.
            (State::Opening, Reply::Rejected(error)) => {
                let error = error.copy(budget)?;
                Ok(Step::Done(if self.waiting.is_empty() { Outcome::Raised(error) } else { Outcome::Errored(error) }))
            }
            (State::Body { status }, Reply::Body(body)) => {
                let (text, failure) = stream_start_failure(status, body, budget)?;
                Ok(Step::Done(Outcome::Fail { text, failure: Some(failure), server_error: None }))
            }
            (State::Body { .. }, Reply::ReadFailed(error)) => Ok(Step::Done(Outcome::Raised(error.copy(budget)?))),
            (State::Reading, Reply::ReadFailed(error)) => Ok(Step::Done(Outcome::Errored(error.copy(budget)?))),
            (State::Reading, Reply::Chunk(chunk)) => {
                if !self.paced { self.pending.extend(self.session.feed(chunk, budget)?); }
                else if self.session.push(chunk, budget)? { self.pending.push_back(self.session.snapshot(budget)?); }
                self.show(false, budget)
            }
            (State::Reading, Reply::Ended) => {
                let end = if self.paced { self.session.finish_latest(budget)? } else { self.session.finish(budget)? };
                // A paced consumer already has the current snapshot until another data event arrives.
                if !self.paced || end.final_event { self.pending.extend(end.snapshots); }
                else if let Some(last) = end.snapshots.into_iter().next_back() { self.last_shown = last; }
                self.show(true, budget)
            }
            (State::Showing { ended }, Reply::Ack) => self.show(ended, budget),
            (State::Prefixed, Reply::Ack) => { self.state = State::Opening; Ok(Step::Send) }
            (State::Closing, Reply::Ack) => Ok(Step::Done(Outcome::Closed)),
            _ => Err(out_of_order()),
        }
    }

    fn read_chunk(&mut self, chunk: &[u8], budget: &Budget) -> Result<bool, BuildError> {
        if !matches!(self.state, State::Reading) { return Err(out_of_order()); }
        self.session.push(chunk, budget)
    }

    fn stream_text(&self, budget: &Budget) -> Result<Text, BuildError> { Ok(self.prefixed(&self.session.snapshot(budget)?, budget)?) }

    fn finish_reasons(&self) -> Vec<Option<&Text>> {
        // Only a stream says why an answer ended.
        if self.stream { vec![self.session.finish_reason().or(self.finish.as_ref())] } else { Vec::new() }
    }

    fn spec(&self) -> &HttpRequestSpec { &self.request.spec }

    fn abort(&mut self) { self.aborted = true; }
}
