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
//!
//! A family sets what its sessions may hold ([`Caps`]) and how they are bounded and timed ([`Policy`]), serves the needs
//! only it raises ([`NeedServer`]), and may keep the bytes of a result for the page to take as a raw IPC response
//! ([`Kept`]). The drivers of families whose machines share one context run over one [`Shared`], which a page start
//! replaces for all of them at once.

pub(crate) mod assets;
pub(crate) mod http;
pub(crate) mod image;
pub(crate) mod lua_request;
pub(crate) mod speech;
pub(crate) mod translation;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use http::NativeHttp;
use risunest_ir::budget::{Budget, Charge, Limits};
use risunest_ir::provider::HttpMethod;
use risunest_ir::Text;
use risunest_services::exchange::{HttpNeed, HttpResponse, Machine, Need, ReadBody, Reply, ServiceError, Step, Transport, FETCH_NATIVE_IDLE_TIMEOUT_MS};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

const PANIC: &str = "services-panic";
/// What a session fails with when its machine raises a need its family does not serve.
pub(crate) const UNSERVED: &str = "services-need";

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

/// How a family's sessions are bounded beyond their bytes, and how its native requests are timed. The work and JSON
/// value limits bound one event: the driver starts a new interval before it delivers each reply to a machine.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Policy {
    pub(crate) idle: Idle,
    /// JSON values a session may parse.
    pub(crate) max_values: usize,
    /// The deepest JSON a session may parse.
    pub(crate) max_depth: usize,
    /// Work one event may do.
    pub(crate) max_work: usize,
}

/// The silence a native request may keep, from sending it to its response head and between body chunks, before it
/// fails.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Idle {
    /// The same window for every request of the family.
    Fixed(Duration),
    /// The window the need names ([`HttpNeed::idle_timeout_ms`]); a need that names none waits as long as the server
    /// takes.
    PerNeed,
}

impl Policy {
    /// Ten minutes of silence ends any native request of the family.
    pub(crate) const FIXED_IDLE: Policy = Policy {
        idle: Idle::Fixed(Duration::from_millis(FETCH_NATIVE_IDLE_TIMEOUT_MS)),
        max_values: 1 << 22,
        max_depth: 128,
        max_work: 1 << 31,
    };

    /// The time rule TypeScript gives each request: ten minutes of silence on a `fetchNative` leg, none on a
    /// `globalFetch` leg.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) const PER_NEED: Policy = Policy { idle: Idle::PerNeed, ..Policy::FIXED_IDLE };

    /// One session's limits. The JSON and text limits hold any response body the session can own.
    fn limits(&self, session_bytes: usize) -> Limits {
        Limits {
            max_owned_bytes: session_bytes,
            max_json_bytes: session_bytes,
            max_text_units: session_bytes,
            max_values: self.max_values,
            max_depth: self.max_depth,
            max_work: self.max_work,
        }
    }

    fn idle(&self, need: &HttpNeed) -> Option<Duration> {
        match self.idle {
            Idle::Fixed(window) => Some(window),
            Idle::PerNeed => need.idle_timeout_ms.map(Duration::from_millis),
        }
    }
}

#[cfg(test)]
fn limits(session_bytes: usize) -> Limits {
    Policy::FIXED_IDLE.limits(session_bytes)
}

/// Serves the needs only one family raises, such as reading an asset or letterboxing an image, with what it holds of
/// the app. The driver calls it on the blocking pool with the session's budget, whose cancel flag a cancel or a page
/// start sets; a server that runs long checks the budget.
pub(crate) trait NeedServer: Send + Sync {
    /// The reply to `need` and the charge for what the reply holds. A need the family does not serve is
    /// `Err(ServiceError::Protocol(UNSERVED))`.
    fn serve(&self, need: Need, budget: &Budget) -> Result<(Reply, Option<Charge>), ServiceError>;
}

/// The server of a family that raises only the needs the driver serves itself.
struct Unserved;

impl NeedServer for Unserved {
    fn serve(&self, _need: Need, _budget: &Budget) -> Result<(Reply, Option<Charge>), ServiceError> {
        Err(ServiceError::Protocol(UNSERVED))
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
    /// A response whose body arrived as raw IPC bytes ([`Driver::resume_raw`]).
    #[serde(skip_deserializing)]
    Bytes { status: u16, headers: Vec<(String, String)>, body: Vec<u8> },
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

/// What a waiting session's reply may hold when the page sends its body raw: one byte past the body its need accepts.
/// The frame the IPC delivers is not the session's, and a reply that comes as base64 instead leaves its text uncharged.
fn raw_room(accepts: u64) -> usize {
    usize::try_from(accepts.saturating_add(1)).unwrap_or(usize::MAX)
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
                received(HttpResponse { status, headers, body }, accepts, budget)?
            }
            (WireReply::Bytes { status, headers, body }, Waits::Fetch { accepts, room }) => {
                if body.len() as u64 > accepts.saturating_add(1) {
                    return Err(MISMATCH);
                }
                drop(room);
                received(HttpResponse { status, headers, body }, accepts, budget)?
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

/// The response the WebView read and the charge for its body, or the failure of a body longer than the need accepts.
fn received(response: HttpResponse, accepts: u64, budget: &Budget) -> Result<(Reply, Option<Charge>), ServiceError> {
    if response.body.len() as u64 > accepts {
        return Ok((Reply::Failed { error: Text::from_str(&too_large(accepts), budget)? }, None));
    }
    let held = budget.reserve_owned(response.body.len())?;
    Ok((Reply::Http(response), Some(held)))
}

/// The head of a reply whose body arrives as raw IPC bytes. The raw body of the resume command is the session as a
/// little-endian `u32`, the length of the head's JSON as a little-endian `u32`, the head's JSON, then the response body
/// as the WebView read it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawHead {
    status: u16,
    headers: Vec<(String, String)>,
}

fn raw_session(frame: &[u8]) -> Option<u32> {
    Some(u32::from_le_bytes(frame.get(..4)?.try_into().ok()?))
}

/// The head's JSON and the body of a raw reply.
fn raw_parts(frame: &[u8]) -> Option<(&[u8], &[u8])> {
    let length = usize::try_from(u32::from_le_bytes(frame.get(4..8)?.try_into().ok()?)).ok()?;
    let end = length.checked_add(8)?;
    Some((frame.get(8..end)?, &frame[end..]))
}

/// The rejection of a raw resume whose body did not arrive raw, as on Android, made before any session is touched: the
/// page sends that reply, and the later ones, to the family's JSON resume command instead.
#[derive(Debug, Serialize, PartialEq)]
pub(crate) struct RawUnavailable {
    code: &'static str,
}

/// The body of a raw resume command, which [`Driver::resume_raw`] takes.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn raw_frame(body: &tauri::ipc::InvokeBody) -> Result<&[u8], RawUnavailable> {
    match body {
        tauri::ipc::InvokeBody::Raw(frame) => Ok(frame),
        tauri::ipc::InvokeBody::Json(_) => Err(RawUnavailable { code: "raw-body-unavailable" }),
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

/// Bytes of a result that the driver keeps for the page, which takes them with its family's take command as a raw IPC
/// response. Until the page takes them, cancels the session or starts again, they hold the room of the session that
/// made them and count as one of its family's sessions.
#[derive(Debug, Clone, Copy, Serialize, PartialEq)]
pub(crate) struct Kept {
    pub(crate) session: u32,
    pub(crate) bytes: usize,
}

/// How a run ended, before the family puts its result on the wire.
#[derive(Debug)]
pub(crate) enum Driven<O> {
    Done(O),
    /// The result, whose bytes the driver keeps.
    Kept { output: O, kept: Kept },
    Need { session: u32, need: WireNeed },
    Declined(&'static str),
    Failed(&'static str),
}

impl<O> Driven<O> {
    pub(crate) fn respond<T>(self, wire: impl FnOnce(O) -> T) -> ServiceResponse<T> {
        self.respond_kept(|output, _| wire(output))
    }

    /// The response of a family that keeps bytes of its results: `wire` puts where the page takes them on the wire.
    pub(crate) fn respond_kept<T>(self, wire: impl FnOnce(O, Option<Kept>) -> T) -> ServiceResponse<T> {
        match self {
            Driven::Done(output) => ServiceResponse::Done { done: wire(output, None) },
            Driven::Kept { output, kept } => ServiceResponse::Done { done: wire(output, Some(kept)) },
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
    reserved: Reservation,
}

struct Parked<M> {
    machine: M,
    slot: Slot,
    waits: Waits,
}

/// Kept bytes, with the room of the session that made them.
struct Held {
    bytes: Vec<u8>,
    _reserved: Reservation,
}

struct Sessions<M> {
    next_id: u32,
    waiting: BTreeMap<u32, Parked<M>>,
    running: BTreeMap<u32, Stop>,
    kept: BTreeMap<u32, Held>,
}

impl<M> Default for Sessions<M> {
    fn default() -> Self {
        Self { next_id: 0, waiting: BTreeMap::new(), running: BTreeMap::new(), kept: BTreeMap::new() }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Runs `work` on the blocking pool; `None` when it panicked.
async fn off_runtime<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    tokio::task::spawn_blocking(work).await.ok()
}

/// Starts a new interval of a session's work and JSON values before an event reaches its machine; a stopped session
/// ends as cancelled.
fn interval(budget: &Budget) -> Result<(), ServiceError> {
    let mut interval = budget.clone();
    Ok(interval.restart_interval()?)
}

/// The sessions of one driver, as a page start ends them.
trait Ending: Send + Sync {
    /// Ends every session: one that waits is dropped, one that runs stops at its next check, and kept bytes are freed.
    fn end(&self);
}

impl<M: Send> Ending for Mutex<Sessions<M>> {
    fn end(&self) {
        let mut sessions = lock(self);
        for parked in std::mem::take(&mut sessions.waiting).into_values() {
            parked.slot.stop.stop();
        }
        for stop in sessions.running.values() {
            stop.stop();
        }
        sessions.kept.clear();
    }
}

/// A family context, which the drivers of one or more families run their machines over, and the sessions of each of
/// those drivers.
pub(crate) struct Shared<C> {
    /// Replaced at a page start without waiting for a step that holds the old one.
    context: Mutex<Arc<Mutex<C>>>,
    drivers: Mutex<Vec<Weak<dyn Ending>>>,
}

impl<C> Shared<C> {
    pub(crate) fn new(context: C) -> Arc<Self> {
        Arc::new(Self { context: Mutex::new(Arc::new(Mutex::new(context))), drivers: Mutex::default() })
    }

    fn context(&self) -> Arc<Mutex<C>> {
        lock(&self.context).clone()
    }

    /// Ends the sessions of every driver over this context and replaces it, for a page that has started loading again.
    /// A session that runs stops at its next check without touching the new context.
    pub(crate) fn reset(&self, context: C) {
        lock(&self.drivers).retain(|sessions| sessions.upgrade().map(|sessions| sessions.end()).is_some());
        *lock(&self.context) = Arc::new(Mutex::new(context));
    }
}

/// Runs the machines of one family over its context.
pub(crate) struct Driver<M: Machine> {
    caps: Caps,
    policy: Policy,
    pool: Arc<Pool>,
    sessions: Arc<Mutex<Sessions<M>>>,
    shared: Arc<Shared<M::Context>>,
    http: NativeHttp,
    server: Arc<dyn NeedServer>,
    /// Takes the bytes the driver keeps out of a result.
    keep: Option<fn(&mut M::Output) -> Option<Vec<u8>>>,
    /// Whether the page sends a response body raw, which sizes a parked fetch's room.
    raw_replies: bool,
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
        lock(self.sessions.as_ref())
    }

    fn context(&self) -> Arc<Mutex<M::Context>> {
        self.shared.context()
    }
}

impl<M> Driver<M>
where
    M: Machine + Send + 'static,
    M::Context: Send + 'static,
    M::Output: Send + 'static,
{
    pub(crate) fn new(context: M::Context, http: NativeHttp, caps: Caps, pool: Arc<Pool>) -> Self {
        Self::over(&Shared::new(context), http, caps, pool)
    }

    /// A driver whose machines run over `shared`, with the [`Policy::FIXED_IDLE`] policy, no needs of its own, no kept
    /// bytes and replies in base64.
    pub(crate) fn over(shared: &Arc<Shared<M::Context>>, http: NativeHttp, caps: Caps, pool: Arc<Pool>) -> Self {
        let sessions: Arc<Mutex<Sessions<M>>> = Arc::default();
        let ending = Arc::downgrade(&sessions);
        lock(&shared.drivers).push(ending);
        Self { caps, policy: Policy::FIXED_IDLE, pool, sessions, shared: shared.clone(), http, server: Arc::new(Unserved), keep: None, raw_replies: false }
    }

    /// Ends every session of every driver over this one's context and replaces the context, for a page that has
    /// started loading again. A session that runs stops at its next check without touching the new context.
    pub(crate) fn reset(&self, context: M::Context) {
        self.shared.reset(context);
    }

    fn admit(&self) -> Result<Run<'_, M>, &'static str> {
        let stop = Stop::new();
        let budget = Budget::new(self.policy.limits(self.caps.session_bytes), stop.flag.clone()).map_err(|_| "services-budget")?;
        let mut sessions = self.sessions();
        if sessions.waiting.len() + sessions.running.len() + sessions.kept.len() >= self.caps.sessions {
            return Err("services-sessions");
        }
        let reserved = self.pool.reserve(self.caps.session_bytes).ok_or("services-memory")?;
        sessions.next_id = sessions.next_id.wrapping_add(1);
        let id = sessions.next_id;
        sessions.running.insert(id, stop.clone());
        Ok(Run { driver: self, id, slot: Some(Slot { budget, stop, reserved }) })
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
        self.start_observed(build, |_| {}).await
    }

    /// An HTTP-only session may finish without a WebView need. Publish its cancellation handle before any I/O.
    async fn start_observed(&self, build: impl FnOnce(&Budget) -> Result<M, ServiceError> + Send + 'static,
        started: impl FnOnce(u32) + Send) -> Driven<M::Output> {
        let run = match self.admit() {
            Ok(run) => run,
            Err(name) => return Driven::Declined(name),
        };
        started(run.id);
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

    /// Takes a waiting session back to run it.
    fn unpark(&self, id: u32) -> Option<(Run<'_, M>, M, Waits)> {
        let Parked { machine, slot, waits } = {
            let mut sessions = self.sessions();
            let parked = sessions.waiting.remove(&id)?;
            sessions.running.insert(id, parked.slot.stop.clone());
            parked
        };
        Some((Run { driver: self, id, slot: Some(slot) }, machine, waits))
    }

    /// Answers a waiting session's need with the WebView's reply and runs it on.
    pub(crate) async fn resume(&self, id: u32, reply: WireReply) -> Driven<M::Output> {
        let Some((run, machine, waits)) = self.unpark(id) else {
            return Driven::Failed("services-session");
        };
        self.answer(run, machine, waits, reply).await
    }

    async fn answer(&self, run: Run<'_, M>, machine: M, waits: Waits, reply: WireReply) -> Driven<M::Output> {
        let stepped = self.step(machine, &run.slot().budget, move |machine, context, budget| {
            interval(budget)?;
            let (reply, _body) = reply.reply(waits, budget)?;
            machine.resume(&mut lock(context), reply, budget)
        }).await;
        match stepped {
            Some((machine, step)) => self.drive(run, machine, step, true).await,
            None => self.leave(run, Driven::Failed(PANIC)),
        }
    }

    /// Drops a session the page no longer answers, or stops it where it runs, and frees bytes kept for it.
    pub(crate) fn cancel(&self, id: u32) {
        let mut sessions = self.sessions();
        if let Some(parked) = sessions.waiting.remove(&id) {
            parked.slot.stop.stop();
        }
        if let Some(stop) = sessions.running.get(&id) {
            stop.stop();
        }
        sessions.kept.remove(&id);
    }

    /// The need with its response bound lowered to what a session of this family reads.
    fn bounded(&self, need: HttpNeed) -> HttpNeed {
        HttpNeed { max_response_bytes: need.max_response_bytes.min(self.caps.response_bytes), ..need }
    }

    async fn drive(&self, run: Run<'_, M>, mut machine: M, mut step: Result<Step<M::Output>, ServiceError>, mut needed: bool) -> Driven<M::Output> {
        loop {
            let need = match step {
                Ok(Step::Done(output)) => return self.finish(run, output),
                Err(error) => return self.leave(run, stopped(error, needed)),
                Ok(Step::Need(need)) => need,
            };
            let sent = needed;
            needed = true;
            let slot = run.slot();
            let answered = match need {
                Need::Http(http) if http.transport == Transport::Native => {
                    let idle = self.policy.idle(&http);
                    self.http.send(self.bounded(http), idle, &slot.stop, &slot.budget).await.map_err(ServiceError::from)
                }
                Need::Wait { ms } => Ok((tokio::select! {
                    biased;
                    () = slot.stop.stopped() => Reply::Cancelled,
                    () = tokio::time::sleep(timeout(ms)) => Reply::Waited,
                }, None)),
                Need::Http(http) => return self.park(run, machine, Asked::Fetch(self.bounded(http)), sent),
                Need::SelectText { html, selector } => {
                    return self.park(run, machine, Asked::SelectText(WireNeed::SelectText { html: WireText::of(&html), selector }), sent);
                }
                need => {
                    let (server, budget) = (self.server.clone(), slot.budget.clone());
                    match off_runtime(move || server.serve(need, &budget)).await {
                        Some(served) => served,
                        None => return self.leave(run, Driven::Failed(PANIC)),
                    }
                }
            };
            let (reply, body) = match answered {
                Ok(answered) => answered,
                Err(error) => return self.leave(run, stopped(error, true)),
            };
            step = match self.step(machine, &slot.budget, move |machine, context, budget| {
                let _body = body;
                interval(budget)?;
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

    /// Ends a session whose machine is done, keeping the bytes the family keeps of its result.
    fn finish(&self, mut run: Run<'_, M>, mut output: M::Output) -> Driven<M::Output> {
        let Some(bytes) = self.keep.and_then(|keep| keep(&mut output)) else {
            return self.leave(run, Driven::Done(output));
        };
        let mut sessions = self.sessions();
        sessions.running.remove(&run.id);
        let slot = run.slot.take().expect("a run holds its slot until it leaves");
        if slot.stop.is_stopped() {
            return Driven::Failed("services-cancelled");
        }
        let kept = Kept { session: run.id, bytes: bytes.len() };
        sessions.kept.insert(run.id, Held { bytes, _reserved: slot.reserved });
        Driven::Kept { output, kept }
    }

    /// Keeps a session that waits for the WebView, with room for the largest reply its need accepts, unless it was
    /// stopped while it ran or the room is not left. `sent` tells whether a request went out before this need.
    fn park(&self, mut run: Run<'_, M>, machine: M, asked: Asked, sent: bool) -> Driven<M::Output> {
        let (need, waits) = match asked {
            Asked::Fetch(http) => {
                let accepts = http.max_response_bytes;
                let room = if self.raw_replies { raw_room(accepts) } else { reply_room(accepts) };
                match run.slot().budget.reserve_owned(room) {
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

/// What a family sets on its driver beyond its caps, and the commands that only some families have.
#[cfg_attr(not(test), allow(dead_code))]
impl<M> Driver<M>
where
    M: Machine + Send + 'static,
    M::Context: Send + 'static,
    M::Output: Send + 'static,
{
    pub(crate) fn with_policy(self, policy: Policy) -> Self {
        Self { policy, ..self }
    }

    /// The server of the needs only this family raises.
    pub(crate) fn serving(self, server: Arc<dyn NeedServer>) -> Self {
        Self { server, ..self }
    }

    /// Keeps the bytes `keep` takes out of a result, for the page to take with [`Self::take`].
    pub(crate) fn keeping(self, keep: fn(&mut M::Output) -> Option<Vec<u8>>) -> Self {
        Self { keep: Some(keep), ..self }
    }

    /// For a family whose page sends response bodies to [`Self::resume_raw`]. Android's IPC carries no raw body, so its
    /// page sends them in base64 and keeps the room for that there.
    pub(crate) fn replying_raw(self) -> Self {
        Self { raw_replies: !cfg!(target_os = "android"), ..self }
    }

    /// The context this driver runs over, for a driver of another family that shares it ([`Self::over`]).
    pub(crate) fn shared(&self) -> &Arc<Shared<M::Context>> {
        &self.shared
    }

    /// The bytes kept for session `id`, which leave the driver with their room; `None` when none are kept for it.
    pub(crate) fn take(&self, id: u32) -> Option<Vec<u8>> {
        self.sessions().kept.remove(&id).map(|held| held.bytes)
    }

    /// [`Self::resume`] with a response whose body arrived as raw IPC bytes, in the frame [`RawHead`] describes. The
    /// head is read and the body copied once, both after the body's length is checked against the need.
    pub(crate) async fn resume_raw(&self, frame: &[u8]) -> Driven<M::Output> {
        let Some(id) = raw_session(frame) else {
            return Driven::Failed("services-reply");
        };
        let Some((run, machine, waits)) = self.unpark(id) else {
            return Driven::Failed("services-session");
        };
        let read = match (&waits, raw_parts(frame)) {
            (Waits::Fetch { accepts, .. }, Some((head, body))) if body.len() as u64 <= accepts.saturating_add(1) => {
                serde_json::from_slice::<RawHead>(head).ok().map(|head| (head, body))
            }
            _ => None,
        };
        let Some((RawHead { status, headers }, body)) = read else {
            return self.leave(run, Driven::Failed("services-reply"));
        };
        let reply = WireReply::Bytes { status, headers, body: body.to_vec() };
        self.answer(run, machine, waits, reply).await
    }
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod extension_tests;
