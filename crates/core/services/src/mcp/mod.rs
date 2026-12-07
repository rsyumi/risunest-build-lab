//! MCP JSON-RPC: the `MCPClient` of `src/ts/process/mcp/mcplib.ts` and the start of a stdio server in
//! `initializeMCPs` (`src/ts/process/mcp/mcp.ts`), as an event-driven core with its own contract rather than an
//! [`exchange`](crate::exchange) machine: an MCP session runs several calls at once, keeps response streams open
//! between calls and answers server pings on them, so one [`Client`] stands for one `MCPClient` and lives as long as
//! the owner keeps that client.
//!
//! The owner feeds [`Event`]s to [`Client::handle`] and carries out the [`Action`]s it returns, in order. Every call
//! the owner starts with [`Event::Start`] ends with exactly one [`Action::Settled`] for its id, possibly much later or
//! never: TS leaves some calls waiting forever (a server that never answers, a stream that ended without the answer,
//! a stdio server that never sends a message without an id after the handshake), and so does the core;
//! [`Client::pending`] names them. When the client stops ([`Stopped`]), the owner ends the calls still pending.
//!
//! Transports, as TS speaks them:
//! - Streamable HTTP (2025-03-26): every message is a `POST` to the URL; a JSON answer is read whole, an event stream
//!   answer stays open and answers the request when a message with its id arrives on any stream of the client. The
//!   `Mcp-Session-Id` of a JSON answer to `initialize` is sent from then on; a `404` while a session is set, or a
//!   `401` while a token is set, ends the session ([`Call::Close`]'s work) and sends the same message again.
//! - HTTP with SSE (2024-11-05), when `initialize` is answered with `404`: a `GET` opens the event stream, whose
//!   `endpoint` event names where every later message is posted; answers arrive on that stream.
//! - Stdio, over a server process the owner spawned and approved: each message is one JSON line written to it, and
//!   [`Event::Stdout`] carries what the process prints. The core never starts, approves or watches the process; it
//!   asks for [`Action::Kill`] when the client is closed.
//!
//! Authorization runs when `initialize` is answered with `401`: a refresh token the owner stores
//! ([`Action::LoadRefresh`]), else the OAuth discovery, client registration and authorization code flow, with the
//! browser ([`Action::OpenUrl`]) and the code prompt ([`Action::Prompt`]) as the owner's steps.
//!
//! Within one event, continuations TS would run per microtask run in the order they were woken, each until it waits
//! for the host again. Requests and timers are numbered from 1 in the order the core creates them. The core reads no
//! clock: the one-second waits of a stdio start are [`Action::StartTimer`]s, and the inactivity window of the native
//! HTTP client is the host's (see [`Action::Send`]).

mod client;
pub(crate) mod oauth;
mod runtime;
#[cfg(test)]
mod contract;
#[cfg(test)]
mod replay;

use crate::exchange::{HttpNeed, ServiceError};
use risunest_ir::rng::Rng;
use risunest_ir::{Budget, Text, Value};

/// A call the owner starts: one `MCPClient` method.
pub enum Call {
    /// `checkHandshake()`, which resolves with the server's `initialize` result. The first Connect of a stdio client
    /// is the start `initializeMCPs` runs once the process is spawned: up to ten pings a second apart until one is
    /// answered, then `checkHandshake()`, with a failure thrown as `Failed to initialize stdio MCP: …`. A later one is
    /// `checkHandshake()` alone, as every later use of the client in TS is.
    Connect,
    /// `getToolList()`: the tools, every page of them, as the server listed them.
    ListTools,
    /// `callTool(name, arguments)`, which resolves with the result's `content` as the server sent it (possibly
    /// `undefined`), or with one text part naming a JSON-RPC error. `None` is an `undefined` argument.
    CallTool { name: Text, arguments: Option<Value> },
    /// `destroy()`: forgets the session, the endpoint and the token, aborts the response streams of `POST` requests,
    /// and for a stdio client asks for [`Action::Kill`]. The tool list and server info stay cached.
    Close,
}

/// What the owner tells the core.
pub enum Event {
    Start { op: u64, call: Call },
    /// The response head of a request. `headers` are names and values in the order the response carried them, each byte
    /// of a value as one character. A status without a body (101, 103, 204, 205, 304) is followed by nothing more.
    Head { request: u64, status: u16, status_text: String, headers: Vec<(String, String)> },
    /// The next bytes of a response body, after content decoding.
    Chunk { request: u64, bytes: Vec<u8> },
    End { request: u64 },
    /// The request failed: before its head, as `fetch` rejects, or while its body was read. `error` is `String(error)`
    /// of what the native client threw.
    Failed { request: u64, error: Text },
    /// A timer started with [`Action::StartTimer`] fired.
    Timer { timer: u64 },
    /// A write ended; `error` is `String(error)` of a failed write.
    Written { write: u64, error: Option<Text> },
    /// The text the user entered in the prompt.
    Answer { prompt: u64, text: Text },
    /// The refresh record stored for this client's URL (`authRefreshes`), `None` when there is none.
    Refresh { load: u64, record: Option<Value> },
    /// Bytes the stdio server printed.
    Stdout { bytes: Vec<u8> },
    /// The stdio server's output ended.
    StdoutClosed,
}

/// How a call ended.
pub enum Outcome {
    /// The value the call resolved with; [`Value::Undefined`] where it resolved with `undefined`.
    Returned(Value),
    /// The call threw: `String(error)`.
    Threw(Text),
}

/// The record `registerRefreshToken` receives, each field as TS read it (possibly [`Value::Undefined`]).
pub struct RefreshRecord {
    pub client_id: Value,
    pub client_secret: Value,
    pub refresh_token: Value,
    pub token_url: Value,
}

/// What the owner does.
pub enum Action {
    /// Send a request with the native HTTP client and answer with [`Event::Head`], then the body as [`Event::Chunk`]s
    /// and [`Event::End`], or with [`Event::Failed`]. A response may stream for as long as the server keeps it open:
    /// an MCP message (`response: Sse`) is passed on as it arrives, an OAuth step (`Buffered`) may come whole.
    /// The host applies the native client's inactivity window (600 s without a head or a body chunk) and answers a
    /// request it releases that way with [`Event::Failed`]: after the head, with `Request cancelled`.
    Send { request: u64, need: HttpNeed },
    /// Cancel the request of a response stream the client kept, which may have ended already. A body the core still
    /// read is ended with `Request cancelled`, as the native client's body stream does, and every later event for the
    /// request is ignored.
    Abort { request: u64 },
    /// Start a timer of `ms` milliseconds and answer with [`Event::Timer`].
    StartTimer { timer: u64, ms: f64 },
    /// Write `bytes` to the stdio server and answer with [`Event::Written`].
    Write { write: u64, bytes: Vec<u8> },
    /// End the stdio server process.
    Kill,
    /// Open `url` in the browser.
    OpenUrl { url: String },
    /// Ask the user for text with `message` and answer with [`Event::Answer`].
    Prompt { prompt: u64, message: &'static str },
    /// Look up the stored refresh record and answer with [`Event::Refresh`].
    LoadRefresh { load: u64 },
    /// Store a refresh record for this client's URL.
    StoreRefresh(RefreshRecord),
    /// A call ended.
    Settled { op: u64, outcome: Outcome },
    /// A promise TS never awaits was rejected: the app reports it as an unhandled rejection.
    Unhandled { error: Text },
}

/// Why [`Client::handle`] stopped the client, with the actions the failing step produced before it, in order. The
/// owner still applies the [`Action::Settled`], [`Action::Unhandled`] and [`Action::StoreRefresh`] among them; the
/// others ask for work whose answer the stopped client no longer takes. [`Client::pending`] then names the calls left
/// without a `Settled`, the one whose failure stopped the client included, and the owner rejects them.
#[derive(Debug)]
pub struct Stopped {
    pub error: ServiceError,
    pub actions: Vec<Action>,
}

/// One MCP client.
pub struct Client {
    runtime: runtime::Runtime,
}

impl Client {
    /// `new MCPClient(url)` for an `http:` or `https:` URL. A URL whose serialization the URL model does not cover is
    /// declined here (`mcp-url-form`), before the client sends anything, so the owner can run that entry on the
    /// TypeScript path; a URL `fetch` refuses is not, and fails each request as TS does.
    pub fn http(url: &Text, rng: Box<dyn Rng + Send>, budget: &Budget) -> Result<Self, ServiceError> {
        Ok(Self { runtime: runtime::Runtime::http(url, rng, budget)? })
    }

    /// The client `initializeMCPs` creates for a spawned stdio server.
    pub fn stdio(rng: Box<dyn Rng + Send>, budget: &Budget) -> Result<Self, ServiceError> {
        Ok(Self { runtime: runtime::Runtime::stdio(rng, budget)? })
    }

    /// Applies one event and returns what the owner does next. Pass the client's budget to every call; its owned
    /// bytes cover what the client keeps between calls. An error stops the client: a budget limit, cancellation, or an
    /// event that answers nothing the core asked for (a protocol error); every later event is refused with
    /// `mcp-stopped`. A URL the URL model does not cover that a call needs after the client's first request (a legacy
    /// `endpoint` with dot segments, an OAuth endpoint or stored `tokenUrl` in such a form) is no error: that call
    /// alone ends with `Threw("Error: mcp-url-form")`, a server ping whose reply would go there gets none, and the
    /// client serves the others. Nothing is ever run again on the TypeScript path once the client has sent a request.
    pub fn handle(&mut self, event: Event, budget: &Budget) -> Result<Vec<Action>, Stopped> {
        self.runtime.handle(event, budget)
    }

    /// The calls started and not yet given their [`Action::Settled`], by id.
    pub fn pending(&self) -> Vec<u64> { self.runtime.pending() }

    /// `this.serverInfo`: the `initialize` result of the latest handshake whose answer had a `serverInfo`, set as soon
    /// as that answer arrives and replaced by a later one; [`Value::Undefined`] before the first.
    pub fn server_info(&self, budget: &Budget) -> Result<Value, ServiceError> { self.runtime.server_info(budget) }
}

const HIDDEN: &str = "<redacted>";

impl std::fmt::Debug for Call {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Call::Connect => formatter.write_str("Connect"),
            Call::ListTools => formatter.write_str("ListTools"),
            Call::CallTool { arguments, .. } => formatter.debug_struct("CallTool").field("name", &HIDDEN).field("arguments", &arguments.as_ref().map(|_| HIDDEN)).finish(),
            Call::Close => formatter.write_str("Close"),
        }
    }
}

impl std::fmt::Debug for Event {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Event::Start { op, call } => formatter.debug_struct("Start").field("op", op).field("call", call).finish(),
            Event::Head { request, status, headers, .. } => {
                let names: Vec<&str> = headers.iter().map(|(name, _)| name.as_str()).collect();
                formatter.debug_struct("Head").field("request", request).field("status", status).field("headers", &names).finish()
            }
            Event::Chunk { request, bytes } => formatter.debug_struct("Chunk").field("request", request).field("bytes", &bytes.len()).finish(),
            Event::End { request } => formatter.debug_struct("End").field("request", request).finish(),
            Event::Failed { request, .. } => formatter.debug_struct("Failed").field("request", request).field("error", &HIDDEN).finish(),
            Event::Timer { timer } => formatter.debug_struct("Timer").field("timer", timer).finish(),
            Event::Written { write, error } => formatter.debug_struct("Written").field("write", write).field("failed", &error.is_some()).finish(),
            Event::Answer { prompt, .. } => formatter.debug_struct("Answer").field("prompt", prompt).field("text", &HIDDEN).finish(),
            Event::Refresh { load, record } => formatter.debug_struct("Refresh").field("load", load).field("record", &record.as_ref().map(|_| HIDDEN)).finish(),
            Event::Stdout { bytes } => formatter.debug_struct("Stdout").field("bytes", &bytes.len()).finish(),
            Event::StdoutClosed => formatter.write_str("StdoutClosed"),
        }
    }
}

impl std::fmt::Debug for Outcome {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Outcome::Returned(_) => formatter.write_str("Returned(<redacted>)"),
            Outcome::Threw(_) => formatter.write_str("Threw(<redacted>)"),
        }
    }
}

impl std::fmt::Debug for RefreshRecord {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { formatter.write_str("RefreshRecord(<redacted>)") }
}

impl std::fmt::Debug for Action {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Action::Send { request, need } => formatter.debug_struct("Send").field("request", request).field("need", need).finish(),
            Action::Abort { request } => formatter.debug_struct("Abort").field("request", request).finish(),
            Action::StartTimer { timer, ms } => formatter.debug_struct("StartTimer").field("timer", timer).field("ms", ms).finish(),
            Action::Write { write, bytes } => formatter.debug_struct("Write").field("write", write).field("bytes", &bytes.len()).finish(),
            Action::Kill => formatter.write_str("Kill"),
            Action::OpenUrl { .. } => formatter.debug_struct("OpenUrl").field("url", &HIDDEN).finish(),
            Action::Prompt { prompt, message } => formatter.debug_struct("Prompt").field("prompt", prompt).field("message", message).finish(),
            Action::LoadRefresh { load } => formatter.debug_struct("LoadRefresh").field("load", load).finish(),
            Action::StoreRefresh(record) => formatter.debug_tuple("StoreRefresh").field(record).finish(),
            Action::Settled { op, outcome } => formatter.debug_struct("Settled").field("op", op).field("outcome", outcome).finish(),
            Action::Unhandled { .. } => formatter.debug_struct("Unhandled").field("error", &HIDDEN).finish(),
        }
    }
}
