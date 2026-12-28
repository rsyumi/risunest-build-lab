//! The tool loop of `requestHTTPOpenAI` and `wrapToolStream` (`openAI/requests.ts`) as a
//! [`crate::common::tool_loop`] machine. Every round runs the model's calls in order, appends the assistant message
//! and one `tool` message per answered call to the same body, and sends it again. A failed follow-up is sent again
//! while `attempt <= db.requestRetrys`, counted per round; nothing else bounds the number of rounds.

use super::js::{self, J};
use super::owner::{compose_tool_round, finish_call, finish_encode, parse_call_arguments, prepare_call, prepare_calls, read_buffered, stream_start_failure, CallStart, RoundReplies, ToolRun};
use super::request::BuiltRequest;
use super::response::{AssistantMessage, Buffered, ParseContext, ToolCallEntry, ToolCalls};
use super::stream::{stream_start, SessionOptions, StreamContext, StreamEnd, StreamSession, StreamStart, StreamToolRound};
use super::BuildError;
use crate::common::tool_loop::{out_of_order, texts, tool_call_code, Fetched, KeptParts, Outcome, Reply, ReplyFilter, Step, ToolCallRecord, ToolInvocation, ToolLoop};
use crate::common::wire;
use risunest_ir::provider::{HttpRequestSpec, LlmFlag, ProviderFailure};
use risunest_ir::{Budget, Error, Text, Value};
use std::collections::VecDeque;

const FOLLOW_UP_FAILED: &str = "Failed to fetch model response after tool execution";

/// What the machine reads from the request arguments and the database.
#[derive(Debug)]
pub struct ChatLoopOptions {
    /// One slot per entry of `arg.tools`. A non-string name cannot match a text call, but still counts as listed.
    pub tool_names: Vec<Option<Text>>,
    /// `arg.rememberToolUsage`.
    pub remember_tool_usage: bool,
    /// `db.simplifiedToolUse`.
    pub simplified_tool_use: bool,
    /// `db.requestRetrys`.
    pub request_retries: f64,
    pub flags: Vec<LlmFlag>,
    pub multi_gen: bool,
    /// `arg.extractJson` when JSON extraction applies.
    pub extract_json: Option<Text>,
    /// `language.errors.httpError`.
    pub http_error_prefix: Text,
    /// `db.deepseekThinkingType === 'enabled'`.
    pub deepseek_thinking_enabled: bool,
}

enum Round {
    Buffered(ToolCalls),
    Stream(StreamToolRound),
}

impl Round {
    fn calls(&self) -> &[ToolCallEntry] { match self { Self::Buffered(round) => &round.calls, Self::Stream(round) => &round.calls } }
    fn assistant(&self) -> &AssistantMessage { match self { Self::Buffered(round) => &round.assistant, Self::Stream(round) => &round.assistant } }

    fn prepare(&mut self, filter: &ReplyFilter, names: &[Option<&Text>], budget: &Budget) -> Result<Vec<CallStart>, BuildError> {
        if !filter.enabled() { return prepare_calls(self.calls(), names, budget); }
        // The follow-up retains the full assistant message, including calls skipped by the executor.
        let streamed = matches!(self, Self::Stream(_));
        let (text, assistant, calls) = match self {
            Self::Buffered(round) => {
                let text = match &mut round.text { Ok(text) | Err(text) => text };
                (text, &mut round.assistant.0, &mut round.calls)
            }
            Self::Stream(round) => (&mut round.content, &mut round.assistant.0, &mut round.calls),
        };
        filter.text(text, budget)?;
        let Some(J::Arr(entries)) = js::get_mut(assistant, "tool_calls") else { return Err(out_of_order()) };
        let mut starts = Vec::with_capacity(calls.len());
        let mut calls = calls.iter_mut();
        for entry in entries {
            let Some(function) = js::get_mut(entry, "function") else { continue };
            let named = js::get(function, "name").is_some_and(js::truthy);
            let Some(J::Str(raw)) = js::get_mut(function, "arguments") else { continue };
            // Escaped credentials can be present even on an unlisted or unnamed call.
            let mut parsed = parse_call_arguments(raw, budget)?;
            if let Some(value) = &mut parsed {
                if filter.value(value, budget)? {
                    *raw = risunest_ir::json::stringify(value, budget)?.ok_or_else(out_of_order)?;
                }
            }
            // Only these entries have a parallel ToolCallEntry in the decoder's original order.
            if !named || (streamed && raw.len_units() == 0) { continue; }
            let call = calls.next().ok_or_else(out_of_order)?;
            filter.json(&mut call.id, budget)?;
            filter.json(&mut call.name, budget)?;
            if !call.arguments.equals(raw) { call.arguments = raw.copy(budget)?; }
            filter.text(&mut call.arguments, budget)?;
            starts.push(prepare_call(call, parsed, names, budget)?);
        }
        if calls.next().is_some() { return Err(out_of_order()); }
        filter.json(assistant, budget)?;
        Ok(starts)
    }
}

/// A round whose calls are being answered.
struct Active {
    round: Round,
    /// What each call left to answer needs, in call order.
    starts: VecDeque<CallStart>,
    /// The call the front of `starts` belongs to.
    index: usize,
    output: RoundReplies,
    /// The tool name of the call waiting for its tool or its record.
    name: Option<Text>,
}

/// A round whose follow-up request is in flight.
struct Waiting {
    round: Round,
    codes: Vec<Text>,
    attempt: u32,
}

enum State {
    Idle,
    Fetching,
    Calling(Active),
    Remembering(Active),
    /// The alert for a failed follow-up is shown; the round then resolves to this result.
    Alerting(Buffered),
    Opening,
    Body { status: u16 },
    Reading,
    Showing,
    /// The text that the end of the body completed is shown.
    Ending,
    Closing,
    Done,
}

/// The machine for one `requestHTTPOpenAI` or `wrapToolStream` call.
pub struct ChatToolLoop {
    request: BuiltRequest,
    options: ChatLoopOptions,
    session: Option<StreamSession>,
    /// The finish reasons of the last buffered reply. A failed one has none, and the round it ends keeps it that way.
    finish: Vec<Option<Text>>,
    reply_filter: ReplyFilter,
    /// Rounds whose follow-up is in flight, innermost last. A stream has at most one.
    waiting: Vec<Waiting>,
    aborted: bool,
    state: State,
}

impl ChatToolLoop {
    /// A buffered request: each [`Step::Send`] is answered with [`Reply::Response`].
    pub fn buffered(request: BuiltRequest, options: ChatLoopOptions) -> Self {
        Self { request, options, reply_filter: ReplyFilter::default(), session: None, finish: Vec::new(), waiting: Vec::new(), aborted: false, state: State::Idle }
    }

    /// A streamed request: each [`Step::Send`] is answered with [`Reply::Opened`].
    pub fn streaming(request: BuiltRequest, options: ChatLoopOptions, budget: &Budget) -> Result<Self, Error> {
        let context = StreamContext { flags: options.flags.clone(), multi_gen: options.multi_gen, extract_json: options.extract_json.as_ref().map(|text| text.copy(budget)).transpose()? };
        let session = StreamSession::new(context, SessionOptions { simplified_tool_use: options.simplified_tool_use, deepseek_thinking_enabled: options.deepseek_thinking_enabled }, budget)?;
        Ok(Self { request, options, reply_filter: ReplyFilter::default(), session: Some(session), finish: Vec::new(), waiting: Vec::new(), aborted: false, state: State::Idle })
    }

    pub fn set_reply_filter(&mut self, filter: ReplyFilter) { self.reply_filter = filter; }

    /// The request a [`Step::Send`] sends.
    pub fn request(&self) -> &BuiltRequest { &self.request }

    /// In-place interceptor edits survive into the next attempt and round. A replacement only affects the wire.
    pub fn retain_body(&mut self, body: &Value, budget: &Budget) -> Result<(), BuildError> {
        self.request.body = js::from_value(body, budget)?;
        self.request.spec.body = wire::stringify(&self.request.body, budget)?.ok_or(BuildError::Unsupported("undefined-body"))?;
        Ok(())
    }

    /// The next buffered send. `globalFetch` answers `aborted` without sending once the signal has fired.
    fn send(&mut self, budget: &Budget) -> Result<Step, BuildError> {
        if self.aborted && self.session.is_none() { return self.fetched(Fetched::Aborted, budget); }
        self.state = if self.session.is_some() { State::Opening } else { State::Fetching };
        Ok(Step::Send)
    }

    fn fetched(&mut self, fetched: Fetched, budget: &Budget) -> Result<Step, BuildError> {
        let context = ParseContext {
            flags: &self.options.flags, multi_gen: self.options.multi_gen, extract_json: self.options.extract_json.as_ref(), http_error_prefix: &self.options.http_error_prefix,
        };
        let outcome = read_buffered(&fetched.reply(), &context, budget)?;
        self.finish = outcome.finish;
        match outcome.result {
            Buffered::ToolCalls(round) => self.begin(Round::Buffered(round), budget),
            result => self.settle(result, outcome.failure, budget),
        }
    }

    /// Starts a round: every call is prepared before the first tool runs.
    fn begin(&mut self, mut round: Round, budget: &Budget) -> Result<Step, BuildError> {
        if !matches!(js::get(&self.request.body, "messages"), Some(J::Arr(_))) { return Err(BuildError::Unsupported("body-messages")); }
        let names: Vec<Option<&Text>> = self.options.tool_names.iter().map(Option::as_ref).collect();
        let starts = round.prepare(&self.reply_filter, &names, budget)?.into();
        self.answer(Active { round, starts, index: 0, output: RoundReplies::default(), name: None }, budget)
    }

    /// Answers the round's calls from `active.index` on, then sends the follow-up.
    fn answer(&mut self, mut active: Active, budget: &Budget) -> Result<Step, BuildError> {
        while let Some(start) = active.starts.pop_front() {
            match start {
                CallStart::Skip => {}
                CallStart::Answered(reply) => active.output.replies.push(reply),
                CallStart::Run { name, arguments } => {
                    active.name = Some(name.copy(budget)?);
                    self.state = State::Calling(active);
                    return Ok(Step::CallTool(ToolInvocation { name, arguments }));
                }
            }
            active.index += 1;
        }
        self.request.push_tool_round(active.round.assistant(), self.options.simplified_tool_use, &active.output.replies, budget)?;
        self.waiting.push(Waiting { round: active.round, codes: active.output.call_codes, attempt: 1 });
        self.send(budget)
    }

    /// A buffered result for the innermost request in flight: retried, composed into the round that asked for it, or
    /// the outcome.
    fn settle(&mut self, mut result: Buffered, mut failure: Option<ProviderFailure>, budget: &Budget) -> Result<Step, BuildError> {
        loop {
            let Some(parent) = self.waiting.last_mut() else { return Ok(Step::Done(outcome(result, failure)?)) };
            // Once aborted every retry would immediately feed the same failure back into this round.
            if !self.aborted && matches!(result, Buffered::Fail(_)) && f64::from(parent.attempt) <= self.options.request_retries {
                parent.attempt += 1;
                return self.send(budget);
            }
            let Some(Waiting { round: Round::Buffered(round), codes, .. }) = self.waiting.pop() else { return Err(out_of_order()) };
            failure = None;
            let failed = matches!(result, Buffered::Fail(_)) && (self.options.simplified_tool_use || round.text.is_ok());
            result = compose_tool_round(&round, &codes, self.options.simplified_tool_use, result, budget)?;
            if failed {
                self.state = State::Alerting(result);
                return Ok(Step::Alert(js::text(FOLLOW_UP_FAILED, budget)?));
            }
        }
    }

    fn opened(&mut self, status: u16, content_type: Option<&Text>, budget: &Budget) -> Result<Step, BuildError> {
        let Some(waiting) = self.waiting.last_mut() else {
            return Ok(match stream_start(status, content_type, budget)? {
                StreamStart::Accept => { self.state = State::Reading; Step::Read }
                StreamStart::Reject => { self.state = State::Body { status }; Step::ReadBody }
            });
        };
        let start = match stream_start(status, content_type, budget) {
            Ok(start) => start,
            Err(BuildError::Thrown(message)) => return Ok(Step::Done(Outcome::Errored(js::concat(&js::text("TypeError: ", budget)?, &message, budget)?))),
            Err(other) => return Err(other),
        };
        if start == StreamStart::Reject {
            if f64::from(waiting.attempt) <= self.options.request_retries {
                waiting.attempt += 1;
                self.state = State::Opening;
                return Ok(Step::Send);
            }
            self.state = State::Closing;
            return Ok(Step::Alert(js::text(FOLLOW_UP_FAILED, budget)?));
        }
        let Some(Waiting { round: Round::Stream(round), codes, .. }) = self.waiting.pop() else { return Err(out_of_order()) };
        let session = self.session.as_mut().ok_or_else(out_of_order)?;
        let shown = session.continue_after_tools(&round, &codes, budget)?;
        self.state = State::Showing;
        Ok(Step::Show(shown))
    }

    /// The body is over and its last text is shown: the stream closes or its tools run.
    fn ended(&mut self, budget: &Budget) -> Result<Step, BuildError> {
        match self.session.as_mut().ok_or_else(out_of_order)?.finish(budget)? {
            StreamEnd::Complete => Ok(Step::Done(Outcome::Closed)),
            StreamEnd::ToolRound(round) => self.begin(Round::Stream(round), budget),
        }
    }
}

impl ToolLoop for ChatToolLoop {
    fn start(&mut self) -> Result<Step, BuildError> {
        if !matches!(self.state, State::Idle) { return Err(out_of_order()); }
        self.state = if self.session.is_some() { State::Opening } else { State::Fetching };
        Ok(Step::Send)
    }

    fn resume(&mut self, reply: Reply<'_>, budget: &Budget) -> Result<Step, BuildError> {
        match (std::mem::replace(&mut self.state, State::Done), reply) {
            (State::Fetching, reply) => match Fetched::read(&reply, budget)? {
                Some(fetched) => self.fetched(fetched, budget),
                None => Err(out_of_order()),
            },
            (State::Calling(mut active), Reply::Tool(result)) => {
                let ran = match result { Ok(parts) => ToolRun::Texts(texts(&parts, budget)?), Err(error) => ToolRun::Threw(error) };
                let call = &active.round.calls()[active.index];
                match finish_call(call, ran, self.options.remember_tool_usage, &mut active.output, budget)? {
                    Some(_) => {
                        let name = active.name.as_ref().ok_or_else(out_of_order)?.copy(budget)?;
                        let record = ToolCallRecord { id: wire::to_value(&call.id, budget)?, name, arg: Value::Text(call.arguments.copy(budget)?), response: KeptParts::Text };
                        self.state = State::Remembering(active);
                        Ok(Step::Remember(record))
                    }
                    None => { active.index += 1; self.answer(active, budget) }
                }
            }
            (State::Remembering(mut active), Reply::Remembered(key)) => {
                let name = active.name.take().ok_or_else(out_of_order)?;
                let encoded = match key { Ok(key) => Ok(tool_call_code(&key, &name, budget)?), Err(error) => Err(error) };
                finish_encode(&active.round.calls()[active.index], encoded, &mut active.output, budget)?;
                active.index += 1;
                self.answer(active, budget)
            }
            (State::Alerting(result), Reply::Ack) => self.settle(result, None, budget),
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
            (State::Reading, Reply::Chunk(chunk)) => {
                self.state = State::Reading;
                if !self.read_chunk(chunk, budget)? { return Ok(Step::Read); }
                self.state = State::Showing;
                Ok(Step::Show(self.stream_text(budget)?))
            }
            (State::Reading, Reply::Ended) => {
                if !self.session.as_mut().ok_or_else(out_of_order)?.end(budget)? { return self.ended(budget); }
                self.state = State::Ending;
                Ok(Step::Show(self.stream_text(budget)?))
            }
            (State::Ending, Reply::Ack) => self.ended(budget),
            (State::Reading, Reply::ReadFailed(error)) => Ok(Step::Done(Outcome::Errored(error.copy(budget)?))),
            (State::Showing, Reply::Ack) => { self.state = State::Reading; Ok(Step::Read) }
            (State::Closing, Reply::Ack) => Ok(Step::Done(Outcome::Closed)),
            _ => Err(out_of_order()),
        }
    }

    fn read_chunk(&mut self, chunk: &[u8], budget: &Budget) -> Result<bool, BuildError> {
        if !matches!(self.state, State::Reading) { return Err(out_of_order()); }
        self.session.as_mut().ok_or_else(out_of_order)?.push(chunk, budget)
    }

    fn stream_text(&self, budget: &Budget) -> Result<Text, BuildError> { self.session.as_ref().ok_or_else(out_of_order)?.snapshot(budget) }

    fn finish_reasons(&self) -> Vec<Option<&Text>> {
        match &self.session {
            Some(session) => vec![session.finish_reason()],
            None => self.finish.iter().map(Option::as_ref).collect(),
        }
    }

    fn spec(&self) -> &HttpRequestSpec { &self.request.spec }

    fn abort(&mut self) { self.aborted = true; }
}

fn outcome(result: Buffered, failure: Option<ProviderFailure>) -> Result<Outcome, BuildError> {
    Ok(match result {
        Buffered::Success(text) => Outcome::Success(text),
        Buffered::Multiline(items) => Outcome::Multiline(items),
        Buffered::Fail(text) => Outcome::Fail { text, failure, server_error: None },
        Buffered::ToolCalls(_) => return Err(out_of_order()),
    })
}
