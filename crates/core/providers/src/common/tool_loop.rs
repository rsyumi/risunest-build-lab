//! The tool loop as a sans-IO state machine. A family's machine owns the request body and yields [`Step`]s: send the
//! request it holds, read a stream, call a tool, store a tool call in the chat's tool-call history, show a stream
//! snapshot, raise an alert, or finish. The host performs the step and resumes the machine with the matching
//! [`Reply`]. Tool execution, history storage and id generation stay on the host's side.
//!
//! Every family is driven the same way through [`ToolLoop`]. An `Err` from [`ToolLoop::resume`] is a [`BuildError`] with
//! its usual meaning: a decline before any snapshot is shown or tool runs falls back to the TS path, and
//! [`BuildError::Thrown`] carries the message of an error a reader threw, without its class name.

use super::js;
use super::owner::{response_text, BufferedReply};
use super::tools::ToolResponsePart;
use super::BuildError;
use risunest_ir::provider::{HttpRequestSpec, ProviderFailure};
use risunest_ir::{json, Budget, Error, Text, Value};

type FilterText = dyn Fn(&Text, &Budget) -> Result<Option<Text>, Error> + Send + Sync;

/// A host-supplied filter for provider data retained or dispatched by a tool round.
#[derive(Default)]
pub struct ReplyFilter(Option<Box<FilterText>>);

impl ReplyFilter {
    pub fn new(filter: impl Fn(&Text, &Budget) -> Result<Option<Text>, Error> + Send + Sync + 'static) -> Self {
        Self(Some(Box::new(filter)))
    }

    pub(crate) fn enabled(&self) -> bool { self.0.is_some() }

    pub(crate) fn text(&self, value: &mut Text, budget: &Budget) -> Result<(), BuildError> {
        if let Some(filter) = &self.0 {
            if let Some(replacement) = filter(value, budget)? { *value = replacement; }
        }
        Ok(())
    }

    fn key(filter: &FilterText, name: &Text, budget: &Budget) -> Result<(), BuildError> {
        // Renaming a field can collide with another key or change the call's meaning.
        if filter(name, budget)?.is_some() {
            return Err(BuildError::Fail(js::text("Invalid tool reply key", budget)?));
        }
        Ok(())
    }

    pub(crate) fn json(&self, value: &mut js::J, budget: &Budget) -> Result<(), BuildError> {
        let Some(filter) = self.0.as_deref() else { return Ok(()); };
        budget.work(1)?;
        match value {
            js::J::Str(text) => self.text(text, budget)?,
            js::J::Arr(items) => for item in items { self.json(item, budget)?; },
            js::J::Obj(fields) => for (name, item) in fields {
                Self::key(filter, name, budget)?;
                self.json(item, budget)?;
            },
            _ => {}
        }
        Ok(())
    }

    /// A changed argument must also be replaced in the provider's encoded argument string.
    pub(crate) fn value(&self, value: &mut Value, budget: &Budget) -> Result<bool, BuildError> {
        let Some(filter) = self.0.as_deref() else { return Ok(false); };
        budget.work(1)?;
        let mut changed = false;
        match value {
            Value::Text(text) => if let Some(replacement) = filter(text, budget)? {
                *text = replacement;
                changed = true;
            },
            Value::Array(items) => for item in items.as_mut_slice() { changed |= self.value(item, budget)?; },
            Value::Object(fields) => for (name, item) in fields.as_mut_slice() {
                Self::key(filter, name, budget)?;
                changed |= self.value(item, budget)?;
            },
            _ => {}
        }
        Ok(changed)
    }
}

/// One tool loop, whichever family runs it.
pub trait ToolLoop {
    /// The first step, always [`Step::Send`]. Out of order unless the machine has not started.
    fn start(&mut self) -> Result<Step, BuildError>;
    /// Continues with the host's answer to the last step.
    fn resume(&mut self, reply: Reply<'_>, budget: &Budget) -> Result<Step, BuildError>;
    /// Answers [`Step::Read`] with a chunk and stays at that step, for a caller that shows the text at its own pace:
    /// whether the chunk gave something to show, which [`ToolLoop::stream_text`] builds.
    fn read_chunk(&mut self, _chunk: &[u8], _budget: &Budget) -> Result<bool, BuildError> { Err(out_of_order()) }
    /// The caller's text as of the last chunk read.
    fn stream_text(&self, _budget: &Budget) -> Result<Text, BuildError> { Err(out_of_order()) }
    /// Why the model ended each result of a finished loop, in the order of the results; empty when the family reports none.
    fn finish_reasons(&self) -> Vec<Option<&Text>> { Vec::new() }
    /// The request a [`Step::Send`] sends.
    fn spec(&self) -> &HttpRequestSpec;
    /// The caller's `abortSignal` fired. Replies read from now on see `abortSignal.aborted`.
    fn abort(&mut self);
    /// Whether every send carries the caller's `abortSignal`, so that a send after [`ToolLoop::abort`] is answered
    /// with the [`Reply::Rejected`] `fetch` gives. When false, sends go out without the signal and are answered as usual.
    fn sends_with_signal(&self) -> bool { true }
}

/// `callTool(name, arguments)`.
#[derive(Debug)]
pub struct ToolInvocation {
    pub name: Text,
    pub arguments: Value,
}

/// Which parts of the tool's response the stored record keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeptParts {
    /// Every part the tool returned.
    All,
    /// Only the `text` parts, in order.
    Text,
}

/// `encodeToolCall({ call: { id, name, arg }, response })`. The host stores `{ call: { id, name, arg }, response }`
/// under the record's key in the selected chat's `toolCalls`, with `id` replaced by a fresh `v4()` when it is falsy,
/// and answers [`Reply::Remembered`] with the key.
#[derive(Debug)]
pub struct ToolCallRecord {
    pub id: Value,
    pub name: Text,
    pub arg: Value,
    /// The parts of the response to the tool call this record follows.
    pub response: KeptParts,
}

impl ToolCallRecord {
    /// The key the record is stored under when its id is truthy: `String(id)`. `None` asks for a fresh id.
    pub fn key(&self, budget: &Budget) -> Result<Option<Text>, Error> {
        if !self.id.truthy() { return Ok(None); }
        Ok(Some(self.id.to_text(budget)?))
    }
}

/// What the machine asks the host to do next.
#[derive(Debug)]
pub enum Step {
    /// Send [`ToolLoop::spec`]. A buffered request is answered with [`Reply::Response`], a streamed one with
    /// [`Reply::Opened`]; either with [`Reply::Rejected`] when the send throws.
    Send,
    /// Read the whole body of the stream response that was just opened; answer with [`Reply::Body`] or
    /// [`Reply::ReadFailed`].
    ReadBody,
    /// Read the next chunk of the open stream; answer with [`Reply::Chunk`], [`Reply::Ended`] or [`Reply::ReadFailed`].
    Read,
    /// Run the tool; answer with [`Reply::Tool`].
    CallTool(ToolInvocation),
    /// Store the record; answer with [`Reply::Remembered`].
    Remember(ToolCallRecord),
    /// Enqueue `{"0": text}` on the caller's stream; answer with [`Reply::Ack`].
    Show(Text),
    /// `alertError(text)`; answer with [`Reply::Ack`].
    Alert(Text),
    /// The request is over.
    Done(Outcome),
}

/// The host's answer to the last [`Step`].
pub enum Reply<'a> {
    /// The response to a buffered send: its status and body bytes.
    Response { status: u16, body: &'a [u8] },
    /// The send threw: `String(error)`.
    Rejected(&'a Text),
    /// The response to a streamed send: its status and `Content-Type` header.
    Opened { status: u16, content_type: Option<&'a Text> },
    Body(&'a [u8]),
    Chunk(&'a [u8]),
    Ended,
    /// Reading the body threw: `String(error)`.
    ReadFailed(&'a Text),
    /// The parts `callTool` resolved with, or `String(error)` for what it threw.
    Tool(Result<Vec<ToolResponsePart>, Text>),
    /// The key the record was stored under, or `String(error)` when storing it threw.
    Remembered(Result<Text, Text>),
    Ack,
}

/// How the request ended.
#[derive(Debug)]
pub enum Outcome {
    /// `{ type: 'success', result }`.
    Success(Text),
    /// `{ type: 'multiline', result }`.
    Multiline(Vec<Text>),
    /// `{ type: 'fail', result }`. `server_error` is `failByServerError`, `None` when TS leaves it out.
    Fail { text: Text, failure: Option<ProviderFailure>, server_error: Option<bool> },
    /// The caller's stream closed after its last snapshot.
    Closed,
    /// The caller's stream errored with `String(error)`.
    Errored(Text),
    /// The request rejects with an error that came from the host (a tool or `encodeToolCall` that threw, a send or a
    /// read that threw), as the host gave it: `String(error)`.
    Raised(Text),
}

/// The text `encodeToolCall` returns for a record stored under `key`.
pub fn tool_call_code(key: &Text, name: &Text, budget: &Budget) -> Result<Text, Error> {
    let mut code = js::text("<tool_call>", budget)?;
    code.append(key)?;
    code.append(&Text::from_units(&[0xf100], budget)?)?;
    code.append(name)?;
    code.append(&js::text("</tool_call>\n\n", budget)?)?;
    Ok(code)
}

/// The host answered with a reply the last step did not ask for.
pub(crate) fn out_of_order() -> BuildError { BuildError::Unsupported("tool-loop-reply-out-of-order") }

/// The `text` parts of a tool response.
pub(crate) fn texts(parts: &[ToolResponsePart], budget: &Budget) -> Result<Vec<Text>, Error> {
    parts.iter().filter_map(|part| match part { ToolResponsePart::Text(text) => Some(text.copy(budget)), _ => None }).collect()
}

/// A buffered response as `globalFetch` reports it: the body parsed as JSON, or its text when it is not JSON.
pub(crate) enum Fetched {
    Json { status: u16, data: Value },
    NotJson { status: u16, body: Text },
    /// `fetch` threw.
    Transport(Text),
    /// `{ data: 'aborted' }`: the signal had fired before `globalFetch` was called, so nothing was sent.
    Aborted,
}

impl Fetched {
    /// The reply to a buffered send, or `None` for a reply of another kind.
    pub(crate) fn read(reply: &Reply<'_>, budget: &Budget) -> Result<Option<Self>, Error> {
        Ok(Some(match reply {
            Reply::Response { status, body } => {
                let text = response_text(body, budget)?;
                match json::parse_text(&text, budget) {
                    Ok(data) => Self::Json { status: *status, data },
                    Err(Error::Syntax { .. }) => Self::NotJson { status: *status, body: text },
                    Err(other) => return Err(other),
                }
            }
            Reply::Rejected(error) => Self::Transport(error.copy(budget)?),
            _ => return Ok(None),
        }))
    }

    pub(crate) fn reply(&self) -> BufferedReply<'_> {
        match self {
            Self::Json { status, data } => BufferedReply::Json { status: *status, data },
            Self::NotJson { status, body } => BufferedReply::NotJson { status: *status, body },
            Self::Transport(error) => BufferedReply::Transport { error },
            Self::Aborted => BufferedReply::Aborted,
        }
    }
}
