//! Claude retrieval caching (`claudeRetrivalCaching`) as the WebView observer `registerClaudeObserver` runs it. One
//! process-wide slot holds the last Anthropic request, replaced on every registration. One 20-second interval, started
//! by the first registration and never stopped, sends that request again with `max_tokens` set to 10 once 4.5 minutes
//! have passed since the registration or the last keep-alive, at most five times per registration. A keep-alive the
//! WebView would see fail is sent again at once, up to three more times.

use super::{
    ollama_decode::Cancellation,
    ollama_transport::{TransportContext, TransportLimits},
    owner::OwnerLimits,
    provider_http::{self as http, BufferedResponse},
};
use async_trait::async_trait;
use risunest_ir::{self as ir, json, provider::HttpRequestSpec, Budget, Text, Value};
use std::{sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError}, time::{Duration, SystemTime, UNIX_EPOCH}};
use tokio::task::JoinHandle;

#[cfg_attr(test, allow(dead_code))]
const TICK: Duration = Duration::from_secs(20);
const QUIET_MS: i64 = 270_000;
const FIRES: u32 = 5;
const REPEATS: u32 = 3;
const MAX_TOKENS: f64 = 10.0;
const SOURCE: &str = "native-generation-anthropic-keepalive";

/// The wall clock `Date.now()` reads and the interval the timer waits with.
pub(super) trait Clock: Send + Sync + 'static {
    fn now_ms(&self) -> i64;
    fn ticks(&self) -> Box<dyn Ticks>;
    /// Called when a keep-alive and its repeats have ended.
    fn fire_ended(&self) {}
}

#[async_trait]
pub(super) trait Ticks: Send {
    async fn tick(&mut self);
}

#[cfg_attr(test, allow(dead_code))]
struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(after) => i64::try_from(after.as_millis()).unwrap_or(i64::MAX),
            Err(before) => i64::try_from(before.duration().as_millis()).map_or(i64::MIN, |ms| -ms),
        }
    }

    fn ticks(&self) -> Box<dyn Ticks> {
        let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + TICK, TICK);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        Box::new(Interval(interval))
    }
}

#[cfg_attr(test, allow(dead_code))]
struct Interval(tokio::time::Interval);

#[async_trait]
impl Ticks for Interval {
    async fn tick(&mut self) { self.0.tick().await; }
}

// The request exactly as it was sent: its URL, its headers with the key, and its body.
struct Registered { spec: HttpRequestSpec, limits: TransportLimits }

#[derive(Default)]
struct State { last: Option<Arc<Registered>>, load_ms: i64, fires: u32, timer: Option<JoinHandle<()>> }

impl State {
    fn register(&mut self, registered: Registered, now_ms: i64) {
        self.last = Some(Arc::new(registered));
        self.load_ms = now_ms;
        self.fires = 0;
    }

    // One tick of the interval: the request to send again, if a keep-alive is due.
    fn tick(&mut self, now_ms: i64) -> Option<Arc<Registered>> {
        if self.load_ms > now_ms.saturating_sub(QUIET_MS) || self.fires >= FIRES { return None; }
        let due = self.last.clone()?;
        self.load_ms = now_ms;
        self.fires += 1;
        Some(due)
    }
}

pub(super) struct KeepAlive { clock: Arc<dyn Clock>, compat: ir::Limits, state: Mutex<State> }

impl KeepAlive {
    pub(super) fn new(clock: Arc<dyn Clock>) -> Arc<Self> {
        Arc::new(Self { clock, compat: OwnerLimits::production().compat, state: Mutex::new(State::default()) })
    }

    fn state(&self) -> MutexGuard<'_, State> { self.state.lock().unwrap_or_else(PoisonError::into_inner) }

    pub(super) fn register(self: &Arc<Self>, spec: &HttpRequestSpec, limits: TransportLimits) {
        let registered = Registered { spec: spec.clone(), limits };
        let now_ms = self.clock.now_ms();
        let mut state = self.state();
        state.register(registered, now_ms);
        if state.timer.as_ref().is_none_or(JoinHandle::is_finished) {
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                state.timer = Some(runtime.spawn(self.clone().run()));
            }
        }
    }

    // A keep-alive never waits for the previous one, as the interval does not.
    async fn run(self: Arc<Self>) {
        let mut ticks = self.clock.ticks();
        loop {
            ticks.tick().await;
            let now_ms = self.clock.now_ms();
            let due = self.state().tick(now_ms);
            if let Some(request) = due { drop(tokio::spawn(self.clone().fire(request))); }
        }
    }

    // Each repeat sends what the slot holds by then, as the observer reads its last request again.
    async fn fire(self: Arc<Self>, mut request: Arc<Registered>) {
        for repeat in 0..=REPEATS {
            if !self.failed(&request).await || repeat == REPEATS { break; }
            let Some(last) = self.state().last.clone() else { break };
            request = last;
        }
        self.clock.fire_ended();
    }

    // Whether the WebView would see a status of 400 or more. On the native builds it reads a request that failed and a
    // reply that is not JSON as status 400. Nothing of the attempt is kept or shown.
    async fn failed(&self, request: &Registered) -> bool {
        let Ok(context) = TransportContext::new(self.compat, Cancellation::new()) else { return true };
        let Some(spec) = keep_alive_request(&request.spec, &context.budget) else { return true };
        let Ok(opened) = http::exchange(spec, request.limits, &context, SOURCE).await else { return true };
        !matches!(http::read_buffered(opened, request.limits, &context).await,
            Ok(BufferedResponse::Json { status, .. }) if status < 400)
    }
}

// The registered request with `max_tokens` set to 10 on a copy of its body, `stream` kept as sent.
fn keep_alive_request(spec: &HttpRequestSpec, budget: &Budget) -> Option<HttpRequestSpec> {
    let mut body = json::parse_json(std::str::from_utf8(&spec.body).ok()?, budget).ok()?;
    body.define(Text::from_str("max_tokens", budget).ok()?, Value::Number(MAX_TOKENS), budget).ok()?;
    let text = json::stringify(&body, budget).ok()??;
    let body = match text.as_unicode() {
        Some(plain) => plain.as_bytes().to_vec(),
        None => String::from_utf16_lossy(&text.units().collect::<Vec<u16>>()).into_bytes(),
    };
    Some(HttpRequestSpec { method: spec.method, url: spec.url.clone(), headers: spec.headers.clone(), body, response: spec.response })
}

#[cfg_attr(test, allow(dead_code))]
fn process() -> &'static Arc<KeepAlive> {
    static PROCESS: OnceLock<Arc<KeepAlive>> = OnceLock::new();
    PROCESS.get_or_init(|| KeepAlive::new(Arc::new(SystemClock)))
}

/// Keeps `spec` as this process's last Anthropic request for retrieval caching.
#[cfg(not(test))]
pub(super) fn register(spec: &HttpRequestSpec, limits: TransportLimits) { process().register(spec, limits); }

// A test keeps the requests to its own loopback origin, so no timer outlives it or crosses into another test.
#[cfg(test)]
pub(super) fn register(spec: &HttpRequestSpec, limits: TransportLimits) {
    if let Some(owner) = tests::owner_of(&spec.url) { owner.register(spec, limits); }
}

#[cfg(test)]
#[path = "anthropic_keepalive_tests.rs"]
pub(super) mod tests;
