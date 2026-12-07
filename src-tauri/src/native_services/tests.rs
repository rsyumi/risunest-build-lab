use super::*;
use risunest_ir::provider::{HttpRequestSpec, ResponseKind};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};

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
    /// Close the connection without a response.
    Close,
    /// Keep the connection open without answering.
    Hold,
}

/// An HTTP/1.1 server on a loopback port that answers each request with what `answer` gives for it.
pub(crate) struct Server {
    pub(crate) port: u16,
    received: Arc<Mutex<Vec<Received>>>,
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
        let log = received.clone();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let Some(request) = read_request(&mut stream) else { continue };
                let reply = answer(&request);
                log.lock().unwrap().push(request);
                match reply {
                    Answer::Respond { status, body } => {
                        let head = format!("HTTP/1.1 {status} Synthetic\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len());
                        let _ = stream.write_all(head.as_bytes());
                        let _ = stream.write_all(&body);
                    }
                    Answer::Close => drop(stream),
                    Answer::Hold => held.push(stream),
                }
            }
        });
        Self { port, received }
    }

    pub(crate) fn received(&self) -> Vec<Received> {
        self.received.lock().unwrap().clone()
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }
}

fn budget() -> Budget {
    Budget::new(limits(SESSION_BYTES), Arc::new(AtomicBool::new(false))).unwrap()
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
}

impl Toy {
    fn new(needs: Vec<Need>) -> Self {
        Self { needs: needs.into(), seen: Vec::new(), decline: None, holds: 0, charge: None }
    }

    fn next(&mut self, context: &mut usize) -> Result<Step<Vec<String>>, ServiceError> {
        if let Some((name, after)) = self.decline {
            if self.seen.len() == after {
                return Err(ServiceError::Unsupported(name));
            }
        }
        Ok(match self.needs.pop_front() {
            Some(need) => Step::Need(need),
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
    Need::Http(HttpNeed { request, transport, max_response_bytes })
}

fn driver() -> Driver<Toy> {
    Driver::new(0, NativeHttp::default())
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
    });
    let (again, need) = waiting(runtime.block_on(driver.resume(session, response(200, b"from the page"))));
    assert_eq!((again, need), (session, WireNeed::SelectText { html: WireText::Text("<p>page</p>".to_owned()), selector: ".result-container" }));
    let reply = WireReply::SelectedText { text: Some(WireText::Text("found".to_owned())) };
    assert_eq!(done(runtime.block_on(driver.resume(session, reply))), [
        "201 served /native", "200 from the page", "selected Some(\"found\")", "waited",
    ]);
    // A finished session is gone.
    assert!(matches!(runtime.block_on(driver.resume(session, response(200, b""))), Driven::Failed("services-session")));
    assert_eq!(*driver.context(), 1);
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
    large.holds = SESSION_BYTES;
    assert!(matches!(runtime.block_on(driver.start(|_| Ok(large))), Driven::Declined("services-budget")));
    // The driver serves no asset need.
    let store = Toy::new(vec![Need::StoreAsset { bytes: Vec::new(), mime: Text::from_str("image/png", &budget()).unwrap() }]);
    assert!(matches!(runtime.block_on(driver.start(|_| Ok(store))), Driven::Failed("services-need")));
    assert!(driver.sessions().running.is_empty() && driver.sessions().waiting.is_empty());
}

#[test]
fn sessions_past_the_bounds_are_declined() {
    let runtime = runtime();
    let parked = |driver: &Driver<Toy>, holds: usize| {
        let mut toy = Toy::new(vec![fetch("https://webview.invalid/", Transport::WebView, 8)]);
        toy.holds = holds;
        runtime.block_on(driver.start(|_| Ok(toy)))
    };
    let counted = Driver::<Toy>::with_caps(0, NativeHttp::default(), 2, 1 << 20, 64 << 20);
    let (first, _) = waiting(parked(&counted, 0));
    waiting(parked(&counted, 0));
    assert!(matches!(parked(&counted, 0), Driven::Declined("services-sessions")));
    done(runtime.block_on(counted.resume(first, response(200, b""))));
    waiting(parked(&counted, 0));

    // A start needs room for a whole session beside what the live ones hold.
    let sized = Driver::<Toy>::with_caps(0, NativeHttp::default(), 64, 1 << 20, (1 << 20) + (512 << 10));
    let (holding, _) = waiting(parked(&sized, 600 << 10));
    assert!(matches!(parked(&sized, 0), Driven::Declined("services-memory")));
    sized.cancel(holding);
    waiting(parked(&sized, 0));
}

#[test]
fn cancel_and_a_page_reset_end_waiting_and_running_sessions() {
    let server = Server::start(|_| Answer::Hold);
    let local = runtime();
    let driver = Arc::new(driver());

    let (session, _) = waiting(local.block_on(driver.start(|_| Ok(Toy::new(vec![fetch("https://webview.invalid/", Transport::WebView, 8)])))));
    driver.cancel(session);
    assert!(matches!(local.block_on(driver.resume(session, response(200, b""))), Driven::Failed("services-session")));

    // A request that never answers ends as soon as its session is cancelled or the page starts again.
    let stop = |action: &dyn Fn(&Driver<Toy>, u32)| {
        let before = server.received().len();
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
        task.join().unwrap()
    };
    assert!(matches!(stop(&|driver, id| driver.cancel(id)), Driven::Failed("services-cancelled")));
    assert!(matches!(stop(&|driver, _| driver.reset(7)), Driven::Failed("services-cancelled")));
    assert_eq!(*driver.context(), 7);

    // A reset also drops the sessions that wait.
    let (session, _) = waiting(local.block_on(driver.start(|_| Ok(Toy::new(vec![fetch("https://webview.invalid/", Transport::WebView, 8)])))));
    driver.reset(0);
    assert!(matches!(local.block_on(driver.resume(session, response(200, b""))), Driven::Failed("services-session")));
    assert!(driver.sessions().running.is_empty() && driver.sessions().waiting.is_empty());
}

#[test]
fn timeouts_follow_set_timeout() {
    let cases = [(1.9, 1), (-5.0, 0), (f64::NAN, 0), (f64::INFINITY, 0), (4_294_967_296.0 + 3.0, 3), (2_147_483_648.0, 0)];
    for (ms, expected) in cases {
        assert_eq!(timeout(ms), std::time::Duration::from_millis(expected), "{ms}");
    }
}
