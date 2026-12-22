use super::*;
use crate::native_generation::{
    anthropic_transport::{self, tests::{config, messages, Sink, KEY}},
    ollama_transport_tests::generation::loopback::{respond, serve, End, Reply},
};
use risunest_ir::provider::{HttpMethod, ResponseKind};
use serde_json::json;
use std::sync::{atomic::{AtomicI64, Ordering}, Weak};
use tokio::sync::{mpsc, oneshot, watch};

pub(in crate::native_generation) const REGISTERED_AT: i64 = 1_767_225_600_000;
pub(in crate::native_generation) const TICK_MS: i64 = 20_000;
// A guard against a hung timer, not a timing assertion.
const HANG: Duration = Duration::from_secs(30);

// The driven instances by the loopback origin their requests go to.
static OWNERS: Mutex<Vec<(String, Weak<KeepAlive>)>> = Mutex::new(Vec::new());

pub(super) fn owner_of(url: &str) -> Option<Arc<KeepAlive>> {
    let owners = OWNERS.lock().unwrap_or_else(PoisonError::into_inner);
    owners.iter().find(|(origin, _)| url.strip_prefix(origin.as_str()).is_some_and(|path| path.starts_with('/')))
        .and_then(|(_, owner)| owner.upgrade())
}

struct DrivenClock {
    now_ms: AtomicI64,
    ticks: Mutex<Option<mpsc::UnboundedReceiver<oneshot::Sender<()>>>>,
    next: mpsc::UnboundedSender<oneshot::Sender<()>>,
    ended: watch::Sender<u32>,
}

impl Clock for DrivenClock {
    fn now_ms(&self) -> i64 { self.now_ms.load(Ordering::SeqCst) }

    fn ticks(&self) -> Box<dyn Ticks> {
        let receiver = self.ticks.lock().unwrap().take().expect("one interval per driven instance");
        Box::new(DrivenTicks { receiver, handled: None })
    }

    fn fire_ended(&self) { self.ended.send_modify(|count| *count += 1); }
}

struct DrivenTicks { receiver: mpsc::UnboundedReceiver<oneshot::Sender<()>>, handled: Option<oneshot::Sender<()>> }

#[async_trait]
impl Ticks for DrivenTicks {
    // The interval asks for its next tick only once it has handled the previous one, which is when the test hears of it.
    async fn tick(&mut self) {
        if let Some(handled) = self.handled.take() { let _ = handled.send(()); }
        match self.receiver.recv().await {
            Some(handled) => self.handled = Some(handled),
            None => std::future::pending::<()>().await,
        }
    }
}

/// A retrieval caching instance on a driven clock. It receives the registrations of requests sent to `origin`.
pub(in crate::native_generation) struct Driven { keep: Arc<KeepAlive>, clock: Arc<DrivenClock>, origin: String }

impl Driven {
    pub(in crate::native_generation) fn new(origin: &str, now_ms: i64) -> Self {
        let (next, receiver) = mpsc::unbounded_channel();
        let clock = Arc::new(DrivenClock { now_ms: AtomicI64::new(now_ms), ticks: Mutex::new(Some(receiver)), next, ended: watch::channel(0).0 });
        let keep = KeepAlive::new(clock.clone());
        OWNERS.lock().unwrap_or_else(PoisonError::into_inner).push((origin.to_owned(), Arc::downgrade(&keep)));
        Self { keep, clock, origin: origin.to_owned() }
    }

    /// The interval's next tick at `now_ms`, once the timer has handled it.
    pub(in crate::native_generation) async fn tick_at(&self, now_ms: i64) {
        self.clock.now_ms.store(now_ms, Ordering::SeqCst);
        let (handled, done) = oneshot::channel();
        self.clock.next.send(handled).expect("the driven clock keeps its receiver");
        tokio::time::timeout(HANG, done).await.expect("the keep-alive interval did not handle its tick").expect("the interval ended");
    }

    pub(in crate::native_generation) fn holds_request(&self) -> bool { self.keep.state().last.is_some() }

    pub(in crate::native_generation) fn fires(&self) -> u32 { self.keep.state().fires }

    /// Waits until `count` keep-alives have ended with their repeats.
    pub(in crate::native_generation) async fn fires_ended(&self, count: u32) {
        let mut ended = self.clock.ended.subscribe();
        tokio::time::timeout(HANG, ended.wait_for(|ended| *ended >= count)).await.expect("a keep-alive did not end").unwrap();
    }
}

impl Drop for Driven {
    fn drop(&mut self) {
        let keep = Arc::downgrade(&self.keep);
        OWNERS.lock().unwrap_or_else(PoisonError::into_inner)
            .retain(|(origin, owner)| !(*origin == self.origin && Weak::ptr_eq(owner, &keep)));
    }
}

fn spec(url: String, body: &str) -> HttpRequestSpec {
    HttpRequestSpec { method: HttpMethod::Post, url, headers: vec![("Content-Type".into(), "application/json".into()), ("x-api-key".into(), KEY.into())],
        body: body.as_bytes().to_vec(), response: ResponseKind::Buffered }
}

fn registered(body: &str) -> Registered {
    Registered { spec: spec("http://127.0.0.1:1/v1/messages".into(), body), limits: OwnerLimits::production().transport }
}

// The ticks of the interval started at 0 on which a keep-alive is due, with the body it sends.
fn due(state: &mut State, ticks: std::ops::RangeInclusive<i64>) -> Vec<(i64, Vec<u8>)> {
    ticks.filter_map(|tick| state.tick(tick * TICK_MS).map(|request| (tick, request.spec.body.clone()))).collect()
}

fn ticks_of(due: &[(i64, Vec<u8>)]) -> Vec<i64> { due.iter().map(|(tick, _)| *tick).collect() }

#[test]
fn a_keep_alive_is_due_on_the_first_tick_4_5_minutes_after_the_last_and_at_most_five_times() {
    let mut state = State::default();
    state.register(registered("{}"), 0);
    assert_eq!(ticks_of(&due(&mut state, 1..=200)), [14, 28, 42, 56, 70]);
    // The interval keeps the phase of its first registration, and exactly 4.5 minutes is enough.
    let mut state = State::default();
    state.register(registered("{}"), 10_000);
    assert_eq!(ticks_of(&due(&mut state, 1..=20)), [14]);
}

#[test]
fn a_new_registration_replaces_the_request_and_restarts_the_wait_and_the_count() {
    let mut state = State::default();
    state.register(registered(r#"{"first":1}"#), 0);
    assert_eq!(ticks_of(&due(&mut state, 1..=100)), [14, 28, 42, 56, 70]);
    state.register(registered(r#"{"second":2}"#), 100 * TICK_MS);
    let again = due(&mut state, 101..=200);
    assert_eq!(ticks_of(&again), [114, 128, 142, 156, 170]);
    assert!(again.iter().all(|(_, body)| body == br#"{"second":2}"#));
    // A registration before a keep-alive is due waits 4.5 minutes from itself.
    let mut state = State::default();
    state.register(registered("{}"), 0);
    assert_eq!(ticks_of(&due(&mut state, 1..=10)), Vec::<i64>::new());
    state.register(registered("{}"), 10 * TICK_MS);
    assert_eq!(ticks_of(&due(&mut state, 11..=30)), [24]);
}

const BODY: &str = r#"{"model":"synthetic","max_tokens":1000,"messages":[{"role":"user","content":"Hi"}],"stream":false}"#;
const KEEP_ALIVE_BODY: &str = r#"{"model":"synthetic","max_tokens":10,"messages":[{"role":"user","content":"Hi"}],"stream":false}"#;

#[tokio::test]
async fn a_keep_alive_the_webview_reads_as_failed_is_sent_up_to_three_more_times() {
    let json = |status: &str, body: &str| respond(status, &[("Content-Type", "application/json")], vec![body.as_bytes().to_vec()], End::Finish);
    let stream = || respond("200 OK", &[("Content-Type", "text/event-stream")], vec![b"event: ping\ndata: {}\n\n".to_vec()], End::Finish);
    let ok = r#"{"content":[]}"#;
    let cases: Vec<(&str, Vec<Reply>, usize)> = vec![
        ("JSON 200", vec![json("200 OK", ok)], 1),
        ("JSON 399", vec![json("399 Synthetic", ok)], 1),
        ("JSON 400", (0..5).map(|_| json("400 Bad Request", r#"{"type":"error"}"#)).collect(), 4),
        ("JSON 529 then 200", vec![json("529 Overloaded", "{}"), json("200 OK", ok)], 2),
        // The Tauri fetch adapter reads a reply that is not JSON, a streamed one included, as status 400.
        ("event stream 200", (0..5).map(|_| stream()).collect(), 4),
        ("connection closed", Vec::new(), 4),
    ];
    for (label, replies, expected) in cases {
        let server = serve(|_, _| replies).await;
        let driven = Driven::new(&server.origin, REGISTERED_AT);
        driven.keep.register(&spec(format!("{}/v1/messages", server.origin), BODY), OwnerLimits::production().transport);
        driven.tick_at(REGISTERED_AT + 14 * TICK_MS).await;
        assert_eq!(driven.fires(), 1, "{label}");
        driven.fires_ended(1).await;
        let requests = server.requests();
        assert_eq!(requests.len(), expected, "{label}");
        for request in requests {
            assert_eq!((request.method.as_str(), request.path.as_str()), ("POST", "/v1/messages"), "{label}");
            assert_eq!(request.header("x-api-key"), Some(KEY), "{label}");
            assert_eq!(String::from_utf8(request.body).unwrap(), KEEP_ALIVE_BODY, "{label}");
        }
    }
}

#[tokio::test]
async fn a_streamed_send_keeps_its_request_with_stream_kept_and_ten_tokens() {
    let rejected = respond("500 Internal Server Error", &[], vec![b"Unavailable".to_vec()], End::Finish);
    let streamed = || respond("200 OK", &[("Content-Type", "text/event-stream")], vec![b"event: ping\ndata: {}\n\n".to_vec()], End::Finish);
    let server = serve(|_, _| std::iter::once(rejected).chain((0..4).map(|_| streamed())).collect()).await;
    let driven = Driven::new(&server.origin, REGISTERED_AT);
    let limits = OwnerLimits::production();
    let context = TransportContext::new(limits.compat, Cancellation::new()).unwrap();
    let config = config(format!("{}/v1/messages", server.origin), json!({}), &context.budget)
        .with_streaming(true).with_retrieval_caching(true);
    let mut sink = Sink::default();
    drop(anthropic_transport::generate_streamed(messages(&context.budget), &config, limits.transport, &context, &mut sink).await);
    assert!(driven.holds_request(), "the streamed send kept no request");
    let sent = String::from_utf8(server.requests()[0].body.clone()).unwrap();
    assert!(sent.contains(r#""max_tokens":1000"#) && sent.contains(r#""stream":true"#), "{sent}");
    driven.tick_at(REGISTERED_AT + 14 * TICK_MS).await;
    driven.fires_ended(1).await;
    let requests = server.requests();
    // The reply to a streamed keep-alive is not JSON, which the WebView on the native builds reads as a failure.
    assert_eq!(requests.len(), 5);
    for request in &requests[1..] {
        assert_eq!(request.header("x-api-key"), Some(KEY));
        assert_eq!(String::from_utf8(request.body.clone()).unwrap(), sent.replacen(r#""max_tokens":1000"#, r#""max_tokens":10"#, 1));
    }
}
