//! The tool loop of `requestClaudeHTTP` (`anthropic.ts:1093-1172`) as a [`crate::common::tool_loop`] machine. A
//! buffered response with `tool_use` blocks calls every tool by name in order, appends the blocks to the assistant
//! message and one `tool_result` per call to a new user message, turns streaming off and sends the body again. A tool
//! or `encodeToolCall` that throws ends the request; a failed follow-up is the outcome, without a retry. Streamed
//! responses never run tools.

use super::owner::read_buffered;
use super::request::{check_tool_round, push_tool_round, BuiltRequest, ToolResponsePart};
use super::response::{Buffered, ParseContext, ToolUse};
use super::BuildError;
use crate::common::js::{self, J};
use crate::common::tool_loop::{out_of_order, tool_call_code, Fetched, KeptParts, Outcome, Reply, ReplyFilter, Step, ToolCallRecord, ToolInvocation, ToolLoop};
use crate::common::wire;
use risunest_ir::provider::{HttpRequestSpec, ToolSpec};
use risunest_ir::{Budget, Error, Text, Value};

/// What the machine reads from the request arguments and the database.
#[derive(Debug)]
pub struct ClaudeLoopOptions {
    /// `arg.rememberToolUsage`.
    pub remember_tool_usage: bool,
    /// See [`ParseContext::extract_json`].
    pub extract_json: Option<Text>,
    /// See [`ParseContext::bedrock`].
    pub bedrock: bool,
}

struct Active {
    round: ToolUse,
    results: Vec<Vec<ToolResponsePart>>,
    /// The response of the call waiting for its record.
    pending: Option<Vec<ToolResponsePart>>,
}

enum State {
    Idle,
    Fetching,
    Calling(Active),
    Remembering(Active),
    InvalidJson(u16),
    Done,
}

/// The machine for one `requestClaudeHTTP` call.
pub struct ClaudeToolLoop {
    request: BuiltRequest,
    options: ClaudeLoopOptions,
    listed_names: Option<Vec<Text>>,
    reply_filter: ReplyFilter,
    /// `arg.additionalOutput`: the codes of every remembered call so far, put in front of a successful result.
    additional_output: Text,
    state: State,
}

fn copy_value(value: &Value, budget: &Budget) -> Result<Value, Error> { wire::to_value(&js::from_value(value, budget)?, budget) }

/// `content.id` of the round's `index`-th `tool_use` block.
fn call_id(round: &ToolUse, index: usize, budget: &Budget) -> Result<Value, Error> {
    let block = round.blocks.iter().filter(|block| matches!(js::get(block, "type"), Some(J::Str(kind)) if kind.equals_ascii(b"tool_use"))).nth(index);
    match block.and_then(|block| js::get(block, "id")) { Some(id) => wire::to_value(id, budget), None => Ok(Value::Undefined) }
}

impl ClaudeToolLoop {
    /// Each [`Step::Send`] is answered with [`Reply::Response`].
    pub fn new(request: BuiltRequest, options: ClaudeLoopOptions, budget: &Budget) -> Result<Self, Error> {
        Ok(Self { request, options, listed_names: None, reply_filter: ReplyFilter::default(),
            additional_output: js::text("", budget)?, state: State::Idle })
    }

    /// The request a [`Step::Send`] sends.
    pub fn request(&self) -> &BuiltRequest { &self.request }

    pub fn set_reply_filter(&mut self, filter: ReplyFilter) { self.reply_filter = filter; }

    /// The HTTP status of a malformed response, independent of how the parser renders its error.
    pub fn invalid_json_status(&self) -> Option<u16> {
        match self.state { State::InvalidJson(status) => Some(status), _ => None }
    }

    /// A native executor may only run tools listed for this send. The page also supports call-only entries.
    pub fn restrict_to_listed(&mut self, tools: &[ToolSpec], budget: &Budget) -> Result<(), Error> {
        let mut names = Vec::with_capacity(tools.len());
        for tool in tools {
            if let Value::Text(name) = &tool.name { names.push(name.copy(budget)?); }
        }
        self.listed_names = Some(names);
        Ok(())
    }

    /// Only in-place edits to the original request object carry into the next tool round.
    pub fn retain_body(&mut self, body: &Value, budget: &Budget) -> Result<(), BuildError> {
        self.request.body = js::from_value(body, budget)?;
        self.request.spec.body = wire::stringify(&self.request.body, budget)?.ok_or(BuildError::Unsupported("undefined-body"))?;
        Ok(())
    }

    fn fetched(&mut self, fetched: Fetched, budget: &Budget) -> Result<Step, BuildError> {
        let context = ParseContext { extract_json: self.options.extract_json.as_ref(), additional_output: &self.additional_output, bedrock: self.options.bedrock };
        let outcome = read_buffered(&fetched.reply(), &context, budget);
        if let (Fetched::NotJson { status, .. }, Ok(_) | Err(BuildError::Unsupported(_))) = (&fetched, &outcome) {
            self.state = State::InvalidJson(*status);
        }
        let outcome = outcome?;
        Ok(match outcome.result {
            Buffered::ToolUse(mut round) => {
                check_tool_round(&self.request)?;
                // Follow-ups retain the original blocks, while dispatch and history use the extracted calls.
                for block in &mut round.blocks { self.reply_filter.json(block, budget)?; }
                for call in &mut round.calls {
                    self.reply_filter.text(&mut call.name, budget)?;
                    self.reply_filter.value(&mut call.input, budget)?;
                    if let Some(id) = &mut call.id { self.reply_filter.text(id, budget)?; }
                }
                return self.answer(Active { round, results: Vec::new(), pending: None }, budget);
            }
            Buffered::Success(text) => Step::Done(Outcome::Success(text)),
            Buffered::Fail { text, server_error } => Step::Done(Outcome::Fail { text, failure: outcome.failure, server_error: Some(server_error) }),
        })
    }

    fn answer(&mut self, active: Active, budget: &Budget) -> Result<Step, BuildError> {
        if let Some(call) = active.round.calls.get(active.results.len()) {
            if let Some(names) = &self.listed_names {
                budget.work(names.len())?;
                if !names.iter().any(|name| name.equals(&call.name)) { return Err(BuildError::Unsupported("tool-use-unrequested")); }
            }
            let invocation = ToolInvocation { name: call.name.copy(budget)?, arguments: copy_value(&call.input, budget)? };
            self.state = State::Calling(active);
            return Ok(Step::CallTool(invocation));
        }
        push_tool_round(&mut self.request, &active.round, &active.results, budget)?;
        self.state = State::Fetching;
        Ok(Step::Send)
    }
}

impl ToolLoop for ClaudeToolLoop {
    fn start(&mut self) -> Result<Step, BuildError> {
        if !matches!(self.state, State::Idle) { return Err(out_of_order()); }
        self.state = State::Fetching;
        Ok(Step::Send)
    }

    fn resume(&mut self, reply: Reply<'_>, budget: &Budget) -> Result<Step, BuildError> {
        match (std::mem::replace(&mut self.state, State::Done), reply) {
            (State::Fetching, reply) => match Fetched::read(&reply, budget)? {
                Some(fetched) => self.fetched(fetched, budget),
                None => Err(out_of_order()),
            },
            (State::Calling(mut active), Reply::Tool(result)) => {
                let parts = match result { Ok(parts) => parts, Err(error) => return Ok(Step::Done(Outcome::Raised(error))) };
                if !self.options.remember_tool_usage {
                    active.results.push(parts);
                    return self.answer(active, budget);
                }
                let index = active.results.len();
                let call = &active.round.calls[index];
                let record = ToolCallRecord { id: call_id(&active.round, index, budget)?, name: call.name.copy(budget)?, arg: copy_value(&call.input, budget)?, response: KeptParts::All };
                active.pending = Some(parts);
                self.state = State::Remembering(active);
                Ok(Step::Remember(record))
            }
            (State::Remembering(mut active), Reply::Remembered(key)) => {
                let key = match key { Ok(key) => key, Err(error) => return Ok(Step::Done(Outcome::Raised(error))) };
                let code = tool_call_code(&key, &active.round.calls[active.results.len()].name, budget)?;
                self.additional_output.append(&code)?;
                let parts = active.pending.take().ok_or_else(out_of_order)?;
                active.results.push(parts);
                self.answer(active, budget)
            }
            _ => Err(out_of_order()),
        }
    }

    fn spec(&self) -> &HttpRequestSpec { &self.request.spec }

    /// The buffered `requestClaudeHTTP` neither passes the signal to `globalFetch` nor reads it.
    fn abort(&mut self) {}

    fn sends_with_signal(&self) -> bool { false }
}
