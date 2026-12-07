//! The app side of the `risunest-services` machines. A family command builds a machine and hands it to its family's
//! [`Driver`], which runs it to its result: needs the app can serve (native HTTP, waits) are served inside the command,
//! and a need only the WebView can answer (its own `fetch`, its DOM parser) is returned with a session id, which the
//! family's resume command takes back with the answer. A session ends when its machine finishes, when the page cancels
//! it, and when the main page starts again.
//!
//! Strings travel as JSON strings, or as `{ "u": [...] }` UTF-16 units when they hold an isolated surrogate, which a
//! JSON string cannot carry into Rust.

pub(crate) mod http;
pub(crate) mod translation;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use http::NativeHttp;
use risunest_ir::budget::{Budget, Limits};
use risunest_ir::provider::HttpMethod;
use risunest_ir::Text;
use risunest_services::exchange::{HttpNeed, HttpResponse, Machine, Need, Reply, ServiceError, Step, Transport};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// Sessions that run or wait for the WebView at once; a start past this runs in TS.
const MAX_SESSIONS: usize = 64;
/// What one session may own, beside the response body it reads, which its need bounds.
const SESSION_BYTES: usize = 64 << 20;
/// What the live sessions together may own when another one starts.
const TOTAL_BYTES: usize = 256 << 20;

/// One session's limits. The JSON and text limits hold a response body of the largest size a need accepts.
fn limits(session_bytes: usize) -> Limits {
    Limits {
        max_owned_bytes: session_bytes,
        max_json_bytes: 32 << 20,
        max_text_units: 32 << 20,
        max_values: 1 << 22,
        max_depth: 128,
        max_work: 1 << 31,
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

/// What the WebView does for a session before it calls the resume command.
#[derive(Debug, Serialize, PartialEq)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum WireNeed {
    /// `fetch(url, { method, headers, body })`, read up to `max_response_bytes`.
    Fetch { url: String, method: &'static str, headers: Vec<(String, String)>, body: Option<WireBody>, max_response_bytes: u64 },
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

impl WireReply {
    fn reply(self, max_response_bytes: Option<u64>, budget: &Budget) -> Result<Reply, ServiceError> {
        Ok(match self {
            WireReply::Response { status, headers, body } => {
                let Ok(body) = STANDARD.decode(body) else { return Err(ServiceError::Protocol("services-reply")) };
                match max_response_bytes {
                    Some(max) if body.len() as u64 > max => Reply::Failed { error: Text::from_str(&too_large(max), budget)? },
                    _ => Reply::Http(HttpResponse { status, headers, body }),
                }
            }
            WireReply::Failed { error } => Reply::Failed { error: error.text(budget)? },
            WireReply::SelectedText { text } => Reply::SelectedText(text.map(|text| text.text(budget)).transpose()?),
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

struct Parked<M> {
    machine: M,
    budget: Budget,
    stop: Stop,
    /// The largest response body the outstanding fetch accepts.
    max_response_bytes: Option<u64>,
}

struct Live {
    budget: Budget,
    stop: Stop,
}

struct Sessions<M> {
    next_id: u32,
    waiting: BTreeMap<u32, Parked<M>>,
    running: BTreeMap<u32, Live>,
}

impl<M> Default for Sessions<M> {
    fn default() -> Self {
        Self { next_id: 0, waiting: BTreeMap::new(), running: BTreeMap::new() }
    }
}

#[derive(Debug, Clone, Copy)]
struct Caps {
    sessions: usize,
    session_bytes: usize,
    total_bytes: usize,
}

impl<M> Sessions<M> {
    /// Whether one more session fits beside the live ones, in number and in what they own now.
    fn admits(&self, caps: Caps) -> Result<(), &'static str> {
        if self.waiting.len() + self.running.len() >= caps.sessions {
            return Err("services-sessions");
        }
        let held = self.waiting.values().map(|parked| parked.budget.owned_bytes())
            .chain(self.running.values().map(|live| live.budget.owned_bytes()))
            .fold(0usize, usize::saturating_add);
        if held.saturating_add(caps.session_bytes) > caps.total_bytes {
            return Err("services-memory");
        }
        Ok(())
    }
}

/// Runs the machines of one family over its context.
pub(crate) struct Driver<M: Machine> {
    caps: Caps,
    sessions: Mutex<Sessions<M>>,
    context: Mutex<M::Context>,
    http: NativeHttp,
}

/// A session that runs now. It leaves `running` however it ends.
struct Run<'a, M: Machine> {
    driver: &'a Driver<M>,
    id: u32,
    budget: Budget,
    stop: Stop,
    left: bool,
}

impl<M: Machine> Drop for Run<'_, M> {
    fn drop(&mut self) {
        if !self.left {
            self.driver.sessions().running.remove(&self.id);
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
    let HttpNeed { request, max_response_bytes, .. } = need;
    let sends_body = !matches!(request.method, HttpMethod::Get);
    let body = sends_body.then(|| match String::from_utf8(request.body) {
        Ok(text) => WireBody::Text { text },
        Err(error) => WireBody::Base64 { base64: STANDARD.encode(error.into_bytes()) },
    });
    WireNeed::Fetch { url: request.url, method: method_name(request.method), headers: request.headers, body, max_response_bytes }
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

impl<M: Machine> Driver<M> {
    fn sessions(&self) -> MutexGuard<'_, Sessions<M>> {
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn context(&self) -> MutexGuard<'_, M::Context> {
        self.context.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl<M> Driver<M>
where
    M: Machine + Send,
    M::Context: Send,
    M::Output: Send,
{
    pub(crate) fn new(context: M::Context, http: NativeHttp) -> Self {
        Self::with_caps(context, http, MAX_SESSIONS, SESSION_BYTES, TOTAL_BYTES)
    }

    fn with_caps(context: M::Context, http: NativeHttp, sessions: usize, session_bytes: usize, total_bytes: usize) -> Self {
        Self { caps: Caps { sessions, session_bytes, total_bytes }, sessions: Mutex::default(), context: Mutex::new(context), http }
    }

    /// Ends every session and replaces the family context, for a page that has started loading again. A session
    /// that runs stops at its next check without touching the new context.
    pub(crate) fn reset(&self, context: M::Context) {
        let mut sessions = self.sessions();
        for parked in std::mem::take(&mut sessions.waiting).into_values() {
            parked.stop.stop();
        }
        for live in sessions.running.values() {
            live.stop.stop();
        }
        drop(sessions);
        *self.context() = context;
    }

    fn admit(&self) -> Result<Run<'_, M>, &'static str> {
        let stop = Stop::new();
        let budget = Budget::new(limits(self.caps.session_bytes), stop.flag.clone()).map_err(|_| "services-budget")?;
        let mut sessions = self.sessions();
        sessions.admits(self.caps)?;
        sessions.next_id = sessions.next_id.wrapping_add(1);
        let id = sessions.next_id;
        sessions.running.insert(id, Live { budget: budget.clone(), stop: stop.clone() });
        Ok(Run { driver: self, id, budget, stop, left: false })
    }

    /// Runs a new machine, which `build` makes with the session's budget, to its result or its first WebView need.
    pub(crate) async fn start(&self, build: impl FnOnce(&Budget) -> Result<M, ServiceError>) -> Driven<M::Output> {
        let run = match self.admit() {
            Ok(run) => run,
            Err(name) => return Driven::Declined(name),
        };
        let mut machine = match build(&run.budget) {
            Ok(machine) => machine,
            Err(error) => return self.leave(run, stopped(error, false)),
        };
        let step = machine.start(&mut self.context(), &run.budget);
        self.drive(run, machine, step, false).await
    }

    /// Answers a waiting session's need with the WebView's reply and runs it on.
    pub(crate) async fn resume(&self, id: u32, reply: WireReply) -> Driven<M::Output> {
        let taken = {
            let mut sessions = self.sessions();
            sessions.waiting.remove(&id).map(|parked| {
                sessions.running.insert(id, Live { budget: parked.budget.clone(), stop: parked.stop.clone() });
                parked
            })
        };
        let Some(Parked { mut machine, budget, stop, max_response_bytes }) = taken else {
            return Driven::Failed("services-session");
        };
        let run = Run { driver: self, id, budget, stop, left: false };
        let step = match reply.reply(max_response_bytes, &run.budget) {
            Ok(reply) => machine.resume(&mut self.context(), reply, &run.budget),
            Err(error) => Err(error),
        };
        self.drive(run, machine, step, true).await
    }

    /// Drops a session the page no longer answers, or stops it where it runs.
    pub(crate) fn cancel(&self, id: u32) {
        let mut sessions = self.sessions();
        if let Some(parked) = sessions.waiting.remove(&id) {
            parked.stop.stop();
        }
        if let Some(live) = sessions.running.get(&id) {
            live.stop.stop();
        }
    }

    async fn drive(&self, run: Run<'_, M>, mut machine: M, mut step: Result<Step<M::Output>, ServiceError>, mut needed: bool) -> Driven<M::Output> {
        loop {
            let need = match step {
                Ok(Step::Done(output)) => return self.leave(run, Driven::Done(output)),
                Err(error) => return self.leave(run, stopped(error, needed)),
                Ok(Step::Need(need)) => need,
            };
            needed = true;
            let reply = match need {
                Need::Http(http) if http.transport == Transport::Native => self.http.send(http, &run.stop, &run.budget).await,
                Need::Wait { ms } => tokio::select! {
                    biased;
                    () = run.stop.stopped() => Ok(Reply::Cancelled),
                    () = tokio::time::sleep(timeout(ms)) => Ok(Reply::Waited),
                },
                Need::Http(http) => {
                    let max_response_bytes = http.max_response_bytes;
                    return self.park(run, machine, fetch_need(http), Some(max_response_bytes));
                }
                Need::SelectText { html, selector } => {
                    return self.park(run, machine, WireNeed::SelectText { html: WireText::of(&html), selector }, None);
                }
                _ => return self.leave(run, Driven::Failed("services-need")),
            };
            step = match reply {
                Ok(reply) => machine.resume(&mut self.context(), reply, &run.budget),
                Err(error) => Err(error.into()),
            };
        }
    }

    fn leave(&self, mut run: Run<'_, M>, driven: Driven<M::Output>) -> Driven<M::Output> {
        self.sessions().running.remove(&run.id);
        run.left = true;
        driven
    }

    /// Keeps a session that waits for the WebView, unless it was stopped while it ran.
    fn park(&self, mut run: Run<'_, M>, machine: M, need: WireNeed, max_response_bytes: Option<u64>) -> Driven<M::Output> {
        let mut sessions = self.sessions();
        sessions.running.remove(&run.id);
        run.left = true;
        if run.stop.is_stopped() {
            return Driven::Failed("services-cancelled");
        }
        let parked = Parked { machine, budget: run.budget.clone(), stop: run.stop.clone(), max_response_bytes };
        sessions.waiting.insert(run.id, parked);
        Driven::Need { session: run.id, need }
    }
}

#[cfg(test)]
mod tests;
