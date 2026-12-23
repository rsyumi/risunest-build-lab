//! One MCP client and the work it asks of the host. The client and its budget live on this task alone, which
//! takes one message at a time.

use super::http::{self, Http, Transfer};
use super::page::{PageQueue, PageRequest};
use risunest_ir::{json, Budget, Text, Value};
use risunest_services::exchange::ServiceError;
use risunest_services::mcp::{Action, Call, Client, Event, Outcome, RefreshRecord, Stopped};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio::task::AbortHandle;

/// Messages waiting for the client. A request whose body arrives faster than the client reads it waits for room.
pub(super) const INBOX: usize = 64;
/// `setTimeout`'s largest delay.
const MAX_TIMER_MS: f64 = 2_147_483_647.0;

/// A call the owner starts. `CallTool` holds `{"name": …, "arguments": …}` as JSON, `arguments` absent where it is
/// `undefined`.
pub(crate) enum StartCall {
    /// `login`: whether the handshake may ask the user to log in.
    Connect { login: bool },
    ListTools,
    CallTool(String),
    Close,
}

/// How a call ended. Values are JSON texts: `value` absent where the call returned `undefined`, `error` the JSON string
/// of `String(error)`, `server_info` the client's `serverInfo` after the call, absent while it is `undefined`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Reply {
    Returned { value: Option<String>, server_info: Option<String> },
    Threw { error: String, server_info: Option<String> },
    /// The owner could not run or answer the call: `message` is the `Error` message the page throws.
    Failed { message: String },
}

pub(super) enum Msg {
    Start { call: StartCall, reply: oneshot::Sender<Reply> },
    Http { request: u64, transfer: Transfer },
    #[cfg(desktop)]
    Stdout(Vec<u8>),
    #[cfg(desktop)]
    Written { write: u64, failed: bool },
    Timer { timer: u64 },
    /// The prompt's answer as a JSON string; `None` where the page had none.
    Answer { prompt: u64, text: Option<String> },
    /// The stored refresh record as JSON; `None` where there is none.
    Refresh { load: u64, record: Option<String> },
    /// The registry forgot the client: it ends once no call is pending.
    Detach,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Task {
    Request(u64),
    Timer(u64),
    Prompt(u64),
    Load(u64),
}

/// What the client shares with the rest of the owner.
pub(super) struct Links {
    pub(super) http: Arc<Result<Http, String>>,
    pub(super) page: Arc<PageQueue>,
    /// Held while the user logs in to one server.
    pub(super) login: Arc<Mutex<()>>,
    /// Whether the client has a session.
    pub(super) session: Arc<AtomicBool>,
}

pub(super) struct Actor {
    client: Client,
    budget: Budget,
    entry: String,
    inbox: mpsc::Receiver<Msg>,
    out: mpsc::WeakSender<Msg>,
    links: Links,
    #[cfg(desktop)]
    process: Option<super::stdio::Process>,
    ops: HashMap<u64, oneshot::Sender<Reply>>,
    last_op: u64,
    /// The Connect calls that may ask the user to log in.
    logins: HashSet<u64>,
    /// The page of a login, which opens together with its prompt.
    login_url: Option<String>,
    closed: Arc<AtomicBool>,
    tasks: HashMap<Task, AbortHandle>,
    detached: bool,
    on_exit: Option<Box<dyn FnOnce() + Send>>,
}

/// Starts the interval of one message on the client's one budget: work and JSON values count again, owned bytes stay.
/// Every message the client takes passes here first.
fn begin_event(budget: &mut Budget) -> Result<(), risunest_ir::Error> { budget.restart_interval() }

/// The text of a stopped client's code.
pub(super) fn code(error: &ServiceError) -> String {
    match error {
        ServiceError::Unsupported(code) | ServiceError::Protocol(code) => (*code).to_owned(),
        ServiceError::Cancelled => "cancelled".to_owned(),
        ServiceError::Limit(risunest_ir::Error::Limit(code)) => (*code).to_owned(),
        other => format!("{other:?}"),
    }
}

fn json_text(value: &Value, budget: &Budget) -> Result<Option<String>, ServiceError> {
    // `stringify` writes UTF-8 and escapes a lone surrogate, so its text is always Unicode.
    Ok(json::stringify(value, budget)?.and_then(|text| text.as_unicode().map(str::to_owned)))
}

/// What the error of a local server may say: the texts of the client itself, never what the server sent.
#[cfg(desktop)]
const STDIO_ERRORS: [&str; 7] = [
    "Error: Failed to initialize stdio MCP: MCP Handshake Failed",
    "Error: Failed to initialize stdio MCP: Error: MCP write failed",
    "Error: Failed to initialize stdio MCP: Error: Failed to send stdio MCP request",
    "Error: Failed to initialize stdio MCP: Error: Failed to send stdio MCP notification",
    "Error: Failed to send stdio MCP request",
    "Error: MCP Server does not support tools",
    "Error: MCP client stopped",
];

#[cfg(desktop)]
pub(super) fn stdio_error(error: &str) -> Option<&'static str> { STDIO_ERRORS.into_iter().find(|text| *text == error) }

impl Actor {
    pub(super) fn new(client: Client, budget: Budget, entry: String, inbox: mpsc::Receiver<Msg>, out: mpsc::WeakSender<Msg>,
        links: Links, on_exit: Box<dyn FnOnce() + Send>) -> Self {
        Self { client, budget, entry, inbox, out, links, ops: HashMap::new(), last_op: 0, logins: HashSet::new(), login_url: None,
            closed: Arc::default(), tasks: HashMap::new(), detached: false,
            #[cfg(desktop)]
            process: None,
            on_exit: Some(on_exit) }
    }

    #[cfg(desktop)]
    pub(super) fn with_stdio(mut self, process: super::stdio::Process) -> Self {
        self.process = Some(process);
        self
    }

    pub(super) async fn run(mut self) {
        while let Some(message) = self.inbox.recv().await {
            if !self.step(message) { return; }
        }
    }

    /// Applies one message; `false` once the client is done.
    fn step(&mut self, message: Msg) -> bool {
        if let Err(error) = begin_event(&mut self.budget) { return self.stop(error.into(), Vec::new()); }
        let event = match self.event(message) {
            Ok(Some(event)) => event,
            Ok(None) => return self.live(),
            Err(error) => return self.stop(error, Vec::new()),
        };
        // The core can settle a call on the last line, or reject the initial ping on a failed write.
        // Process those replies before ending every call the transport can no longer answer.
        let mut end = match &event {
            Event::StdoutClosed => Some(ServiceError::Protocol("mcp-stdio-closed")),
            Event::Written { error: Some(_), .. } => Some(ServiceError::Protocol("mcp-stdio-write")),
            _ => None,
        };
        let actions = match self.client.handle(event, &self.budget) {
            Ok(actions) => actions,
            Err(Stopped { error, actions }) => return self.stop(error, actions),
        };
        // A waiting caller learns of its result after this, so what it reads then is current.
        self.links.session.store(self.client.initialized(), Ordering::Release);
        for action in actions {
            if end.is_some() {
                self.settle_only(action);
            } else if let Err(error) = self.apply(action) {
                end = Some(error);
            }
        }
        if let Some(error) = end { return self.stop(error, Vec::new()); }
        self.live()
    }

    fn live(&self) -> bool { !(self.detached && self.ops.is_empty()) }

    fn event(&mut self, message: Msg) -> Result<Option<Event>, ServiceError> {
        let budget = &self.budget;
        Ok(Some(match message {
            Msg::Start { call, reply } => {
                let mut login = false;
                let call = match call {
                    StartCall::Connect { login: allowed } => {
                        login = allowed;
                        Call::Connect
                    }
                    StartCall::ListTools => Call::ListTools,
                    StartCall::Close => {
                        self.closed.store(true, Ordering::Release);
                        Call::Close
                    }
                    StartCall::CallTool(json) => match tool_call(&json, budget) {
                        Ok(call) => call,
                        Err(message) => {
                            let _ = reply.send(Reply::Failed { message });
                            return Ok(None);
                        }
                    },
                };
                self.last_op += 1;
                self.ops.insert(self.last_op, reply);
                if login {
                    self.logins.insert(self.last_op);
                    self.client.set_may_login(true);
                }
                Event::Start { op: self.last_op, call }
            }
            Msg::Http { request, transfer } => match transfer {
                Transfer::Head { status, status_text, headers } => Event::Head { request, status, status_text, headers },
                Transfer::Chunk(bytes) => Event::Chunk { request, bytes },
                Transfer::End => {
                    self.tasks.remove(&Task::Request(request));
                    Event::End { request }
                }
                Transfer::Failed(error) => {
                    self.tasks.remove(&Task::Request(request));
                    Event::Failed { request, error: Text::from_str(&error, budget)? }
                }
            },
            #[cfg(desktop)]
            Msg::Stdout(bytes) if bytes.is_empty() => Event::StdoutClosed,
            #[cfg(desktop)]
            Msg::Stdout(bytes) => Event::Stdout { bytes },
            #[cfg(desktop)]
            Msg::Written { write, failed } => Event::Written {
                write, error: if failed { Some(Text::from_str("Error: MCP write failed", budget)?) } else { None },
            },
            Msg::Timer { timer } => {
                self.tasks.remove(&Task::Timer(timer));
                Event::Timer { timer }
            }
            Msg::Answer { prompt, text } => {
                self.tasks.remove(&Task::Prompt(prompt));
                let text = match text.map(|text| json::parse_json(&text, budget)).transpose()? {
                    Some(Value::Text(text)) => text,
                    _ => Text::from_str("", budget)?,
                };
                Event::Answer { prompt, text }
            }
            Msg::Refresh { load, record } => {
                self.tasks.remove(&Task::Load(load));
                let record = record.map(|record| json::parse_json(&record, budget)).transpose()?
                    .filter(|record| !matches!(record, Value::Null | Value::Undefined));
                Event::Refresh { load, record }
            }
            Msg::Detach => {
                #[cfg(desktop)]
                if self.process.is_some() { return Err(ServiceError::Protocol("mcp-stdio-closed")); }
                self.detached = true;
                return Ok(None);
            }
        }))
    }

    fn spawn(&mut self, task: Task, work: impl std::future::Future<Output = ()> + Send + 'static) {
        let handle = tokio::spawn(work).abort_handle();
        if let Some(previous) = self.tasks.insert(task, handle) { previous.abort(); }
    }

    fn apply(&mut self, action: Action) -> Result<(), ServiceError> {
        let Some(out) = self.out.upgrade() else {
            self.settle_only(action);
            return Ok(());
        };
        match action {
            Action::Send { request, need } => {
                let work = http::run(self.links.http.clone(), request, need, out);
                self.spawn(Task::Request(request), work);
            }
            Action::Abort { request } => {
                if let Some(task) = self.tasks.remove(&Task::Request(request)) { task.abort(); }
            }
            Action::StartTimer { timer, ms } => {
                let ms = if ms.is_finite() && ms > 0.0 { ms.min(MAX_TIMER_MS) } else { 0.0 };
                self.spawn(Task::Timer(timer), async move {
                    tokio::time::sleep(Duration::from_secs_f64(ms / 1000.0)).await;
                    let _ = out.send(Msg::Timer { timer }).await;
                });
            }
            #[cfg(desktop)]
            Action::Write { write, bytes } => {
                let process = self.process.as_ref().ok_or(ServiceError::Protocol("mcp-not-stdio"))?;
                process.write(write, bytes, &self.budget)?;
            }
            Action::Kill => return Err(ServiceError::Protocol("mcp-stdio-closed")),
            Action::OpenUrl { url } => self.login_url = Some(url),
            Action::Prompt { prompt, message } => {
                let url = self.login_url.take();
                let (page, login, closed) = (self.links.page.clone(), self.links.login.clone(), self.closed.clone());
                self.spawn(Task::Prompt(prompt), async move {
                    let _turn = login.lock().await;
                    let mut text = None;
                    // A client closed while it waited for its turn asks nothing.
                    if !closed.load(Ordering::Acquire) {
                        if let Some(url) = url { page.post(PageRequest::OpenUrl { url }); }
                        let Ok(answer) = page.ask(PageRequest::Prompt { message }).await else { return };
                        text = answer;
                    }
                    let _ = out.send(Msg::Answer { prompt, text }).await;
                });
            }
            Action::LoadRefresh { load } => {
                let answer = self.links.page.ask(PageRequest::LoadRefresh { entry: self.entry.clone() });
                self.spawn(Task::Load(load), async move {
                    if let Ok(record) = answer.await { let _ = out.send(Msg::Refresh { load, record }).await; }
                });
            }
            other => self.settle_only(other),
        }
        Ok(())
    }

    /// The actions a stopped client still has applied: results and stored refresh records.
    fn settle_only(&mut self, action: Action) {
        match action {
            Action::Settled { op, outcome } => {
                if self.logins.remove(&op) { self.client.set_may_login(!self.logins.is_empty()); }
                let Some(reply) = self.ops.remove(&op) else { return };
                let _ = reply.send(self.reply(outcome).unwrap_or_else(|error| Reply::Failed { message: format!("MCP result refused: {}", code(&error)) }));
            }
            Action::StoreRefresh(record) => match refresh_json(record, &self.budget) {
                Ok(record) => self.links.page.post(PageRequest::StoreRefresh { entry: self.entry.clone(), record }),
                Err(error) => crate::nlog!("error", "MCP refresh record not stored: {}", code(&error)),
            },
            _ => {}
        }
    }

    fn reply(&self, outcome: Outcome) -> Result<Reply, ServiceError> {
        #[cfg(desktop)]
        if let (Some(_), Outcome::Threw(error)) = (&self.process, &outcome) {
            let error = String::from_utf16_lossy(&error.units().collect::<Vec<_>>());
            let message = stdio_error(&error).unwrap_or("Error: MCP request failed");
            return Ok(Reply::Threw { error: format!("\"{message}\""), server_info: None });
        }
        let server_info = json_text(&self.client.server_info(&self.budget)?, &self.budget)?;
        Ok(match outcome {
            Outcome::Returned(value) => Reply::Returned { value: json_text(&value, &self.budget)?, server_info },
            Outcome::Threw(error) => Reply::Threw {
                error: json_text(&Value::Text(error), &self.budget)?.ok_or(ServiceError::Protocol("mcp-error-text"))?,
                server_info,
            },
        })
    }

    fn stop(&mut self, error: ServiceError, actions: Vec<Action>) -> bool {
        for action in actions { self.settle_only(action); }
        let message = format!("MCP client stopped: {}", code(&error));
        for (_, reply) in self.ops.drain() { let _ = reply.send(Reply::Failed { message: message.clone() }); }
        false
    }
}

impl Drop for Actor {
    fn drop(&mut self) {
        #[cfg(desktop)]
        drop(self.process.take());
        for (_, task) in self.tasks.drain() { task.abort(); }
        if let Some(on_exit) = self.on_exit.take() { on_exit(); }
    }
}

/// `{"name": …, "arguments": …}` as [`Call::CallTool`].
fn tool_call(json: &str, budget: &Budget) -> Result<Call, String> {
    let refused = |error: risunest_ir::Error| format!("MCP call refused: {}", code(&ServiceError::from(error)));
    let mut value = json::parse_json(json, budget).map_err(refused)?;
    let Some(Value::Text(name)) = value.take(b"name", budget).map_err(refused)? else {
        return Err("MCP call refused: name".to_owned());
    };
    let arguments = value.take(b"arguments", budget).map_err(refused)?;
    Ok(Call::CallTool { name, arguments })
}

/// The record `registerRefreshToken` receives, as JSON: the fields TS reads, in its order, an `undefined` one left out.
fn refresh_json(record: RefreshRecord, budget: &Budget) -> Result<String, ServiceError> {
    let RefreshRecord { client_id, client_secret, refresh_token, token_url } = record;
    let mut json = String::from("{");
    for (name, value) in [("clientId", client_id), ("clientSecret", client_secret), ("refreshToken", refresh_token), ("tokenUrl", token_url)] {
        let Some(value) = json_text(&value, budget)? else { continue };
        if json.len() > 1 { json.push(','); }
        json.push('"');
        json.push_str(name);
        json.push_str("\":");
        json.push_str(&value);
    }
    json.push('}');
    Ok(json)
}
