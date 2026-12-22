//! The executor the client's calls run on and the state they share. Each call and each response stream is a task: a
//! future that waits for the host only through the cells and body queues here, so a host event fills a cell, wakes the
//! one task waiting on it, and [`Runtime::run`] polls the woken tasks in wake order until every task waits again.

use super::{client, Action, Event, Outcome, Stopped};
use crate::exchange::{HttpNeed, HttpResponse, ServiceError};
use crate::js::{utf16, Fault, Units};
use risunest_ir::budget::Charge;
use risunest_ir::rng::Rng;
use risunest_ir::{Budget, Error, OwnedVec, Text, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Wake, Waker};

pub(super) type Boxed<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// The statuses whose response has no body.
const NULL_BODY: [u16; 5] = [101, 103, 204, 205, 304];

/// The text the native client's body stream errors with once its request is aborted, and what `fetch` throws for a
/// request aborted before its head.
const CANCELLED: &str = "Request cancelled";
const CANCELLED_FETCH: &str = "Error: Request cancelled";

/// What a call on a destroyed client throws.
pub(super) const STOPPED: &str = "Error: MCP client stopped";

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> { mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) }

/// A message id as `===` and `Set` membership compare it; no JSON value is `NaN`, so the two agree.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum IdKey {
    Undefined,
    Null,
    Bool(bool),
    Number(f64),
    Text(Units),
    /// An object or array, which equals nothing it was not parsed as.
    Object,
}

impl IdKey {
    pub(super) fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Undefined, Self::Undefined) | (Self::Null, Self::Null) => true,
            (Self::Bool(left), Self::Bool(right)) => left == right,
            (Self::Number(left), Self::Number(right)) => left == right,
            (Self::Text(left), Self::Text(right)) => left == right,
            _ => false,
        }
    }

    pub(super) fn of(value: &Value) -> Self {
        match value {
            Value::Undefined => Self::Undefined,
            Value::Null => Self::Null,
            Value::Bool(flag) => Self::Bool(*flag),
            Value::Number(number) => Self::Number(*number),
            Value::Text(text) => Self::Text(text.units().collect()),
            Value::Array(_) | Value::Object(_) => Self::Object,
        }
    }

    /// `message.id` of a message that is not `null`.
    pub(super) fn of_message(message: &Value, budget: &Budget) -> Result<Self, Error> {
        Ok(match message {
            Value::Object(_) => message.get(b"id", budget)?.map_or(Self::Undefined, Self::of),
            _ => Self::Undefined,
        })
    }

    fn bytes(&self) -> usize { 16 + match self { Self::Text(units) => units.len() * 2, _ => 0 } }

    /// The key `sseIdDone` holds the id under; `None` for an object, which no later id equals.
    fn done_key(&self) -> Option<DoneKey> {
        Some(match self {
            Self::Undefined => DoneKey::Undefined,
            Self::Null => DoneKey::Null,
            Self::Bool(flag) => DoneKey::Bool(*flag),
            // SameValueZero: `-0` is `0`, and JSON gives no `NaN`.
            Self::Number(number) => DoneKey::Number(if *number == 0.0 { 0 } else { number.to_bits() }),
            Self::Text(units) => DoneKey::Text(units.clone()),
            Self::Object => return None,
        })
    }
}

/// A member of `sseIdDone`, hashed as `Set` compares it.
#[derive(PartialEq, Eq, Hash)]
pub(super) enum DoneKey {
    Undefined,
    Null,
    Bool(bool),
    Number(u64),
    Text(Units),
}

/// A response head as a task reads it. `headers` carries the head's headers and no body.
pub(super) struct Head {
    pub(super) status_text: Units,
    pub(super) headers: HttpResponse,
}

/// What a host event hands the one task waiting for it.
pub(super) enum Delivery {
    Head(Head),
    /// What the task waits for failed: `String(error)` of what TS throws there.
    Rejected(Units),
    /// The stream that would carry the message ended.
    Closed,
    /// The handshake another call runs ended, with `String(error)` of what it threw.
    Connected(Option<Units>),
    Fired,
    Written(Option<Units>),
    Answer(Units),
    Record(Option<Value>),
    Message(Value),
}

#[derive(Default)]
struct Cell {
    value: Option<Delivery>,
    waker: Option<Waker>,
}

pub(super) enum BodyItem {
    Data(Vec<u8>, Charge),
    End,
    Failed(Units),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Body {
    /// The head has not been read yet.
    Unclaimed,
    Read,
    /// Nobody reads the body; its chunks are dropped.
    Discard,
    /// A status without a body.
    Null,
}

struct Exchange {
    /// The cell the head goes to, until it arrives.
    head: Option<u64>,
    body: Body,
    queue: VecDeque<BodyItem>,
    waker: Option<Waker>,
    /// The host ended the body (or the core aborted it).
    ended: bool,
    /// The reader took the end of the body.
    finished: bool,
    aborted: bool,
}

/// `controller.error(error)`: the chunks the reader has not taken yet are dropped, and its next read fails.
fn error_body(exchange: &mut Exchange, error: Units) {
    exchange.queue.clear();
    exchange.queue.push_back(BodyItem::Failed(error));
    if let Some(waker) = exchange.waker.take() { waker.wake(); }
}

/// A listener waiting for a message with its id.
pub(super) struct Waiter {
    cell: u64,
    key: IdKey,
    /// The event stream whose end ends the wait.
    stream: Option<u64>,
    _charge: Charge,
}

/// Who learns how a write ended.
pub(super) enum WriteEnd {
    /// The cell of the task that waits for the write.
    Report(u64),
    /// A failure rejects the listener on this cell, which waits for the answer to the message written.
    Reject(u64),
}

pub(super) struct Stdio {
    listeners: Vec<Waiter>,
    pub(super) ping_ids: Vec<Units>,
    pub(super) got_pong: bool,
    /// The cell of the wait between two pings, which an answer ends early.
    pub(super) ping_wait: Option<u64>,
    killed: bool,
    /// A Connect ran the start; every later one is `checkHandshake()` alone.
    pub(super) started: bool,
    /// The output after the last line end, charged before it grows.
    line: OwnedVec<u8>,
}

/// The fields of `MCPClient`.
pub(super) struct ClientState {
    /// `this.url`; the module key of a stdio client, which no step reads.
    pub(super) url: Units,
    pub(super) stdio: Option<Stdio>,
    /// `this.sessionId`, as `headers.get` returned it.
    pub(super) session_id: Option<Units>,
    pub(super) initialized: bool,
    /// The cells of the calls that wait for the running handshake; `None` while none runs.
    pub(super) connecting: Option<Vec<u64>>,
    pub(super) may_login: bool,
    pub(super) destroyed: bool,
    pub(super) sse_endpoint: Option<Units>,
    /// The `GET` stream that carries the answers of `sse_endpoint`.
    pub(super) sse_endpoint_stream: Option<u64>,
    /// `String(this.accessToken)` while the token is truthy.
    pub(super) access_token: Option<Units>,
    /// `this.sseIdDone`, without object ids, which nothing later equals.
    pub(super) sse_id_done: HashMap<DoneKey, Charge>,
    pub(super) protocol_version: &'static str,
    /// The request of each open stream in `this.sses`.
    pub(super) sses: Vec<u64>,
    pub(super) server_info: Option<Value>,
    /// `this.cached.tools`; `None` while it is the initial empty list.
    pub(super) cached_tools: Option<Value>,
    /// The document's `mcp-sse` listeners of this client, in the order they were added.
    waiters: Vec<Waiter>,
}

#[derive(Default)]
struct Counters { cell: u64, request: u64, timer: u64, write: u64, prompt: u64, load: u64 }

pub(super) struct State {
    /// The budget of the call being handled.
    pub(super) budget: Budget,
    rng: Box<dyn Rng + Send>,
    outbox: Vec<Action>,
    stop: Option<ServiceError>,
    /// The calls started and not yet given their `Settled`.
    open: BTreeSet<u64>,
    spawned: Vec<Boxed<()>>,
    counters: Counters,
    cells: BTreeMap<u64, Cell>,
    exchanges: BTreeMap<u64, Exchange>,
    timers: BTreeMap<u64, u64>,
    writes: BTreeMap<u64, WriteEnd>,
    prompts: BTreeMap<u64, u64>,
    loads: BTreeMap<u64, u64>,
    pub(super) client: ClientState,
}

impl State {
    pub(super) fn act(&mut self, action: Action) { self.outbox.push(action); }

    pub(super) fn fail(&mut self, error: ServiceError) {
        if self.stop.is_none() { self.stop = Some(error); }
    }

    pub(super) fn spawn(&mut self, task: Boxed<()>) { self.spawned.push(task); }

    pub(super) fn cell(&mut self) -> u64 {
        self.counters.cell += 1;
        self.cells.insert(self.counters.cell, Cell::default());
        self.counters.cell
    }

    pub(super) fn fill(&mut self, cell: u64, value: Delivery) {
        if let Some(cell) = self.cells.get_mut(&cell) {
            cell.value = Some(value);
            if let Some(waker) = cell.waker.take() { waker.wake(); }
        }
    }

    /// `uuid`'s `v4()` over sixteen draws of a byte.
    pub(super) fn uuid(&mut self) -> Result<Units, Error> {
        let mut bytes = [0u8; 16];
        for byte in &mut bytes { *byte = (self.rng.random()? * 256.0) as u8; }
        bytes[6] = (bytes[6] & 0x0f) | 0x40;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        let mut text = String::with_capacity(36);
        for (index, byte) in bytes.iter().enumerate() {
            if matches!(index, 4 | 6 | 8 | 10) { text.push('-'); }
            text.push_str(&format!("{byte:02x}"));
        }
        Ok(utf16(&text))
    }

    /// Sends a request; the head arrives in the returned cell.
    pub(super) fn send(&mut self, need: HttpNeed) -> (u64, u64) {
        self.counters.request += 1;
        let request = self.counters.request;
        let head = self.cell();
        self.exchanges.insert(request, Exchange {
            head: Some(head), body: Body::Unclaimed, queue: VecDeque::new(), waker: None, ended: false, finished: false, aborted: false,
        });
        self.act(Action::Send { request, need });
        (request, head)
    }

    /// Starts reading a body; `false` for a response without one.
    pub(super) fn claim(&mut self, request: u64) -> bool {
        match self.exchanges.get_mut(&request) {
            Some(exchange) if exchange.body == Body::Unclaimed => { exchange.body = Body::Read; true }
            Some(exchange) => exchange.body == Body::Read,
            None => false,
        }
    }

    /// `abortController.abort()` on a request: the native client rejects a `fetch` that waits for its head, and errors
    /// a body that is still open at once. A body that ended with nothing left to read is closed already, and a failed
    /// one stays failed.
    pub(super) fn abort(&mut self, request: u64) {
        let Some(exchange) = self.exchanges.get_mut(&request) else { return };
        if exchange.aborted { return; }
        exchange.aborted = true;
        let running = !std::mem::replace(&mut exchange.ended, true);
        let head = exchange.head.take();
        let open = head.is_none() && exchange.body == Body::Read && !exchange.finished
            && !matches!(exchange.queue.front(), Some(BodyItem::End | BodyItem::Failed(_)));
        if open { error_body(exchange, utf16(CANCELLED)); }
        if running { self.act(Action::Abort { request }); }
        if let Some(cell) = head {
            self.exchanges.remove(&request);
            self.fill(cell, Delivery::Rejected(utf16(CANCELLED_FETCH)));
        }
    }

    /// Aborts `this.openRequests`: every request that waits for its head or whose body a task reads.
    pub(super) fn abort_open(&mut self) {
        let open: Vec<u64> = self.exchanges.iter()
            .filter(|(_, exchange)| exchange.head.is_some() || (exchange.body == Body::Read && !exchange.finished))
            .map(|(&request, _)| request).collect();
        for request in open { self.abort(request); }
    }

    /// An event stream ended or failed: what waits for a message on it ends, and the next use of a client whose
    /// endpoint it served connects again.
    pub(super) fn stream_closed(&mut self, request: u64) {
        self.client.sses.retain(|&stream| stream != request);
        if self.client.sse_endpoint_stream == Some(request) {
            self.client.sse_endpoint_stream = None;
            self.client.sse_endpoint = None;
            self.client.initialized = false;
        }
        let waiters = std::mem::take(&mut self.client.waiters);
        let (closed, kept): (Vec<Waiter>, Vec<Waiter>) = waiters.into_iter().partition(|waiter| waiter.stream == Some(request));
        self.client.waiters = kept;
        for waiter in closed { self.fill(waiter.cell, Delivery::Closed); }
    }

    /// Ends the stdio server and every call that waits for it.
    pub(super) fn stop_stdio(&mut self) {
        let Some(stdio) = self.client.stdio.as_mut() else { return };
        let mut cells: Vec<u64> = stdio.ping_wait.take().into_iter().collect();
        cells.extend(std::mem::take(&mut stdio.listeners).into_iter().map(|waiter| waiter.cell));
        cells.extend(self.writes.values().filter_map(|end| match end { WriteEnd::Report(cell) => Some(*cell), WriteEnd::Reject(_) => None }));
        if !std::mem::replace(&mut stdio.killed, true) { self.act(Action::Kill); }
        for cell in cells { self.fill(cell, Delivery::Rejected(utf16(STOPPED))); }
    }

    pub(super) fn timer(&mut self, ms: f64) -> u64 {
        self.counters.timer += 1;
        let cell = self.cell();
        self.timers.insert(self.counters.timer, cell);
        self.act(Action::StartTimer { timer: self.counters.timer, ms });
        cell
    }

    pub(super) fn write(&mut self, bytes: Vec<u8>, end: WriteEnd) {
        self.counters.write += 1;
        self.writes.insert(self.counters.write, end);
        self.act(Action::Write { write: self.counters.write, bytes });
    }

    fn written(&mut self, write: u64, error: Option<Units>) -> Result<(), ServiceError> {
        match self.writes.remove(&write).ok_or(ServiceError::Protocol("mcp-unknown-write"))? {
            WriteEnd::Report(cell) => self.fill(cell, Delivery::Written(error)),
            WriteEnd::Reject(cell) => if error.is_some() {
                if let Some(stdio) = self.client.stdio.as_mut() { stdio.listeners.retain(|waiter| waiter.cell != cell); }
                self.fill(cell, Delivery::Rejected(utf16("Error: Failed to send stdio MCP request")));
            },
        }
        Ok(())
    }

    pub(super) fn prompt(&mut self, message: &'static str) -> u64 {
        self.counters.prompt += 1;
        let cell = self.cell();
        self.prompts.insert(self.counters.prompt, cell);
        self.act(Action::Prompt { prompt: self.counters.prompt, message });
        cell
    }

    pub(super) fn load(&mut self) -> u64 {
        self.counters.load += 1;
        let cell = self.cell();
        self.loads.insert(self.counters.load, cell);
        self.act(Action::LoadRefresh { load: self.counters.load });
        cell
    }

    fn waiter(&mut self, key: IdKey, stream: Option<u64>) -> Result<Waiter, Error> {
        let charge = self.budget.reserve_owned(key.bytes())?;
        Ok(Waiter { cell: self.cell(), key, stream, _charge: charge })
    }

    /// `document.addEventListener("mcp-sse", …)` for a message with id `key`, until `stream` ends.
    pub(super) fn listen(&mut self, key: IdKey, stream: Option<u64>) -> Result<u64, Error> {
        let waiter = self.waiter(key, stream)?;
        let cell = waiter.cell;
        self.client.waiters.push(waiter);
        Ok(cell)
    }

    /// `customTransport.addListener` for a message with id `key`.
    pub(super) fn listen_stdio(&mut self, key: IdKey) -> Result<u64, Error> {
        let waiter = self.waiter(key, None)?;
        let cell = waiter.cell;
        if let Some(stdio) = self.client.stdio.as_mut() { stdio.listeners.push(waiter); }
        Ok(cell)
    }

    /// `document.dispatchEvent` of an `mcp-sse` event: every listener waiting for the message's id, in the order they
    /// were added, is removed and receives the message.
    pub(super) fn dispatch(&mut self, message: Value) -> Result<(), Error> {
        let key = IdKey::of_message(&message, &self.budget)?;
        let waiters = std::mem::take(&mut self.client.waiters);
        let (matched, kept): (Vec<Waiter>, Vec<Waiter>) = waiters.into_iter().partition(|waiter| waiter.key.same(&key));
        self.client.waiters = kept;
        self.deliver(matched, message)
    }

    /// The listeners of the stdio transport, which the stdout handler calls for each message.
    pub(super) fn dispatch_stdio(&mut self, message: Value, key: &IdKey) -> Result<(), Error> {
        let Some(stdio) = self.client.stdio.as_mut() else { return Ok(()) };
        let listeners = std::mem::take(&mut stdio.listeners);
        let (matched, kept): (Vec<Waiter>, Vec<Waiter>) = listeners.into_iter().partition(|waiter| waiter.key.same(key));
        stdio.listeners = kept;
        self.deliver(matched, message)
    }

    fn deliver(&mut self, matched: Vec<Waiter>, message: Value) -> Result<(), Error> {
        let count = matched.len();
        let mut message = Some(message);
        for (index, waiter) in matched.into_iter().enumerate() {
            let value = if index + 1 == count {
                message.take().unwrap_or(Value::Undefined)
            } else {
                risunest_ir::chat::copy_value(message.as_ref().unwrap_or(&Value::Undefined), 0, &self.budget)?
            };
            self.fill(waiter.cell, Delivery::Message(value));
        }
        Ok(())
    }

    /// Removes the `mcp-sse` listener waiting on `cell`, whose message nothing reads.
    pub(super) fn forget(&mut self, cell: u64) {
        self.client.waiters.retain(|waiter| waiter.cell != cell);
        self.cells.remove(&cell);
    }

    /// `this.sseIdDone.has(id)`.
    pub(super) fn is_done(&self, key: &IdKey) -> bool {
        key.done_key().is_some_and(|key| self.client.sse_id_done.contains_key(&key))
    }

    /// `this.sseIdDone.add(id)`.
    pub(super) fn done(&mut self, key: IdKey) -> Result<(), Error> {
        let Some(done) = key.done_key() else { return Ok(()) };
        if self.client.sse_id_done.contains_key(&done) { return Ok(()); }
        let charge = self.budget.reserve_owned(key.bytes())?;
        self.client.sse_id_done.insert(done, charge);
        Ok(())
    }

    pub(super) fn settle(&mut self, op: u64, result: Result<Value, Fault>) {
        let outcome = match result {
            Ok(value) => Outcome::Returned(value),
            Err(Fault::Thrown(message)) => match Text::from_units(&message, &self.budget) {
                Ok(message) => Outcome::Threw(message),
                Err(error) => return self.fail(error.into()),
            },
            Err(Fault::Stop(error)) => return self.fail(error),
        };
        self.open.remove(&op);
        self.act(Action::Settled { op, outcome });
    }

    /// A body nobody claimed while its head was read is never read.
    fn sweep(&mut self) {
        self.exchanges.retain(|_, exchange| {
            if exchange.head.is_none() && exchange.body == Body::Unclaimed {
                exchange.body = Body::Discard;
                exchange.queue.clear();
            }
            match exchange.body {
                Body::Read => !exchange.finished,
                Body::Discard => !exchange.ended,
                Body::Null => false,
                Body::Unclaimed => true,
            }
        });
    }

    /// An event for a request the core no longer follows is dropped; one for a request it never sent is an error.
    fn unknown_request(&self, request: u64) -> Result<(), ServiceError> {
        if request != 0 && request <= self.counters.request { Ok(()) } else { Err(ServiceError::Protocol("mcp-unknown-request")) }
    }

    fn body_event(&mut self, request: u64, item: BodyItem) -> Result<(), ServiceError> {
        let Some(exchange) = self.exchanges.get_mut(&request) else { return self.unknown_request(request) };
        if exchange.head.is_some() { return Err(ServiceError::Protocol("mcp-event-order")); }
        let last = !matches!(item, BodyItem::Data(..));
        if exchange.aborted || matches!(exchange.body, Body::Discard | Body::Null) {
            if last { exchange.ended = true; }
            return Ok(());
        }
        if exchange.ended { return Err(ServiceError::Protocol("mcp-event-order")); }
        if last { exchange.ended = true; }
        match item {
            BodyItem::Failed(error) => error_body(exchange, error),
            item => {
                exchange.queue.push_back(item);
                if let Some(waker) = exchange.waker.take() { waker.wake(); }
            }
        }
        Ok(())
    }

    /// Output of the stdio server, read in one pass: the lines it ends are handled where they lie, and only the bytes
    /// after the last line end are kept.
    fn stdout(&mut self, bytes: &[u8], closed: bool) -> Result<(), ServiceError> {
        let Some(stdio) = self.client.stdio.as_mut() else { return Err(ServiceError::Protocol("mcp-not-stdio")) };
        self.budget.work(bytes.len() + 1)?;
        let (ended, rest) = match bytes.iter().rposition(|&byte| byte == b'\n') {
            Some(last) => bytes.split_at(last + 1),
            None => (&bytes[..0], bytes),
        };
        let mut lines = ended.split_inclusive(|&byte| byte == b'\n');
        // The line kept from earlier output ends at the first line end here.
        let first = match lines.next() {
            Some(end) => {
                stdio.line.extend(end)?;
                Some(std::mem::replace(&mut stdio.line, OwnedVec::new(&self.budget)?))
            }
            None => None,
        };
        stdio.line.extend(rest)?;
        let last = if closed && !stdio.line.as_slice().is_empty() {
            Some(std::mem::replace(&mut stdio.line, OwnedVec::new(&self.budget)?))
        } else {
            None
        };
        if let Some(line) = first { client::stdio_line(self, line.as_slice())?; }
        for line in lines { client::stdio_line(self, line)?; }
        if let Some(line) = last { client::stdio_line(self, line.as_slice())?; }
        Ok(())
    }

    fn apply(&mut self, event: Event) -> Result<Option<(u64, super::Call)>, ServiceError> {
        match event {
            Event::Start { op, call } => return Ok(Some((op, call))),
            Event::Head { request, status, status_text, headers } => {
                let Some(exchange) = self.exchanges.get_mut(&request) else { return self.unknown_request(request).map(|()| None) };
                let Some(cell) = exchange.head.take() else { return Err(ServiceError::Protocol("mcp-event-order")) };
                if NULL_BODY.contains(&status) {
                    exchange.body = Body::Null;
                    exchange.ended = true;
                }
                let head = Head { status_text: utf16(&status_text), headers: HttpResponse { status, headers, body: Vec::new() } };
                self.fill(cell, Delivery::Head(head));
            }
            Event::Chunk { request, bytes } => {
                let charge = self.budget.reserve_owned(bytes.len())?;
                self.body_event(request, BodyItem::Data(bytes, charge))?;
            }
            Event::End { request } => self.body_event(request, BodyItem::End)?,
            Event::Failed { request, error } => {
                let error: Units = error.units().collect();
                match self.exchanges.get_mut(&request).map(|exchange| exchange.head.take()) {
                    Some(Some(cell)) => {
                        self.exchanges.remove(&request);
                        self.fill(cell, Delivery::Rejected(error));
                    }
                    _ => self.body_event(request, BodyItem::Failed(error))?,
                }
            }
            Event::Timer { timer } => {
                let cell = self.timers.remove(&timer).ok_or(ServiceError::Protocol("mcp-unknown-timer"))?;
                self.fill(cell, Delivery::Fired);
            }
            Event::Written { write, error } => self.written(write, error.map(|error| error.units().collect()))?,
            Event::Answer { prompt, text } => {
                let cell = self.prompts.remove(&prompt).ok_or(ServiceError::Protocol("mcp-unknown-prompt"))?;
                self.fill(cell, Delivery::Answer(text.units().collect()));
            }
            Event::Refresh { load, record } => {
                let cell = self.loads.remove(&load).ok_or(ServiceError::Protocol("mcp-unknown-load"))?;
                self.fill(cell, Delivery::Record(record));
            }
            Event::Stdout { bytes } => self.stdout(&bytes, false)?,
            Event::StdoutClosed => self.stdout(&[], true)?,
        }
        Ok(None)
    }
}

/// The handle tasks share the state through.
#[derive(Clone)]
pub(super) struct Ctx(Arc<Mutex<State>>);

impl Ctx {
    pub(super) fn with<R>(&self, f: impl FnOnce(&mut State) -> R) -> R { f(&mut lock(&self.0)) }

    pub(super) fn budget(&self) -> Budget { self.with(|state| state.budget.clone()) }

    /// What the host delivers to `cell`. A cell nothing fills keeps the task waiting for good.
    pub(super) fn wait(&self, cell: u64) -> CellWait { CellWait { ctx: self.clone(), cell } }

    /// The next item of a claimed body.
    pub(super) fn body(&self, request: u64) -> BodyWait { BodyWait { ctx: self.clone(), request } }
}

pub(super) struct CellWait { ctx: Ctx, cell: u64 }

impl Future for CellWait {
    type Output = Delivery;
    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Delivery> {
        self.ctx.with(|state| {
            let Some(cell) = state.cells.get_mut(&self.cell) else { return Poll::Pending };
            match cell.value.take() {
                Some(value) => {
                    state.cells.remove(&self.cell);
                    Poll::Ready(value)
                }
                None => {
                    cell.waker = Some(context.waker().clone());
                    Poll::Pending
                }
            }
        })
    }
}

pub(super) struct BodyWait { ctx: Ctx, request: u64 }

impl Future for BodyWait {
    type Output = BodyItem;
    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<BodyItem> {
        self.ctx.with(|state| {
            let Some(exchange) = state.exchanges.get_mut(&self.request) else { return Poll::Pending };
            match exchange.queue.pop_front() {
                Some(item) => {
                    if !matches!(item, BodyItem::Data(..)) { exchange.finished = true; }
                    Poll::Ready(item)
                }
                None => {
                    exchange.waker = Some(context.waker().clone());
                    Poll::Pending
                }
            }
        })
    }
}

struct Queue(Mutex<VecDeque<u64>>);

struct TaskWaker { task: u64, queue: Arc<Queue> }

impl Wake for TaskWaker {
    fn wake(self: Arc<Self>) { self.wake_by_ref(); }
    fn wake_by_ref(self: &Arc<Self>) { lock(&self.queue.0).push_back(self.task); }
}

struct Task { future: Boxed<()>, waker: Waker }

pub(super) struct Runtime {
    ctx: Ctx,
    tasks: BTreeMap<u64, Task>,
    queue: Arc<Queue>,
    next_task: u64,
    stopped: bool,
}

impl Runtime {
    fn new(url: Units, stdio: Option<Stdio>, rng: Box<dyn Rng + Send>, budget: &Budget) -> Result<Self, ServiceError> {
        budget.check()?;
        let client = ClientState {
            url, stdio, session_id: None, initialized: false, connecting: None, may_login: false, destroyed: false,
            sse_endpoint: None, sse_endpoint_stream: None, access_token: None, sse_id_done: HashMap::new(),
            protocol_version: client::LATEST, sses: Vec::new(), server_info: None, cached_tools: None, waiters: Vec::new(),
        };
        let mut state = State {
            budget: budget.clone(), rng, outbox: Vec::new(), stop: None, open: BTreeSet::new(), spawned: Vec::new(), counters: Counters::default(),
            cells: BTreeMap::new(), exchanges: BTreeMap::new(), timers: BTreeMap::new(), writes: BTreeMap::new(),
            prompts: BTreeMap::new(), loads: BTreeMap::new(), client,
        };
        // `mcpClientObjectId`, which names the client's events on the shared document.
        state.uuid()?;
        Ok(Self { ctx: Ctx(Arc::new(Mutex::new(state))), tasks: BTreeMap::new(), queue: Arc::new(Queue(Mutex::new(VecDeque::new()))), next_task: 0, stopped: false })
    }

    pub(super) fn http(url: &Text, rng: Box<dyn Rng + Send>, budget: &Budget) -> Result<Self, ServiceError> {
        let url: Units = url.units().collect();
        budget.work(url.len() + 1)?;
        Self::new(url, None, rng, budget)
    }

    pub(super) fn stdio(rng: Box<dyn Rng + Send>, budget: &Budget) -> Result<Self, ServiceError> {
        let stdio = Stdio {
            listeners: Vec::new(), ping_ids: Vec::new(), got_pong: false, ping_wait: None, killed: false, started: false, line: OwnedVec::new(budget)?,
        };
        Self::new(Vec::new(), Some(stdio), rng, budget)
    }

    pub(super) fn set_may_login(&self, allowed: bool) { self.ctx.with(|state| state.client.may_login = allowed); }

    pub(super) fn pending(&self) -> Vec<u64> { self.ctx.with(|state| state.open.iter().copied().collect()) }

    pub(super) fn initialized(&self) -> bool { self.ctx.with(|state| state.client.initialized) }

    pub(super) fn server_info(&self, budget: &Budget) -> Result<Value, ServiceError> {
        self.ctx.with(|state| state.client.server_info.as_ref().map_or(Ok(Value::Undefined), |info| client::copy(info, budget)))
            .map_err(ServiceError::from)
    }

    pub(super) fn handle(&mut self, event: Event, budget: &Budget) -> Result<Vec<Action>, Stopped> {
        if self.stopped { return Err(Stopped { error: ServiceError::Protocol("mcp-stopped"), actions: Vec::new() }); }
        let result = self.step(event, budget);
        let actions = self.ctx.with(|state| std::mem::take(&mut state.outbox));
        match result {
            Ok(()) => Ok(actions),
            Err(error) => {
                self.stopped = true;
                Err(Stopped { error, actions })
            }
        }
    }

    fn step(&mut self, event: Event, budget: &Budget) -> Result<(), ServiceError> {
        budget.check()?;
        let start = self.ctx.with(|state| {
            state.budget = budget.clone();
            state.apply(event)
        })?;
        if let Some((op, call)) = start {
            if !self.ctx.with(|state| state.open.insert(op)) { return Err(ServiceError::Protocol("mcp-op-id")); }
            let task = client::operation(self.ctx.clone(), op, call);
            self.ctx.with(|state| state.spawn(task));
        }
        self.run()
    }

    fn run(&mut self) -> Result<(), ServiceError> {
        loop {
            for future in self.ctx.with(|state| std::mem::take(&mut state.spawned)) {
                self.next_task += 1;
                let task = self.next_task;
                let waker = Waker::from(Arc::new(TaskWaker { task, queue: self.queue.clone() }));
                self.tasks.insert(task, Task { future, waker });
                lock(&self.queue.0).push_back(task);
            }
            let next = lock(&self.queue.0).pop_front();
            let Some(task) = next else { break };
            if let Some(entry) = self.tasks.get_mut(&task) {
                let waker = entry.waker.clone();
                if entry.future.as_mut().poll(&mut Context::from_waker(&waker)).is_ready() { self.tasks.remove(&task); }
            }
            if let Some(error) = self.ctx.with(|state| state.stop.take()) { return Err(error); }
        }
        self.ctx.with(State::sweep);
        Ok(())
    }
}
