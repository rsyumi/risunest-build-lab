use super::tests::{Answer, Server};
use super::*;
use risunest_ir::chat::AssetRef;
use risunest_ir::provider::{HttpRequestSpec, ResponseKind};
use risunest_services::translation::Session;
use std::collections::VecDeque;
use std::marker::PhantomData;
use std::sync::mpsc;
use std::time::Instant;

const CAPS: Caps = Caps { sessions: 8, session_bytes: 1 << 20, response_bytes: 1 << 16 };

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
}

fn text(value: &Text) -> String {
    String::from_utf16_lossy(&value.units().collect::<Vec<u16>>())
}

#[derive(Debug)]
struct Output {
    seen: Vec<String>,
    /// The headers of the last response.
    headers: Vec<(String, String)>,
    bytes: Vec<u8>,
    /// Where the context the machine finished with lives, which tells contexts apart.
    context: usize,
}

/// Asks for its needs one after another, does `work` and parses a JSON array of `values` numbers on every event, and
/// finishes with what each reply was and `bytes` bytes.
struct Probe<C> {
    needs: VecDeque<Need>,
    seen: Vec<String>,
    headers: Vec<(String, String)>,
    work: usize,
    values: usize,
    bytes: usize,
    context: PhantomData<fn() -> C>,
}

fn probe<C>(needs: Vec<Need>) -> Probe<C> {
    Probe { needs: needs.into(), seen: Vec::new(), headers: Vec::new(), work: 0, values: 0, bytes: 0, context: PhantomData }
}

impl<C> Probe<C> {
    fn event(&self, budget: &Budget) -> Result<(), ServiceError> {
        budget.work(self.work)?;
        if self.values > 0 {
            risunest_ir::parse_json(&format!("[{}]", vec!["0"; self.values].join(",")), budget)?;
        }
        Ok(())
    }

    fn next(&mut self, context: &mut C) -> Result<Step<Output>, ServiceError> {
        Ok(match self.needs.pop_front() {
            Some(need) => Step::Need(need),
            None => Step::Done(Output {
                seen: std::mem::take(&mut self.seen),
                headers: std::mem::take(&mut self.headers),
                bytes: vec![7; self.bytes],
                context: context as *mut C as usize,
            }),
        })
    }
}

impl<C> Machine for Probe<C> {
    type Context = C;
    type Output = Output;

    fn start(&mut self, context: &mut C, budget: &Budget) -> Result<Step<Output>, ServiceError> {
        self.event(budget)?;
        self.next(context)
    }

    fn resume(&mut self, context: &mut C, reply: Reply, budget: &Budget) -> Result<Step<Output>, ServiceError> {
        if matches!(reply, Reply::Cancelled) {
            return Err(ServiceError::Cancelled);
        }
        self.event(budget)?;
        self.seen.push(match reply {
            Reply::Http(response) => {
                self.headers = response.headers;
                format!("{} {}", response.status, String::from_utf8_lossy(&response.body))
            }
            Reply::Failed { error } => format!("failed {}", text(&error)),
            Reply::Png(png) => format!("png {png:?}"),
            Reply::Waited => "waited".to_owned(),
            _ => "other".to_owned(),
        });
        self.next(context)
    }
}

fn driver<C: Send + 'static>(context: C, caps: Caps) -> Driver<Probe<C>> {
    Driver::new(context, NativeHttp::default(), caps, Pool::new(caps.sessions * caps.session_bytes))
}

fn url(server: &Server, path: &str) -> String {
    format!("http://127.0.0.1:{}{path}", server.port)
}

fn get(url: &str, transport: Transport, idle_timeout_ms: Option<u64>) -> Need {
    let request = HttpRequestSpec { method: HttpMethod::Get, url: url.to_owned(), headers: Vec::new(), body: Vec::new(), response: ResponseKind::Buffered };
    Need::Http(HttpNeed { request, transport, max_response_bytes: 1 << 20, read_body: ReadBody::Always, idle_timeout_ms })
}

fn done(driven: Driven<Output>) -> Output {
    match driven {
        Driven::Done(output) => output,
        other => panic!("not done: {other:?}"),
    }
}

fn waiting(driven: Driven<Output>) -> (u32, WireNeed) {
    match driven {
        Driven::Need { session, need } => (session, need),
        other => panic!("not waiting: {other:?}"),
    }
}

/// Runs `work` on a thread of its own and gives its result, failing when it is still running after twenty seconds.
fn bounded<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    let (sent, result) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = sent.send(work());
    });
    result.recv_timeout(Duration::from_secs(20)).expect("still running after twenty seconds")
}

/// Serves a family's own needs: a letterbox as its image and side, an archive as a failure, and a read that runs until
/// its session stops. A letterbox of side 0 panics.
struct Images {
    runtime_thread: std::thread::ThreadId,
    reading: Mutex<mpsc::Sender<()>>,
}

impl NeedServer for Images {
    fn serve(&self, need: Need, budget: &Budget) -> Result<(Reply, Option<Charge>), ServiceError> {
        assert_ne!(std::thread::current().id(), self.runtime_thread, "served on the async runtime");
        match need {
            Need::Letterbox { side: 0, .. } => panic!("a synthetic panic"),
            Need::Letterbox { image, side } => {
                let png = [image, side.to_le_bytes().to_vec()].concat();
                let held = budget.reserve_owned(png.len())?;
                Ok((Reply::Png(png), Some(held)))
            }
            Need::ArchiveImage { .. } => Ok((Reply::Failed { error: Text::from_str("Error: invalid zip data", budget)? }, None)),
            Need::ReadAsset(_) => {
                lock(&self.reading).send(()).unwrap();
                loop {
                    budget.check()?;
                    std::thread::yield_now();
                }
            }
            _ => Err(ServiceError::Protocol(UNSERVED)),
        }
    }
}

#[test]
fn a_family_serves_the_needs_only_it_raises() {
    let runtime = runtime();
    let budget = Budget::new(limits(1 << 20), Arc::default()).unwrap();
    let (reading, read) = mpsc::channel();
    let server = Arc::new(Images { runtime_thread: std::thread::current().id(), reading: Mutex::new(reading) });
    let images = Arc::new(driver(0usize, Caps { session_bytes: 64 << 10, ..CAPS }).serving(server));
    let run = |needs: Vec<Need>| runtime.block_on(images.start(|_| Ok(probe(needs))));

    let served = done(run(vec![Need::Letterbox { image: vec![1, 2], side: 3 }, Need::ArchiveImage { archive: vec![9], max_entry_bytes: 8 }]));
    assert_eq!(served.seen, ["png [1, 2, 3, 0, 0, 0]", "failed Error: invalid zip data"]);
    // A reply the session cannot hold, a need the family does not serve, and a panic end the session.
    assert!(matches!(run(vec![Need::Letterbox { image: vec![0; 64 << 10], side: 1 }]), Driven::Failed("services-budget")));
    let store = Need::StoreAsset { bytes: Vec::new(), mime: Text::from_str("image/png", &budget).unwrap() };
    assert!(matches!(run(vec![store]), Driven::Failed("services-need")));
    assert!(matches!(run(vec![Need::Letterbox { image: Vec::new(), side: 0 }]), Driven::Failed("services-panic")));
    assert!(images.sessions().running.is_empty() && images.sessions().waiting.is_empty());

    // A need that is being served ends with its session.
    let stop = |action: &dyn Fn(&Driver<Probe<usize>>, u32)| {
        let id = images.sessions().next_id.wrapping_add(1);
        let need = Need::ReadAsset(AssetRef(Text::from_str("synthetic.png", &budget).unwrap()));
        let task = {
            let images = images.clone();
            std::thread::spawn(move || self::runtime().block_on(images.start(move |_| Ok(probe(vec![need])))))
        };
        read.recv().unwrap();
        action(&images, id);
        task.join().unwrap()
    };
    assert!(matches!(stop(&|driver, id| driver.cancel(id)), Driven::Failed("services-cancelled")));
    assert!(matches!(stop(&|driver, _| driver.reset(0)), Driven::Failed("services-cancelled")));
    assert!(images.sessions().running.is_empty());
}

#[test]
fn two_families_keep_their_own_policies() {
    let runtime = runtime();
    let window = Duration::from_millis(100);
    let fixed = driver(0usize, Caps { response_bytes: 4, ..CAPS }).with_policy(Policy { idle: Idle::Fixed(window), max_work: 1000, ..Policy::FIXED_IDLE });
    let per_need = Arc::new(driver(0usize, Caps { response_bytes: 64, ..CAPS }).with_policy(Policy { max_work: 500, ..Policy::PER_NEED }));

    // Each lowers a need's response bound to its own.
    for (family, bound) in [(&fixed, 4), (&*per_need, 64)] {
        let need = get("https://webview.invalid/", Transport::WebView, None);
        let (session, need) = waiting(runtime.block_on(family.start(move |_| Ok(probe(vec![need])))));
        assert!(matches!(need, WireNeed::Fetch { max_response_bytes, .. } if max_response_bytes == bound), "{need:?}");
        family.cancel(session);
    }

    // Each bounds an event's work by its own limit.
    let busy = || {
        let mut busy = probe::<usize>(Vec::new());
        busy.work = 600;
        busy
    };
    assert!(matches!(runtime.block_on(fixed.start(move |_| Ok(busy()))), Driven::Done(_)));
    assert!(matches!(runtime.block_on(per_need.start(move |_| Ok(busy()))), Driven::Declined("services-budget")));

    // Silence: the fixed window ends any request of its family, a need's own window ends that request, and a need
    // that names none waits past both.
    let held = Server::start(|_| Answer::Hold);
    let (arrived, arrival) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    let late = Server::start(move |_| {
        arrived.send(Instant::now()).unwrap();
        released.recv().unwrap();
        Answer::Respond { status: 200, body: b"late".to_vec() }
    });
    let unbounded = {
        let (per_need, need) = (per_need.clone(), get(&url(&late, "/"), Transport::Native, None));
        std::thread::spawn(move || self::runtime().block_on(per_need.start(move |_| Ok(probe(vec![need])))))
    };
    let arrived = arrival.recv().unwrap();
    let silent = get(&url(&held, "/"), Transport::Native, None);
    let seen = done(runtime.block_on(fixed.start(move |_| Ok(probe(vec![silent]))))).seen;
    assert!(seen[0].starts_with("failed "), "{seen:?}");
    let (named, family) = (get(&url(&held, "/"), Transport::Native, Some(100)), per_need.clone());
    let seen = done(bounded(move || self::runtime().block_on(family.start(move |_| Ok(probe(vec![named])))))).seen;
    assert!(seen[0].starts_with("failed "), "{seen:?}");
    assert!(arrived.elapsed() > window);
    release.send(()).unwrap();
    assert_eq!(done(unbounded.join().unwrap()).seen, ["200 late"]);
}

#[test]
fn every_event_starts_an_interval_of_work_and_values() {
    let runtime = runtime();
    let server = Server::start(|_| Answer::Respond { status: 200, body: b"ok".to_vec() });
    // Events of 600 each fit a limit of 1000: a start, then a native response, a wait and a page reply. Parsing 600
    // numbers takes more work than that, so the JSON value limit has a family of its own.
    let policies = [Policy { max_work: 1000, ..Policy::PER_NEED }, Policy { max_values: 1000, ..Policy::PER_NEED }];
    for (policy, (work, values)) in policies.into_iter().zip([(600, 0), (0, 600)]) {
        let family = driver(0usize, CAPS).with_policy(policy);
        let webview = get("https://webview.invalid/", Transport::WebView, None);
        let needs = vec![get(&url(&server, "/"), Transport::Native, None), Need::Wait { ms: 0.0 }, webview];
        let (session, _) = waiting(runtime.block_on(family.start(move |_| {
            let mut busy = probe(needs);
            (busy.work, busy.values) = (work, values);
            Ok(busy)
        })));
        let reply = WireReply::Response { status: 200, headers: Vec::new(), body: "cGFnZQ==".to_owned() };
        assert_eq!(done(runtime.block_on(family.resume(session, reply))).seen, ["200 ok", "waited", "200 page"]);
    }
}

#[test]
fn kept_bytes_leave_once_and_hold_their_session() {
    let runtime = runtime();
    let keep = |output: &mut Output| (!output.bytes.is_empty()).then(|| std::mem::take(&mut output.bytes));
    let result = |bytes: usize| {
        let mut machine = probe::<usize>(Vec::new());
        machine.bytes = bytes;
        machine
    };
    let kept = |driven: Driven<Output>| match driven.respond_kept(|output, kept| (output.bytes, kept)) {
        ServiceResponse::Done { done: (bytes, Some(kept)) } if bytes.is_empty() => kept,
        other => panic!("nothing kept: {other:?}"),
    };
    let caps = Caps { sessions: 3, ..CAPS };
    let images = Driver::<Probe<usize>>::new(0, NativeHttp::default(), caps, Pool::new(2 * caps.session_bytes)).keeping(keep);
    let start = |bytes: usize| runtime.block_on(images.start(move |_| Ok(result(bytes))));

    let first = kept(start(5));
    assert_eq!(first.bytes, 5);
    assert_eq!(serde_json::to_value(first).unwrap(), serde_json::json!({ "session": first.session, "bytes": 5 }));
    assert_eq!(images.take(first.session), Some(vec![7; 5]));
    assert_eq!(images.take(first.session), None);
    // A result with nothing to keep is done as before.
    assert!(matches!(start(0), Driven::Done(_)));

    // Until they are taken, kept bytes hold their session's room, which a cancel and a page start give back.
    let cancelled = kept(start(1));
    let reset = kept(start(1));
    assert!(matches!(start(1), Driven::Declined("services-memory")));
    images.cancel(cancelled.session);
    assert_eq!(images.take(cancelled.session), None);
    let after_cancel = kept(start(1));
    images.reset(0);
    assert_eq!((images.take(reset.session), images.take(after_cancel.session)), (None, None));
    kept(start(1));

    // And they count as sessions.
    let counted = Driver::<Probe<usize>>::new(0, NativeHttp::default(), Caps { sessions: 2, ..CAPS }, Pool::new(4 * CAPS.session_bytes)).keeping(keep);
    let start = |bytes: usize| runtime.block_on(counted.start(move |_| Ok(result(bytes))));
    let taken = kept(start(1));
    kept(start(1));
    assert!(matches!(start(1), Driven::Declined("services-sessions")));
    assert_eq!(counted.take(taken.session), Some(vec![7]));
    kept(start(1));
}

fn frame(session: u32, head: &str, body: &[u8]) -> Vec<u8> {
    [&session.to_le_bytes()[..], &(head.len() as u32).to_le_bytes(), head.as_bytes(), body].concat()
}

#[test]
fn a_raw_reply_answers_the_fetch_its_session_waits_for() {
    let runtime = runtime();
    let family = driver(0usize, CAPS);
    let budget = Budget::new(limits(1 << 20), Arc::default()).unwrap();
    let park = |need: Need| waiting(runtime.block_on(family.start(move |_| Ok(probe(vec![need]))))).0;
    let fetch = |accepts: u64| match get("https://webview.invalid/", Transport::WebView, None) {
        Need::Http(http) => park(Need::Http(HttpNeed { max_response_bytes: accepts, ..http })),
        _ => unreachable!(),
    };
    let resume = |frame: Vec<u8>| runtime.block_on(family.resume_raw(&frame));
    let head = r#"{"status":201,"headers":[["x-synthetic","yes"]]}"#;

    let answered = done(resume(frame(fetch(4), head, b"body")));
    assert_eq!((answered.seen, answered.headers), (vec!["201 body".to_owned()], vec![("x-synthetic".to_owned(), "yes".to_owned())]));
    // One byte past the need fails the request, as a longer WebView body does; more is not an answer.
    assert_eq!(done(resume(frame(fetch(4), head, b"bodyX"))).seen, [format!("failed {}", too_large(4))]);
    let session = fetch(4);
    assert!(matches!(resume(frame(session, head, b"bodyXY")), Driven::Failed("services-reply")));
    assert!(matches!(resume(frame(session, head, b"")), Driven::Failed("services-session")));
    // A head that is not one and a need that is not a fetch end the session; a frame without a session ends none.
    let session = fetch(4);
    assert!(matches!(resume(frame(session, r#"{"status":201}"#, b"")), Driven::Failed("services-reply")));
    assert!(matches!(resume(frame(session, head, b"")), Driven::Failed("services-session")));
    let select = park(Need::SelectText { html: Text::from_str("<p>", &budget).unwrap(), selector: "p" });
    assert!(matches!(resume(frame(select, head, b"")), Driven::Failed("services-reply")));
    assert!(matches!(resume(vec![1, 0]), Driven::Failed("services-reply")));
    assert!(family.sessions().waiting.is_empty() && family.sessions().running.is_empty());

    // A family whose page replies raw gives a parked fetch one byte past what it accepts; any other gives the base64
    // text of that and the bytes it decodes to.
    let sized = |room: usize| Caps { session_bytes: Budget::context_bytes() + room, response_bytes: 4, ..CAPS };
    let webview = || Ok(probe(vec![get("https://webview.invalid/", Transport::WebView, None)]));
    let raw = driver(0usize, sized(5)).replying_raw();
    let (session, _) = waiting(runtime.block_on(raw.start(move |_| webview())));
    assert_eq!(done(runtime.block_on(raw.resume_raw(&frame(session, head, b"body")))).seen, ["201 body"]);
    for tight in [driver(0usize, sized(4)).replying_raw(), driver(0usize, sized(5))] {
        assert!(matches!(runtime.block_on(tight.start(move |_| webview())), Driven::Declined("services-budget")));
    }

    // Only a raw body is taken; the page sends any other reply as JSON.
    assert_eq!(raw_frame(&tauri::ipc::InvokeBody::Raw(vec![1, 2])), Ok(&[1u8, 2][..]));
    let unavailable = raw_frame(&tauri::ipc::InvokeBody::Json(serde_json::json!([1, 2]))).unwrap_err();
    assert_eq!(serde_json::to_value(unavailable).unwrap(), serde_json::json!({ "code": "raw-body-unavailable" }));
}

#[test]
fn families_over_one_context_see_it_and_end_with_one_page_start() {
    let runtime = runtime();
    let budget = Budget::new(limits(1 << 20), Arc::default()).unwrap();
    let translation = super::translation::TranslationState::new(NativeHttp::default());
    let speech = Arc::new(Driver::<Probe<Session>>::over(translation.context(), NativeHttp::default(), CAPS, Pool::new(CAPS.sessions * CAPS.session_bytes)));
    let address = |context: &Arc<Mutex<Session>>| &*lock(context) as *const Session as usize;
    let finished = || done(runtime.block_on(speech.start(|_| Ok(probe(Vec::new()))))).context;

    let before = translation.context().context();
    assert_eq!(finished(), address(&before));
    let parked = {
        let need = get("https://webview.invalid/", Transport::WebView, None);
        waiting(runtime.block_on(speech.start(move |_| Ok(probe(vec![need]))))).0
    };
    let id = speech.sessions().next_id.wrapping_add(1);
    let running = {
        let speech = speech.clone();
        std::thread::spawn(move || self::runtime().block_on(speech.start(|_| Ok(probe(vec![Need::Wait { ms: 20_000.0 }])))))
    };
    while !speech.sessions().running.contains_key(&id) {
        std::thread::yield_now();
    }

    // The translation reset that a page start makes ends the other family's sessions and gives both the new context.
    translation.reset();
    assert!(matches!(running.join().unwrap(), Driven::Failed("services-cancelled")));
    let reply = WireReply::Failed { error: WireText::of(&Text::from_str("TypeError: Failed to fetch", &budget).unwrap()) };
    assert!(matches!(runtime.block_on(speech.resume(parked, reply)), Driven::Failed("services-session")));
    let after = translation.context().context();
    assert!(!Arc::ptr_eq(&before, &after));
    assert_eq!(finished(), address(&after));
}
