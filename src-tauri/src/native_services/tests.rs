use super::*;
use risunest_ir::provider::{HttpRequestSpec, ResponseKind};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

/// A request as a loopback server read it: header names in lower case, values as the bytes sent.
#[derive(Debug, Clone)]
pub(crate) struct Received {
    pub(crate) method: String,
    pub(crate) target: String,
    pub(crate) headers: Vec<(String, Vec<u8>)>,
    pub(crate) body: Vec<u8>,
}

pub(crate) enum Answer {
    Respond { status: u16, body: Vec<u8> },
    /// A response with these headers too.
    Headed { status: u16, headers: Vec<(&'static str, String)>, body: Vec<u8> },
    /// A complete wire response, including headers that are not UTF-8.
    Raw(Vec<u8>),
    /// Close the connection without a response.
    Close,
    /// Keep the connection open without answering.
    Hold,
}

/// An HTTP/1.1 server on a loopback port that answers each request with what `answer` gives for it.
pub(crate) struct Server {
    pub(crate) port: u16,
    received: Arc<Mutex<Vec<Received>>>,
    /// Held connections the client has closed.
    closed: Arc<AtomicUsize>,
}

fn read_request(stream: &mut TcpStream) -> Option<Received> {
    let mut data = Vec::new();
    let mut buffer = [0u8; 4096];
    let head_end = loop {
        if let Some(at) = data.windows(4).position(|window| window == b"\r\n\r\n") {
            break at;
        }
        let read = stream.read(&mut buffer).ok()?;
        if read == 0 {
            return None;
        }
        data.extend_from_slice(&buffer[..read]);
    };
    let head = data[..head_end].to_vec();
    let mut lines = head.split(|&byte| byte == b'\n').map(|line| line.strip_suffix(b"\r").unwrap_or(line));
    let request_line = String::from_utf8_lossy(lines.next()?).into_owned();
    let mut parts = request_line.split(' ');
    let (method, target) = (parts.next()?.to_owned(), parts.next()?.to_owned());
    let headers: Vec<(String, Vec<u8>)> = lines.filter(|line| !line.is_empty()).map(|line| {
        let colon = line.iter().position(|&byte| byte == b':').unwrap_or(line.len());
        let value = line.get(colon + 1..).unwrap_or_default();
        let start = value.iter().position(|byte| !byte.is_ascii_whitespace()).unwrap_or(value.len());
        (String::from_utf8_lossy(&line[..colon]).to_ascii_lowercase(), value[start..].to_vec())
    }).collect();
    let length = headers.iter().find(|(name, _)| name == "content-length")
        .and_then(|(_, value)| std::str::from_utf8(value).ok()?.parse::<usize>().ok()).unwrap_or(0);
    let mut body = data[head_end + 4..].to_vec();
    while body.len() < length {
        let read = stream.read(&mut buffer).ok()?;
        if read == 0 {
            return None;
        }
        body.extend_from_slice(&buffer[..read]);
    }
    Some(Received { method, target, headers, body })
}

impl Server {
    pub(crate) fn start(answer: impl Fn(&Received) -> Answer + Send + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let received = Arc::new(Mutex::new(Vec::new()));
        let closed = Arc::new(AtomicUsize::new(0));
        let (log, closes) = (received.clone(), closed.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let Some(request) = read_request(&mut stream) else { continue };
                let reply = answer(&request);
                log.lock().unwrap().push(request);
                let (status, headers, body) = match reply {
                    Answer::Respond { status, body } => (status, Vec::new(), body),
                    Answer::Headed { status, headers, body } => (status, headers, body),
                    Answer::Raw(bytes) => {
                        let _ = stream.write_all(&bytes);
                        continue;
                    }
                    Answer::Close => continue,
                    Answer::Hold => {
                        let closes = closes.clone();
                        std::thread::spawn(move || {
                            let mut buffer = [0u8; 64];
                            while matches!(stream.read(&mut buffer), Ok(read) if read > 0) {}
                            closes.fetch_add(1, Ordering::SeqCst);
                        });
                        continue;
                    }
                };
                let mut head = format!("HTTP/1.1 {status} Synthetic\r\ncontent-length: {}\r\nconnection: close\r\n", body.len());
                for (name, value) in headers {
                    head.push_str(&format!("{name}: {value}\r\n"));
                }
                head.push_str("\r\n");
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
            }
        });
        Self { port, received, closed }
    }

    pub(crate) fn received(&self) -> Vec<Received> {
        self.received.lock().unwrap().clone()
    }

    fn closed(&self) -> usize {
        self.closed.load(Ordering::SeqCst)
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }
}

const CAPS: Caps = Caps { sessions: 64, session_bytes: 8 << 20, response_bytes: 1 << 20 };

fn budget() -> Budget {
    Budget::new(limits(CAPS.session_bytes), Arc::new(AtomicBool::new(false))).unwrap()
}

fn text(value: &Text) -> String {
    String::from_utf16_lossy(&value.units().collect::<Vec<u16>>())
}

/// Asks for its needs one after another and returns what each reply was. The context counts the finished machines.
struct Toy {
    needs: VecDeque<Need>,
    seen: Vec<String>,
    decline: Option<(&'static str, usize)>,
    /// Bytes the machine holds once it has started.
    holds: usize,
    charge: Option<risunest_ir::budget::Charge>,
    /// Panics once it has seen this many replies.
    panics: Option<usize>,
    /// The needs it has asked for so far.
    asked: Arc<AtomicUsize>,
}

impl Toy {
    fn new(needs: Vec<Need>) -> Self {
        Self { needs: needs.into(), seen: Vec::new(), decline: None, holds: 0, charge: None, panics: None, asked: Arc::default() }
    }

    fn next(&mut self, context: &mut usize) -> Result<Step<Vec<String>>, ServiceError> {
        assert_ne!(self.panics, Some(self.seen.len()), "a synthetic panic");
        if let Some((name, after)) = self.decline {
            if self.seen.len() == after {
                return Err(ServiceError::Unsupported(name));
            }
        }
        Ok(match self.needs.pop_front() {
            Some(need) => {
                self.asked.fetch_add(1, Ordering::SeqCst);
                Step::Need(need)
            }
            None => {
                *context += 1;
                Step::Done(std::mem::take(&mut self.seen))
            }
        })
    }
}

impl Machine for Toy {
    type Context = usize;
    type Output = Vec<String>;

    fn start(&mut self, context: &mut usize, budget: &Budget) -> Result<Step<Vec<String>>, ServiceError> {
        budget.check()?;
        self.charge = Some(budget.reserve_owned(self.holds)?);
        self.next(context)
    }

    fn resume(&mut self, context: &mut usize, reply: Reply, budget: &Budget) -> Result<Step<Vec<String>>, ServiceError> {
        if matches!(reply, Reply::Cancelled) {
            return Err(ServiceError::Cancelled);
        }
        budget.check()?;
        self.seen.push(match reply {
            Reply::Http(response) => format!("{} {}", response.status, String::from_utf8_lossy(&response.body)),
            Reply::Failed { error } => format!("failed {}", text(&error)),
            Reply::Waited => "waited".to_owned(),
            Reply::SelectedText(found) => format!("selected {:?}", found.as_ref().map(text)),
            _ => "other".to_owned(),
        });
        self.next(context)
    }
}

fn fetch(url: &str, transport: Transport, max_response_bytes: u64) -> Need {
    let request = HttpRequestSpec {
        method: HttpMethod::Post,
        url: url.to_owned(),
        headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
        body: b"{\"q\":1}".to_vec(),
        response: ResponseKind::Buffered,
    };
    Need::Http(HttpNeed { request, transport, max_response_bytes, read_body: ReadBody::Always, idle_timeout_ms: None })
}

fn get(url: &str, read_body: ReadBody) -> Need {
    let request = HttpRequestSpec { method: HttpMethod::Get, url: url.to_owned(), headers: Vec::new(), body: Vec::new(), response: ResponseKind::Buffered };
    Need::Http(HttpNeed { request, transport: Transport::Native, max_response_bytes: 1 << 20, read_body, idle_timeout_ms: None })
}

fn driver_with(http: NativeHttp, caps: Caps) -> Driver<Toy> {
    Driver::new(0, http, caps, Pool::new(caps.sessions * caps.session_bytes))
}

fn driver() -> Driver<Toy> {
    driver_with(NativeHttp::default(), CAPS)
}

fn context(driver: &Driver<Toy>) -> usize {
    *lock(&driver.context())
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
}

fn response(status: u16, body: &[u8]) -> WireReply {
    WireReply::Response { status, headers: Vec::new(), body: STANDARD.encode(body) }
}

fn done(driven: Driven<Vec<String>>) -> Vec<String> {
    match driven {
        Driven::Done(seen) => seen,
        other => panic!("not done: {other:?}"),
    }
}

fn waiting(driven: Driven<Vec<String>>) -> (u32, WireNeed) {
    match driven {
        Driven::Need { session, need } => (session, need),
        other => panic!("not waiting: {other:?}"),
    }
}

#[test]
fn native_needs_are_served_and_webview_needs_wait_for_the_reply() {
    let server = Server::start(|request| Answer::Respond { status: 201, body: format!("served {}", request.target).into_bytes() });
    let driver = driver();
    let runtime = runtime();
    let toy = Toy::new(vec![
        fetch(&server.url("/native"), Transport::Native, 1 << 20),
        fetch("https://webview.invalid/translate", Transport::WebView, 1 << 20),
        Need::SelectText { html: Text::from_str("<p>page</p>", &budget()).unwrap(), selector: ".result-container" },
        Need::Wait { ms: 1.0 },
    ]);
    let (session, need) = waiting(runtime.block_on(driver.start(|_| Ok(toy))));
    assert_eq!(need, WireNeed::Fetch {
        url: "https://webview.invalid/translate".to_owned(),
        method: "POST",
        headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
        body: Some(WireBody::Text { text: "{\"q\":1}".to_owned() }),
        max_response_bytes: 1 << 20,
        read_body: WireReadBody::Always,
    });
    let (again, need) = waiting(runtime.block_on(driver.resume(session, response(200, b"from the page"))));
    assert_eq!((again, need), (session, WireNeed::SelectText { html: WireText::Text("<p>page</p>".to_owned()), selector: ".result-container" }));
    let reply = WireReply::SelectedText { text: Some(WireText::Text("found".to_owned())) };
    assert_eq!(done(runtime.block_on(driver.resume(session, reply))), [
        "201 served /native", "200 from the page", "selected Some(\"found\")", "waited",
    ]);
    // A finished session is gone.
    assert!(matches!(runtime.block_on(driver.resume(session, response(200, b""))), Driven::Failed("services-session")));
    assert_eq!(context(&driver), 1);
    assert!(driver.sessions().running.is_empty() && driver.sessions().waiting.is_empty());
}

#[test]
fn a_response_longer_than_the_need_accepts_fails_the_request() {
    let server = Server::start(|_| Answer::Respond { status: 200, body: vec![b'x'; 9] });
    let driver = driver();
    let runtime = runtime();
    let toy = Toy::new(vec![
        fetch(&server.url("/long"), Transport::Native, 8),
        fetch(&server.url("/fits"), Transport::Native, 9),
        fetch("https://webview.invalid/", Transport::WebView, 8),
    ]);
    let (session, _) = waiting(runtime.block_on(driver.start(|_| Ok(toy))));
    assert_eq!(done(runtime.block_on(driver.resume(session, response(200, &[b'y'; 9])))), [
        format!("failed {}", too_large(8)), "200 xxxxxxxxx".to_owned(), format!("failed {}", too_large(8)),
    ]);
}

#[test]
fn a_decline_before_the_first_need_goes_to_ts_and_a_stop_after_it_fails() {
    let driver = driver();
    let runtime = runtime();
    let mut first = Toy::new(vec![fetch("https://webview.invalid/", Transport::WebView, 8)]);
    first.decline = Some(("synthetic-form", 0));
    assert!(matches!(runtime.block_on(driver.start(|_| Ok(first))), Driven::Declined("synthetic-form")));
    let mut later = Toy::new(vec![fetch("https://webview.invalid/", Transport::WebView, 8)]);
    later.decline = Some(("synthetic-form", 1));
    let (session, _) = waiting(runtime.block_on(driver.start(|_| Ok(later))));
    assert!(matches!(runtime.block_on(driver.resume(session, response(200, b""))), Driven::Failed("synthetic-form")));
    // A budget limit before the first need also leaves the call to TS.
    let mut large = Toy::new(Vec::new());
    large.holds = CAPS.session_bytes;
    assert!(matches!(runtime.block_on(driver.start(|_| Ok(large))), Driven::Declined("services-budget")));
    // The driver serves no asset need.
    let store = Toy::new(vec![Need::StoreAsset { bytes: Vec::new(), mime: Text::from_str("image/png", &budget()).unwrap() }]);
    assert!(matches!(runtime.block_on(driver.start(|_| Ok(store))), Driven::Failed("services-need")));
    assert!(driver.sessions().running.is_empty() && driver.sessions().waiting.is_empty());
}

#[test]
fn sessions_past_the_bounds_are_declined() {
    let runtime = runtime();
    let parked = |driver: &Driver<Toy>| {
        let toy = Toy::new(vec![fetch("https://webview.invalid/", Transport::WebView, 8)]);
        runtime.block_on(driver.start(|_| Ok(toy)))
    };
    let counted = driver_with(NativeHttp::default(), Caps { sessions: 2, ..CAPS });
    let (first, _) = waiting(parked(&counted));
    waiting(parked(&counted));
    assert!(matches!(parked(&counted), Driven::Declined("services-sessions")));
    done(runtime.block_on(counted.resume(first, response(200, b""))));
    waiting(parked(&counted));

    // Each session reserves its whole size from the pool its driver shares.
    let pool = Pool::new(CAPS.session_bytes * 3 / 2);
    let sized = Driver::new(0, NativeHttp::default(), CAPS, pool.clone());
    let (holding, _) = waiting(parked(&sized));
    assert!(matches!(parked(&sized), Driven::Declined("services-memory")));
    sized.cancel(holding);
    waiting(parked(&sized));
}

// A parked fetch is given room for the largest reply its need accepts before the WebView builds it, and nothing a
// session owns, the response it reads included, passes its size.
#[test]
fn a_session_holds_its_replies_within_its_size() {
    let runtime = runtime();
    let driver = driver();
    let holding = |holds: usize, needs: Vec<Need>| {
        let mut toy = Toy::new(needs);
        toy.holds = holds;
        toy
    };
    let room = reply_room(CAPS.response_bytes);
    let tight = CAPS.session_bytes - room;
    let webview = || fetch("https://webview.invalid/", Transport::WebView, 16 << 20);
    assert!(matches!(runtime.block_on(driver.start(move |_| Ok(holding(tight, vec![webview()])))), Driven::Declined("services-budget")));
    let server = Server::start(|_| Answer::Respond { status: 200, body: b"native".to_vec() });
    let after = holding(tight, vec![fetch(&server.url("/"), Transport::Native, 8), webview()]);
    assert!(matches!(runtime.block_on(driver.start(move |_| Ok(after))), Driven::Failed("services-budget")));
    // A need's bound is lowered to what the family reads.
    let (_, need) = waiting(runtime.block_on(driver.start(move |_| Ok(holding(tight - 4096, vec![webview()])))));
    assert!(matches!(need, WireNeed::Fetch { max_response_bytes, .. } if max_response_bytes == CAPS.response_bytes));

    // A native body is charged as it grows.
    let large = Server::start(|_| Answer::Respond { status: 200, body: vec![b'x'; 3 << 20] });
    let small = driver_with(NativeHttp::default(), Caps { session_bytes: 2 << 20, response_bytes: 4 << 20, ..CAPS });
    let toy = Toy::new(vec![fetch(&large.url("/"), Transport::Native, 4 << 20)]);
    assert!(matches!(runtime.block_on(small.start(|_| Ok(toy))), Driven::Failed("services-budget")));
    assert!(driver.sessions().running.is_empty() && small.sessions().running.is_empty());
}

// The reply must answer the need the session waits for, in a body no longer than the need allows.
#[test]
fn a_reply_that_does_not_answer_the_need_ends_the_session() {
    let runtime = runtime();
    let driver = driver();
    let replies = [
        WireReply::SelectedText { text: None },
        WireReply::Response { status: 200, headers: Vec::new(), body: "not base64!".to_owned() },
        response(200, &[b'y'; 10]),
    ];
    for reply in replies {
        let toy = Toy::new(vec![fetch("https://webview.invalid/", Transport::WebView, 8)]);
        let (session, _) = waiting(runtime.block_on(driver.start(|_| Ok(toy))));
        assert!(matches!(runtime.block_on(driver.resume(session, reply)), Driven::Failed("services-reply")));
        assert!(matches!(runtime.block_on(driver.resume(session, response(200, b""))), Driven::Failed("services-session")));
    }
    let page = Toy::new(vec![Need::SelectText { html: Text::from_str("<p>", &budget()).unwrap(), selector: "p" }]);
    let (session, _) = waiting(runtime.block_on(driver.start(|_| Ok(page))));
    assert!(matches!(runtime.block_on(driver.resume(session, response(200, b""))), Driven::Failed("services-reply")));
}

// A step that panics ends its session and gives its room back; nothing was sent before the first need.
#[test]
fn a_step_that_panics_ends_its_session() {
    let runtime = runtime();
    let driver = driver_with(NativeHttp::default(), Caps { sessions: 1, ..CAPS });
    let mut first = Toy::new(Vec::new());
    first.panics = Some(0);
    assert!(matches!(runtime.block_on(driver.start(|_| Ok(first))), Driven::Declined("services-panic")));
    let mut later = Toy::new(vec![fetch("https://webview.invalid/", Transport::WebView, 8)]);
    later.panics = Some(1);
    let (session, _) = waiting(runtime.block_on(driver.start(|_| Ok(later))));
    assert!(matches!(runtime.block_on(driver.resume(session, response(200, b""))), Driven::Failed("services-panic")));
    assert!(driver.sessions().running.is_empty() && driver.sessions().waiting.is_empty());
    assert_eq!(done(runtime.block_on(driver.start(|_| Ok(Toy::new(Vec::new()))))), Vec::<String>::new());
    assert_eq!(context(&driver), 1);
}

#[test]
fn cancel_and_a_page_reset_end_waiting_and_running_sessions() {
    let server = Server::start(|_| Answer::Hold);
    let local = runtime();
    let driver = Arc::new(driver());

    let (session, _) = waiting(local.block_on(driver.start(|_| Ok(Toy::new(vec![fetch("https://webview.invalid/", Transport::WebView, 8)])))));
    driver.cancel(session);
    assert!(matches!(local.block_on(driver.resume(session, response(200, b""))), Driven::Failed("services-session")));

    // A request that never answers ends as soon as its session is cancelled or the page starts again, and its
    // connection closes.
    let stop = |action: &dyn Fn(&Driver<Toy>, u32)| {
        let (before, closed) = (server.received().len(), server.closed());
        let id = driver.sessions().next_id.wrapping_add(1);
        let toy = Toy::new(vec![fetch(&server.url("/hang"), Transport::Native, 8)]);
        let task = {
            let driver = driver.clone();
            std::thread::spawn(move || runtime().block_on(driver.start(|_| Ok(toy))))
        };
        while server.received().len() == before {
            std::thread::yield_now();
        }
        action(&driver, id);
        let driven = task.join().unwrap();
        while server.closed() == closed {
            std::thread::yield_now();
        }
        driven
    };
    assert!(matches!(stop(&|driver, id| driver.cancel(id)), Driven::Failed("services-cancelled")));
    assert!(matches!(stop(&|driver, _| driver.reset(7)), Driven::Failed("services-cancelled")));
    assert_eq!(context(&driver), 7);

    // A wait ends the same way, long before its time is up.
    let wait = |action: &dyn Fn(&Driver<Toy>, u32)| {
        let id = driver.sessions().next_id.wrapping_add(1);
        let toy = Toy::new(vec![Need::Wait { ms: 20_000.0 }]);
        let asked = toy.asked.clone();
        let task = {
            let driver = driver.clone();
            std::thread::spawn(move || runtime().block_on(driver.start(|_| Ok(toy))))
        };
        while asked.load(Ordering::SeqCst) == 0 {
            std::thread::yield_now();
        }
        let stopped = Instant::now();
        action(&driver, id);
        let driven = task.join().unwrap();
        assert!(stopped.elapsed() < Duration::from_secs(10), "{:?}", stopped.elapsed());
        driven
    };
    assert!(matches!(wait(&|driver, id| driver.cancel(id)), Driven::Failed("services-cancelled")));
    assert!(matches!(wait(&|driver, _| driver.reset(8)), Driven::Failed("services-cancelled")));

    // A reset also drops the sessions that wait.
    let (session, _) = waiting(local.block_on(driver.start(|_| Ok(Toy::new(vec![fetch("https://webview.invalid/", Transport::WebView, 8)])))));
    driver.reset(0);
    assert!(matches!(local.block_on(driver.resume(session, response(200, b""))), Driven::Failed("services-session")));
    assert!(driver.sessions().running.is_empty() && driver.sessions().waiting.is_empty());
}

// What the native leg does with redirects, encoded bodies, silence and refused responses.
#[test]
fn the_native_leg_follows_the_plugins_client() {
    let runtime = runtime();
    let driver = driver();
    let run = |driver: &Driver<Toy>, needs: Vec<Need>| done(runtime.block_on(driver.start(|_| Ok(Toy::new(needs)))));

    // At most ten redirects, and a 303 turns a POST into a GET without its body.
    let hops = |last: usize| Server::start(move |request| {
        let hop: usize = request.target.trim_start_matches("/hop/").parse().unwrap();
        if hop < last {
            return Answer::Headed { status: 303, headers: vec![("location", format!("/hop/{}", hop + 1))], body: Vec::new() };
        }
        Answer::Respond { status: 200, body: format!("{} {} {}", request.method, request.target, request.body.len()).into_bytes() }
    });
    let ten = hops(10);
    assert_eq!(run(&driver, vec![fetch(&ten.url("/hop/0"), Transport::Native, 64)]), ["200 GET /hop/10 0"]);
    let eleven = hops(11);
    let seen = run(&driver, vec![fetch(&eleven.url("/hop/0"), Transport::Native, 64)]);
    assert!(seen[0].starts_with("failed ") && eleven.received().len() == 11, "{seen:?}");

    // The bound counts the decoded bytes.
    let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gzip.write_all(&[b'x'; 1000]).unwrap();
    let compressed = gzip.finish().unwrap();
    let encoded = Server::start(move |_| Answer::Headed { status: 200, headers: vec![("content-encoding", "gzip".to_owned())], body: compressed.clone() });
    let seen = run(&driver, vec![fetch(&encoded.url("/"), Transport::Native, 999), fetch(&encoded.url("/"), Transport::Native, 1000)]);
    assert_eq!(seen, [format!("failed {}", too_large(999)), format!("200 {}", "x".repeat(1000))]);

    // Silence past the idle timeout fails the request.
    let silent = Server::start(|_| Answer::Hold);
    let impatient = driver_with(NativeHttp::idle_after(Duration::from_millis(200)), CAPS);
    let seen = run(&impatient, vec![fetch(&silent.url("/"), Transport::Native, 8)]);
    assert!(seen[0].starts_with("failed "), "{seen:?}");

    // A refused response is answered without its body where the machine reads only answered ones.
    let refused = Server::start(|_| Answer::Respond { status: 429, body: b"refused".to_vec() });
    let seen = run(&driver, vec![get(&refused.url("/"), ReadBody::WhenOk), get(&refused.url("/"), ReadBody::Always)]);
    assert_eq!(seen, ["429 ", "429 refused"]);
    let toy = Toy::new(vec![Need::Http(HttpNeed { transport: Transport::WebView, ..match get("https://webview.invalid/", ReadBody::WhenOk) {
        Need::Http(need) => need,
        _ => unreachable!(),
    } })]);
    let (_, need) = waiting(runtime.block_on(driver.start(|_| Ok(toy))));
    assert!(matches!(need, WireNeed::Fetch { read_body: WireReadBody::WhenOk, body: None, .. }));
}

#[test]
fn timeouts_follow_set_timeout() {
    let cases = [(1.9, 1), (-5.0, 0), (f64::NAN, 0), (f64::INFINITY, 0), (4_294_967_296.0 + 3.0, 3), (2_147_483_648.0, 0)];
    for (ms, expected) in cases {
        assert_eq!(timeout(ms), std::time::Duration::from_millis(expected), "{ms}");
    }
}

// Every name the services crate declines with maps to the unit that removes the decline.
#[test]
fn every_services_decline_is_in_the_ledger() {
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let ledger: serde_json::Value = serde_json::from_slice(&std::fs::read(manifest.join("../tests/fixtures/rust-core/services-ledger.json")).unwrap()).unwrap();
    let declines = ledger["declines"].as_object().unwrap();
    for (name, entry) in declines {
        for field in ["unit", "typescript"] {
            assert!(entry[field].as_str().is_some_and(|value| !value.is_empty()), "{name}: {field}");
        }
    }
    let listed: std::collections::BTreeSet<String> = declines.keys().cloned().collect();
    let tests = regex::Regex::new(r"(?m)^#\[cfg\(test\)\]\r?\n(?:pub(?:\(crate\))? )?mod \w+ \{").unwrap();
    let decline = regex::Regex::new(r"\bUnsupported\(([^()]*)\)").unwrap();
    let constant = regex::Regex::new(r#"\bconst ([A-Z][A-Z0-9_]*): &(?:'static )?str = "([^"]+)";"#).unwrap();
    // Each file's production part, and the constants it defines there.
    let mut sources: BTreeMap<std::path::PathBuf, (String, BTreeMap<String, String>)> = BTreeMap::new();
    let mut pending = vec![manifest.join("../crates/core/services/src")];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
                continue;
            }
            let name = path.file_name().unwrap().to_str().unwrap();
            // `replay.rs` is the oracle replay, a test module of its own.
            if !name.ends_with(".rs") || name == "replay.rs" { continue; }
            let source = std::fs::read_to_string(&path).unwrap();
            let production = source[..tests.find(&source).map_or(source.len(), |test| test.start())].to_owned();
            let constants = constant.captures_iter(&production).map(|captures| (captures[1].to_owned(), captures[2].to_owned())).collect();
            sources.insert(path, (production, constants));
        }
    }
    // The file of the module that declares the one in `path`, whose constants `use super::NAME` reaches.
    let parent = |path: &std::path::Path| -> Option<std::path::PathBuf> {
        let own = path.file_name()?.to_str()?;
        if own == "lib.rs" { return None; }
        let module_directory = if own == "mod.rs" { path.parent()?.parent()? } else { path.parent()? };
        ["mod.rs", "lib.rs"].into_iter().map(|name| module_directory.join(name)).chain([module_directory.with_extension("rs")])
            .find(|candidate| candidate.as_path() != path && sources.contains_key(candidate))
    };
    let mut found = std::collections::BTreeSet::new();
    for (path, (source, _)) in &sources {
        for captures in decline.captures_iter(source) {
            let argument = captures[1].trim();
            if argument == "&'static str" { continue; }
            let declined = match argument.strip_prefix('"').and_then(|rest| rest.strip_suffix('"')) {
                Some(literal) => literal.to_owned(),
                None => std::iter::successors(Some(path.clone()), |module| parent(module.as_path()))
                    .find_map(|module| sources[&module].1.get(argument).cloned())
                    .unwrap_or_else(|| panic!("{}: a decline the scan cannot read: {argument}", path.display())),
            };
            found.insert(declined);
        }
    }
    assert!(!found.is_empty());
    assert_eq!(found.difference(&listed).collect::<Vec<_>>(), Vec::<&String>::new(), "declines missing from the ledger");
    assert_eq!(listed.difference(&found).collect::<Vec<_>>(), Vec::<&String>::new(), "ledger names the crate never declines with");
}
