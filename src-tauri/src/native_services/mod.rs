//! The app side of the `risunest-services` machines. A family command builds a machine and hands it to its family's
//! [`Driver`], which runs it to its result: needs the app can serve (native HTTP, waits) are served inside the command,
//! and a need only the WebView can answer (its own `fetch`, its DOM parser) is returned with a session id, which the
//! family's resume command takes back with the answer. A session ends when its machine finishes, when the page cancels
//! it, and when the main page starts again.
//!
//! Every step of a machine runs on the blocking pool, never on an async worker: a step can parse a whole response body
//! while it holds the family context. A step that panics ends its session with `services-panic`, declined before the
//! first need and failed after it. Once a command's body runs, it answers in band; a command rejects only when it never
//! ran.
//!
//! Strings travel as JSON strings, or as `{ "u": [...] }` UTF-16 units when they hold an isolated surrogate, which a
//! JSON string cannot carry into Rust.

pub(crate) mod http;
pub(crate) mod translation;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use http::NativeHttp;
use risunest_ir::budget::{Budget, Charge, Limits};
use risunest_ir::provider::HttpMethod;
use risunest_ir::Text;
use risunest_services::exchange::{HttpNeed, HttpResponse, Machine, Need, ReadBody, Reply, ServiceError, Step, Transport};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

const PANIC: &str = "services-panic";

/// What the sessions of one family may hold, fixed when its driver is made.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Caps {
    /// Sessions that run or wait for the WebView at once; a start past this runs in TS.
    pub(crate) sessions: usize,
    /// What one session may own, the response body it reads included.
    pub(crate) session_bytes: usize,
    /// The largest response body a session reads, where its machine accepts a larger one.
    pub(crate) response_bytes: u64,
}

/// One session's limits. The JSON and text limits hold any response body the session can own.
fn limits(session_bytes: usize) -> Limits {
    Limits {
        max_owned_bytes: session_bytes,
        max_json_bytes: session_bytes,
        max_text_units: session_bytes,
        max_values: 1 << 22,
        max_depth: 128,
        max_work: 1 << 31,
    }
}

/// The bytes the sessions on it may own together. A session reserves its whole `session_bytes` when it starts, so
/// they never own more than the total; drivers that share a pool share the total.
pub(crate) struct Pool {
    total: usize,
    reserved: AtomicUsize,
}

impl Pool {
    pub(crate) fn new(total: usize) -> Arc<Self> {
        Arc::new(Self { total, reserved: AtomicUsize::new(0) })
    }

    fn reserve(self: &Arc<Self>, bytes: usize) -> Option<Reservation> {
        self.reserved.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |held| held.checked_add(bytes).filter(|next| *next <= self.total)).ok()?;
        Some(Reservation { pool: self.clone(), bytes })
    }
}

struct Reservation {
    pool: Arc<Pool>,
    bytes: usize,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.pool.reserved.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(untagged)]
pub enum WireText {
    Text(String),
    Units { u: Vec<u16> },
}

impl WireText {
    pub(crate) fn text(&self, budget: &Budget) -> Result<Text, risunest_ir::Error> {
        match self {
            WireText::Text(value) => Text::from_str(value, budget),
            WireText::Units { u } => Text::from_units(u, budget),
        }
    }

    pub(crate) fn of(text: &Text) -> WireText {
        if let Some(value) = text.as_unicode() {
            return WireText::Text(value.to_owned());
        }
        let units: Vec<u16> = text.units().collect();
        match String::from_utf16(&units) {
            Ok(value) => WireText::Text(value),
            Err(_) => WireText::Units { u: units },
        }
    }
}

/// A request body: its text when it is UTF-8, which every text body a machine builds is.
#[derive(Debug, Serialize, PartialEq)]
#[serde(untagged)]
pub enum WireBody {
    Text { text: String },
    Base64 { base64: String },
}

/// The responses whose body the WebView reads and sends back; it cancels the others' unread.
#[derive(Debug, Clone, Copy, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub enum WireReadBody {
    Always,
    WhenOk,
}

/// What the WebView does for a session before it calls the resume command.
#[derive(Debug, Serialize, PartialEq)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum WireNeed {
    /// `fetch(url, { method, headers, body })`, read up to `max_response_bytes`.
    Fetch { url: String, method: &'static str, headers: Vec<(String, String)>, body: Option<WireBody>, max_response_bytes: u64, read_body: WireReadBody },
    /// `new DOMParser().parseFromString(html, 'text/html').querySelector(selector)?.textContent?.trim()`.
    SelectText { html: WireText, selector: &'static str },
}

/// The WebView's answer: the response with its body in base64, `String(error)` of what `fetch` threw, or the text.
#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum WireReply {
    Response { status: u16, headers: Vec<(String, String)>, body: String },
    Failed { error: WireText },
    SelectedText { text: Option<WireText> },
}

/// The error text of a response body longer than a need accepts, which the WebView gives for the same case.
pub(crate) fn too_large(max_response_bytes: u64) -> String {
    format!("RangeError: The response body is larger than {max_response_bytes} bytes")
}

/// The base64 length of `bytes` bytes, with padding.
fn base64_len(bytes: u64) -> usize {
    usize::try_from(bytes.div_ceil(3).saturating_mul(4)).unwrap_or(usize::MAX)
}

/// What a waiting session's reply may hold: the base64 text of one byte past the body its need accepts, which the
/// WebView sends when the body is longer, and the bytes it decodes to.
fn reply_room(accepts: u64) -> usize {
    let text = base64_len(accepts.saturating_add(1));
    text.saturating_add(text / 4 * 3)
}

/// What a waiting session waits for.
enum Waits {
    /// A response to a fetch, with the room its reply was given before it was sent.
    Fetch { accepts: u64, room: Charge },
    SelectText,
}

impl WireReply {
    /// The reply, and the charge for its body, which the step holds while the machine reads it.
    fn reply(self, waits: Waits, budget: &Budget) -> Result<(Reply, Option<Charge>), ServiceError> {
        const MISMATCH: ServiceError = ServiceError::Protocol("services-reply");
        Ok(match (self, waits) {
            (WireReply::Response { status, headers, body }, Waits::Fetch { accepts, room }) => {
                if body.len() > base64_len(accepts.saturating_add(1)) {
                    return Err(MISMATCH);
                }
                let Ok(body) = STANDARD.decode(body) else { return Err(MISMATCH) };
                drop(room);
                if body.len() as u64 > accepts {
                    (Reply::Failed { error: Text::from_str(&too_large(accepts), budget)? }, None)
                } else {
                    let held = budget.reserve_owned(body.len())?;
                    (Reply::Http(HttpResponse { status, headers, body }), Some(held))
                }
            }
            (WireReply::Failed { error }, Waits::Fetch { room, .. }) => {
                drop(room);
                (Reply::Failed { error: error.text(budget)? }, None)
            }
            (WireReply::SelectedText { text }, Waits::SelectText) => (Reply::SelectedText(text.map(|text| text.text(budget)).transpose()?), None),
            (_, _) => return Err(MISMATCH),
        })
    }
}

/// What a command answers: the result, a need the WebView answers before it resumes the session, a decline (the page
/// runs the call in TS, as nothing was sent yet), or a failure after a request was sent.
#[derive(Debug, Serialize, PartialEq)]
#[serde(untagged)]
pub enum ServiceResponse<T> {
    Done { done: T },
    Need { session: u32, need: WireNeed },
    Declined { declined: &'static str },
    Failed { failed: &'static str },
}

/// How a run ended, before the family puts its result on the wire.
#[derive(Debug)]
pub(crate) enum Driven<O> {
    Done(O),
    Need { session: u32, need: WireNeed },
    Declined(&'static str),
    Failed(&'static str),
}

impl<O> Driven<O> {
    pub(crate) fn respond<T>(self, wire: impl FnOnce(O) -> T) -> ServiceResponse<T> {
        match self {
            Driven::Done(output) => ServiceResponse::Done { done: wire(output) },
            Driven::Need { session, need } => ServiceResponse::Need { session, need },
            Driven::Declined(name) => ServiceResponse::Declined { declined: name },
            Driven::Failed(name) => ServiceResponse::Failed { failed: name },
        }
    }
}

/// A services command's failure, which the device log records by its static code alone: never the user's text, a key
/// or a URL.
#[derive(Debug, PartialEq)]
pub(crate) struct Failure(pub(crate) &'static str);

impl crate::native_log::CommandFailure for Failure {
    fn code(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Borrowed(self.0)
    }

    // A session that a cancel or a page start ended is routine.
    fn expected(&self) -> bool {
        matches!(self.0, "services-cancelled" | "services-session")
    }
}

impl<T> ServiceResponse<T> {
    /// Logs a run that failed after a request went out, as `render_display_start` logs its failures. A result, a need
    /// and a decline are not failures.
    #[track_caller]
    pub(crate) fn logged(self, command: &str) -> Self {
        let result = match self {
            ServiceResponse::Failed { failed } => Err(Failure(failed)),
            other => Ok(other),
        };
        crate::native_log::logged_without_detail(command, result).unwrap_or_else(|Failure(failed)| ServiceResponse::Failed { failed })
    }
}

/// Before the first need nothing was sent, so every stop but a cancellation leaves the call to TS.
fn stopped<O>(error: ServiceError, needed: bool) -> Driven<O> {
    match (error, needed) {
        (ServiceError::Cancelled, _) => Driven::Failed("services-cancelled"),
        (ServiceError::Unsupported(name) | ServiceError::Protocol(name), false) => Driven::Declined(name),
        (ServiceError::Limit(_), false) => Driven::Declined("services-budget"),
        (ServiceError::Unsupported(name) | ServiceError::Protocol(name), true) => Driven::Failed(name),
        (ServiceError::Limit(_), true) => Driven::Failed("services-budget"),
        (_, _) => Driven::Failed("services-error"),
    }
}

/// A session's cancel flag, which its budget reads, and the wake-up of what it awaits.
#[derive(Clone)]
pub(crate) struct Stop {
    flag: Arc<AtomicBool>,
    wake: Arc<tokio::sync::Notify>,
}

impl Stop {
    fn new() -> Self {
        Self { flag: Arc::new(AtomicBool::new(false)), wake: Arc::new(tokio::sync::Notify::new()) }
    }

    fn stop(&self) {
        self.flag.store(true, Ordering::SeqCst);
        self.wake.notify_one();
    }

    fn is_stopped(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }

    /// Resolves once the session is stopped.
    pub(crate) async fn stopped(&self) {
        loop {
            let notified = self.wake.notified();
            if self.is_stopped() {
                return;
            }
            notified.await;
        }
    }
}

/// What a session holds from its start to its end, wherever it is.
struct Slot {
    budget: Budget,
    stop: Stop,
    _reserved: Reservation,
}

struct Parked<M> {
    machine: M,
    slot: Slot,
    waits: Waits,
}

struct Sessions<M> {
    next_id: u32,
    waiting: BTreeMap<u32, Parked<M>>,
    running: BTreeMap<u32, Stop>,
}

impl<M> Default for Sessions<M> {
    fn default() -> Self {
        Self { next_id: 0, waiting: BTreeMap::new(), running: BTreeMap::new() }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Runs `work` on the blocking pool; `None` when it panicked.
async fn off_runtime<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    tokio::task::spawn_blocking(work).await.ok()
}

/// Runs the machines of one family over its context.
pub(crate) struct Driver<M: Machine> {
    caps: Caps,
    pool: Arc<Pool>,
    sessions: Mutex<Sessions<M>>,
    /// The family context, which a page start replaces without waiting for a step that holds the old one.
    context: Mutex<Arc<Mutex<M::Context>>>,
    http: NativeHttp,
}

/// A session that runs now. It leaves `running` however it ends.
struct Run<'a, M: Machine> {
    driver: &'a Driver<M>,
    id: u32,
    slot: Option<Slot>,
}

impl<M: Machine> Run<'_, M> {
    fn slot(&self) -> &Slot {
        self.slot.as_ref().expect("a run holds its slot until it leaves")
    }
}

impl<M: Machine> Drop for Run<'_, M> {
    fn drop(&mut self) {
        if self.slot.is_some() {
            lock(&self.driver.sessions).running.remove(&self.id);
        }
    }
}

fn method_name(method: HttpMethod) -> &'static str {
    match method {
        HttpMethod::Get => "GET",
        HttpMethod::Post => "POST",
        HttpMethod::Put => "PUT",
        HttpMethod::Patch => "PATCH",
        HttpMethod::Delete => "DELETE",
    }
}

fn fetch_need(need: HttpNeed) -> WireNeed {
    let HttpNeed { request, max_response_bytes, read_body, .. } = need;
    let sends_body = !matches!(request.method, HttpMethod::Get);
    let body = sends_body.then(|| match String::from_utf8(request.body) {
        Ok(text) => WireBody::Text { text },
        Err(error) => WireBody::Base64 { base64: STANDARD.encode(error.into_bytes()) },
    });
    let read_body = match read_body {
        ReadBody::Always => WireReadBody::Always,
        ReadBody::WhenOk => WireReadBody::WhenOk,
    };
    WireNeed::Fetch { url: request.url, method: method_name(request.method), headers: request.headers, body, max_response_bytes, read_body }
}

/// `setTimeout`'s delay: the WebIDL `long` of `ms`, and no less than zero.
fn timeout(ms: f64) -> std::time::Duration {
    if !ms.is_finite() {
        return std::time::Duration::ZERO;
    }
    let wrapped = ms.trunc().rem_euclid(4_294_967_296.0);
    let signed = if wrapped >= 2_147_483_648.0 { wrapped - 4_294_967_296.0 } else { wrapped };
    std::time::Duration::from_millis(signed.max(0.0) as u64)
}

/// A need the WebView answers.
enum Asked {
    Fetch(HttpNeed),
    SelectText(WireNeed),
}

type Stepped<M> = Option<(M, Result<Step<<M as Machine>::Output>, ServiceError>)>;

impl<M: Machine> Driver<M> {
    fn sessions(&self) -> MutexGuard<'_, Sessions<M>> {
        lock(&self.sessions)
    }

    fn context(&self) -> Arc<Mutex<M::Context>> {
        lock(&self.context).clone()
    }
}

impl<M> Driver<M>
where
    M: Machine + Send + 'static,
    M::Context: Send + 'static,
    M::Output: Send + 'static,
{
    pub(crate) fn new(context: M::Context, http: NativeHttp, caps: Caps, pool: Arc<Pool>) -> Self {
        Self { caps, pool, sessions: Mutex::default(), context: Mutex::new(Arc::new(Mutex::new(context))), http }
    }

    /// Ends every session and replaces the family context, for a page that has started loading again. A session
    /// that runs stops at its next check without touching the new context.
    pub(crate) fn reset(&self, context: M::Context) {
        let mut sessions = self.sessions();
        for parked in std::mem::take(&mut sessions.waiting).into_values() {
            parked.slot.stop.stop();
        }
        for stop in sessions.running.values() {
            stop.stop();
        }
        drop(sessions);
        *lock(&self.context) = Arc::new(Mutex::new(context));
    }

    fn admit(&self) -> Result<Run<'_, M>, &'static str> {
        let stop = Stop::new();
        let budget = Budget::new(limits(self.caps.session_bytes), stop.flag.clone()).map_err(|_| "services-budget")?;
        let mut sessions = self.sessions();
        if sessions.waiting.len() + sessions.running.len() >= self.caps.sessions {
            return Err("services-sessions");
        }
        let reserved = self.pool.reserve(self.caps.session_bytes).ok_or("services-memory")?;
        sessions.next_id = sessions.next_id.wrapping_add(1);
        let id = sessions.next_id;
        sessions.running.insert(id, stop.clone());
        Ok(Run { driver: self, id, slot: Some(Slot { budget, stop, _reserved: reserved }) })
    }

    /// One step of a machine on the blocking pool, given the family context.
    async fn step<W>(&self, mut machine: M, budget: &Budget, work: W) -> Stepped<M>
    where
        W: FnOnce(&mut M, &Mutex<M::Context>, &Budget) -> Result<Step<M::Output>, ServiceError> + Send + 'static,
    {
        let (context, budget) = (self.context(), budget.clone());
        off_runtime(move || {
            let step = work(&mut machine, &context, &budget);
            (machine, step)
        }).await
    }

    /// Runs a new machine, which `build` makes with the session's budget, to its result or its first WebView need.
    pub(crate) async fn start(&self, build: impl FnOnce(&Budget) -> Result<M, ServiceError> + Send + 'static) -> Driven<M::Output> {
        let run = match self.admit() {
            Ok(run) => run,
            Err(name) => return Driven::Declined(name),
        };
        let (context, budget) = (self.context(), run.slot().budget.clone());
        let started = off_runtime(move || {
            let mut machine = build(&budget)?;
            let step = machine.start(&mut lock(&context), &budget);
            Ok((machine, step))
        }).await;
        match started {
            Some(Ok((machine, step))) => self.drive(run, machine, step, false).await,
            Some(Err(error)) => self.leave(run, stopped(error, false)),
            None => self.leave(run, Driven::Declined(PANIC)),
        }
    }

    /// Answers a waiting session's need with the WebView's reply and runs it on.
    pub(crate) async fn resume(&self, id: u32, reply: WireReply) -> Driven<M::Output> {
        let taken = {
            let mut sessions = self.sessions();
            sessions.waiting.remove(&id).map(|parked| {
                sessions.running.insert(id, parked.slot.stop.clone());
                parked
            })
        };
        let Some(Parked { machine, slot, waits }) = taken else {
            return Driven::Failed("services-session");
        };
        let run = Run { driver: self, id, slot: Some(slot) };
        let stepped = self.step(machine, &run.slot().budget, move |machine, context, budget| {
            let (reply, _body) = reply.reply(waits, budget)?;
            machine.resume(&mut lock(context), reply, budget)
        }).await;
        match stepped {
            Some((machine, step)) => self.drive(run, machine, step, true).await,
            None => self.leave(run, Driven::Failed(PANIC)),
        }
    }

    /// Drops a session the page no longer answers, or stops it where it runs.
    pub(crate) fn cancel(&self, id: u32) {
        let mut sessions = self.sessions();
        if let Some(parked) = sessions.waiting.remove(&id) {
            parked.slot.stop.stop();
        }
        if let Some(stop) = sessions.running.get(&id) {
            stop.stop();
        }
    }

    /// The need with its response bound lowered to what a session of this family reads.
    fn bounded(&self, need: HttpNeed) -> HttpNeed {
        HttpNeed { max_response_bytes: need.max_response_bytes.min(self.caps.response_bytes), ..need }
    }

    async fn drive(&self, run: Run<'_, M>, mut machine: M, mut step: Result<Step<M::Output>, ServiceError>, mut needed: bool) -> Driven<M::Output> {
        loop {
            let need = match step {
                Ok(Step::Done(output)) => return self.leave(run, Driven::Done(output)),
                Err(error) => return self.leave(run, stopped(error, needed)),
                Ok(Step::Need(need)) => need,
            };
            let sent = needed;
            needed = true;
            let slot = run.slot();
            let answered = match need {
                Need::Http(http) if http.transport == Transport::Native => self.http.send(self.bounded(http), &slot.stop, &slot.budget).await,
                Need::Wait { ms } => Ok((tokio::select! {
                    biased;
                    () = slot.stop.stopped() => Reply::Cancelled,
                    () = tokio::time::sleep(timeout(ms)) => Reply::Waited,
                }, None)),
                Need::Http(http) => return self.park(run, machine, Asked::Fetch(self.bounded(http)), sent),
                Need::SelectText { html, selector } => {
                    return self.park(run, machine, Asked::SelectText(WireNeed::SelectText { html: WireText::of(&html), selector }), sent);
                }
                _ => return self.leave(run, Driven::Failed("services-need")),
            };
            let (reply, body) = match answered {
                Ok(answered) => answered,
                Err(error) => return self.leave(run, stopped(error.into(), true)),
            };
            step = match self.step(machine, &slot.budget, move |machine, context, budget| {
                let _body = body;
                machine.resume(&mut lock(context), reply, budget)
            }).await {
                Some((next, step)) => {
                    machine = next;
                    step
                }
                None => return self.leave(run, Driven::Failed(PANIC)),
            };
        }
    }

    fn leave(&self, mut run: Run<'_, M>, driven: Driven<M::Output>) -> Driven<M::Output> {
        self.sessions().running.remove(&run.id);
        run.slot = None;
        driven
    }

    /// Keeps a session that waits for the WebView, with room for the largest reply its need accepts, unless it was
    /// stopped while it ran or the room is not left. `sent` tells whether a request went out before this need.
    fn park(&self, mut run: Run<'_, M>, machine: M, asked: Asked, sent: bool) -> Driven<M::Output> {
        let (need, waits) = match asked {
            Asked::Fetch(http) => {
                let accepts = http.max_response_bytes;
                match run.slot().budget.reserve_owned(reply_room(accepts)) {
                    Ok(room) => (fetch_need(http), Waits::Fetch { accepts, room }),
                    Err(error) => return self.leave(run, stopped(error.into(), sent)),
                }
            }
            Asked::SelectText(need) => (need, Waits::SelectText),
        };
        let mut sessions = self.sessions();
        sessions.running.remove(&run.id);
        let slot = run.slot.take().expect("a run holds its slot until it leaves");
        if slot.stop.is_stopped() {
            return Driven::Failed("services-cancelled");
        }
        sessions.waiting.insert(run.id, Parked { machine, slot, waits });
        Driven::Need { session: run.id, need }
    }
}

#[cfg(test)]
mod tests;
