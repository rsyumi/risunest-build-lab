//! The owner against loopback peers the tests script: MCP servers, an authorization server, the code helper and a
//! stand-in for the page.

use super::actor::Msg;
use super::http::{self, Http, Transfer};
use super::page::{PageBatch, WireRequest};
use super::*;
use reqwest::Method;
use risunest_ir::provider::{HttpMethod, HttpRequestSpec, ResponseKind};
use risunest_services::exchange::{HttpNeed, ReadBody, Transport};
use serde_json::{json, Value as Json};
use std::sync::atomic::AtomicUsize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

const HELPER: &str = "https://account.sionyw.com/oauthhelper/api";
const SSE: (&str, &str) = ("content-type", "text/event-stream");

#[derive(Clone, Debug)]
struct Seen {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: String,
}

impl Seen {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(candidate, _)| candidate == name).map(|(_, value)| value.as_str())
    }
    fn rpc(&self) -> Json { serde_json::from_str(&self.body).unwrap_or(Json::Null) }
    fn rpc_method(&self) -> String { self.rpc()["method"].as_str().unwrap_or_default().to_owned() }
    fn query(&self) -> String { self.rpc()["params"]["arguments"]["q"].as_str().unwrap_or_default().to_owned() }
}

enum Answer {
    Whole(u16, Vec<(&'static str, String)>, Vec<u8>),
    /// A chunked body whose pieces arrive from the receiver; it ends when the sender is dropped.
    Stream(u16, Vec<(&'static str, String)>, mpsc::UnboundedReceiver<Vec<u8>>),
    /// No answer while the client keeps the request.
    Hold,
}

#[derive(Default)]
struct Log {
    seen: Mutex<Vec<Seen>>,
    closed: AtomicUsize,
    changed: Notify,
}

impl Log {
    fn seen(&self) -> Vec<Seen> { self.seen.lock().unwrap().clone() }
    fn record(&self, seen: Seen) {
        self.seen.lock().unwrap().push(seen);
        self.changed.notify_waiters();
    }
    fn close(&self) {
        self.closed.fetch_add(1, Ordering::SeqCst);
        self.changed.notify_waiters();
    }
    /// Waits until `done` holds for the requests seen and the requests the client dropped.
    async fn until(&self, done: impl Fn(&[Seen], usize) -> bool) {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if done(&self.seen(), self.closed.load(Ordering::SeqCst)) { return; }
            changed.await;
        }
    }
}

type Script = Arc<dyn Fn(&Seen) -> Answer + Send + Sync>;

struct Peer {
    origin: String,
    log: Arc<Log>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Peer {
    fn drop(&mut self) { self.task.abort(); }
}

async fn peer(script: impl Fn(&Seen) -> Answer + Send + Sync + 'static) -> Peer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let log = Arc::new(Log::default());
    let script: Script = Arc::new(script);
    let task = tokio::spawn({
        let log = log.clone();
        async move {
            // Dropping the set ends every connection with the peer.
            let mut connections = tokio::task::JoinSet::new();
            while let Ok((stream, _)) = listener.accept().await {
                connections.spawn(serve(stream, script.clone(), log.clone()));
            }
        }
    });
    Peer { origin, log, task }
}

fn reason(status: u16) -> &'static str {
    reqwest::StatusCode::from_u16(status).ok().and_then(|status| status.canonical_reason()).unwrap_or("Unknown")
}

async fn serve(mut stream: TcpStream, script: Script, log: Arc<Log>) {
    let mut buffer = Vec::new();
    loop {
        let end = loop {
            if let Some(at) = buffer.windows(4).position(|window| window == b"\r\n\r\n") { break at + 4; }
            if matches!(stream.read_buf(&mut buffer).await, Ok(0) | Err(_)) { return; }
        };
        let head = String::from_utf8_lossy(&buffer[..end]).into_owned();
        buffer.drain(..end);
        let mut lines = head.split("\r\n");
        let mut start = lines.next().unwrap().split(' ');
        let (method, path) = (start.next().unwrap().to_owned(), start.next().unwrap().to_owned());
        let headers: Vec<(String, String)> = lines.filter(|line| !line.is_empty()).map(|line| {
            let (name, value) = line.split_once(':').unwrap();
            (name.to_ascii_lowercase(), value.trim().to_owned())
        }).collect();
        let length: usize = headers.iter().find(|(name, _)| name == "content-length").map_or(0, |(_, value)| value.parse().unwrap());
        while buffer.len() < length {
            if matches!(stream.read_buf(&mut buffer).await, Ok(0) | Err(_)) { return; }
        }
        let body = String::from_utf8_lossy(&buffer.drain(..length).collect::<Vec<u8>>()).into_owned();
        let seen = Seen { method, path, headers, body };
        let answer = script(&seen);
        // A streamed answer is logged once its head is written, so a test that waits for it knows the head is sent.
        let mut unlogged = Some(seen);
        if !matches!(answer, Answer::Stream(..)) { log.record(unlogged.take().unwrap()); }
        let head = |status: u16, headers: &[(&'static str, String)], framing: String| {
            let mut out = format!("HTTP/1.1 {status} {}\r\n", reason(status));
            for (name, value) in headers { out.push_str(&format!("{name}: {value}\r\n")); }
            out.push_str(&framing);
            out.push_str("\r\n");
            out.into_bytes()
        };
        match answer {
            Answer::Whole(status, headers, body) => {
                let mut out = head(status, &headers, format!("content-length: {}\r\n", body.len()));
                out.extend(body);
                if stream.write_all(&out).await.is_err() { return; }
            }
            Answer::Stream(status, headers, mut pieces) => {
                if stream.write_all(&head(status, &headers, "transfer-encoding: chunked\r\n".to_owned())).await.is_err() { return; }
                if let Some(seen) = unlogged.take() { log.record(seen); }
                loop {
                    tokio::select! {
                        piece = pieces.recv() => {
                            let frame = match piece {
                                Some(piece) => [format!("{:x}\r\n", piece.len()).into_bytes(), piece, b"\r\n".to_vec()].concat(),
                                None => b"0\r\n\r\n".to_vec(),
                            };
                            if stream.write_all(&frame).await.is_err() { return log.close(); }
                            if frame.starts_with(b"0\r\n") { break; }
                            tokio::task::yield_now().await;
                        }
                        read = stream.read_buf(&mut buffer) => if matches!(read, Ok(0) | Err(_)) { return log.close(); },
                    }
                }
            }
            Answer::Hold => loop {
                if matches!(stream.read_buf(&mut buffer).await, Ok(0) | Err(_)) { return log.close(); }
            },
        }
    }
}

fn json_answer(status: u16, body: Json, extra: &[(&'static str, &str)]) -> Answer {
    let mut headers = vec![("content-type", "application/json".to_owned())];
    headers.extend(extra.iter().map(|(name, value)| (*name, (*value).to_owned())));
    Answer::Whole(status, headers, body.to_string().into_bytes())
}

fn empty(status: u16) -> Answer { Answer::Whole(status, Vec::new(), Vec::new()) }

fn result(seen: &Seen, result: Json) -> Json { json!({"jsonrpc": "2.0", "id": seen.rpc()["id"], "result": result}) }

fn init_result() -> Json {
    json!({"protocolVersion": "2025-03-26", "capabilities": {"tools": {}}, "serverInfo": {"name": "peer", "version": "1"}})
}

fn tools() -> Json { json!([{"name": "echo", "description": "Echo", "inputSchema": {"type": "object"}}]) }

fn content(q: &str) -> Json {
    json!([{"type": "text", "text": format!("echo:{q}")}, {"type": "image", "data": "iVBORw0KGgo=", "mimeType": "image/png"}])
}

/// A streamable HTTP server answering every message with JSON.
fn streamable(seen: &Seen) -> Answer {
    match seen.rpc_method().as_str() {
        "initialize" => json_answer(200, result(seen, init_result()), &[("mcp-session-id", "s-1")]),
        "tools/list" => json_answer(200, result(seen, json!({"tools": tools()})), &[]),
        "tools/call" => json_answer(200, result(seen, json!({"content": content(&seen.query())})), &[]),
        _ => empty(202),
    }
}

/// An owner whose client reaches loopback peers only; the code helper's URL goes to `helper` when given.
fn owner(limits: Limits, idle: Duration, helper: Option<String>) -> (Arc<McpOwner>, Arc<AtomicUsize>) {
    let built = Arc::new(AtomicUsize::new(0));
    let connect: Arc<Connector> = Arc::new({
        let built = built.clone();
        move || {
            built.fetch_add(1, Ordering::SeqCst);
            let helper = helper.clone();
            let client = reqwest::Client::builder().no_proxy().build().map_err(|error| error.to_string())?;
            Ok(Http::for_tests(client, idle, move |url| {
                if let Some(rest) = url.strip_prefix(HELPER) {
                    return helper.as_ref().map(|helper| format!("{helper}{rest}")).ok_or_else(|| format!("TypeError: no helper for {url}"));
                }
                if url.starts_with("http://127.0.0.1:") { Ok(url.to_owned()) } else { Err(format!("TypeError: refused {url}")) }
            }))
        }
    });
    (Arc::new(McpOwner::with_connector(connect, limits)), built)
}

pub(crate) fn standard() -> Arc<McpOwner> { owner(LIMITS, http::IDLE, None).0 }

fn run<F: std::future::Future>(test: F) -> F::Output {
    tauri::async_runtime::block_on(async move { tokio::time::timeout(Duration::from_secs(60), test).await.expect("the test ends") })
}

#[derive(Default)]
struct TestPage {
    opened: Mutex<Vec<String>>,
    prompts: Mutex<Vec<String>>,
    records: Mutex<HashMap<String, String>>,
    stored: Mutex<Vec<(String, Json)>>,
}

/// The text a user enters after the login of the last opened address: the code and that login's `state`. A `code` with
/// a state is entered as it is.
fn entered(code: &str, opened: Option<&String>) -> String {
    if code.contains('.') { return code.to_owned(); }
    let state = opened.and_then(|url| url.split('&').find_map(|pair| pair.strip_prefix("state="))).unwrap_or_default();
    format!("{code}.{state}")
}

/// The code helper's answer: the code to exchange and the state of the login that gave the entered text.
fn helper_answer(seen: &Seen) -> Answer {
    let text = seen.rpc()["code"].as_str().unwrap_or_default().to_owned();
    let (code, state) = text.split_once('.').unwrap_or((&text, ""));
    json_answer(200, json!({"success": true, "payload": {"code": format!("exchanged-{code}"), "state": state}}), &[])
}

/// Serves the page's requests as the page does, answering every prompt with `code`.
fn serve_page(owner: Arc<McpOwner>, page: Arc<TestPage>, code: &'static str) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let consumer = Uuid::new_v4();
        let mut after = 0;
        loop {
            let requests = match owner.page.next(consumer, after, MAX_PAGE_WAIT).await {
                PageBatch::Requests { requests, through } => {
                    after = through;
                    requests
                }
                PageBatch::Idle => continue,
                PageBatch::Closed => return,
            };
            for request in requests {
                match request {
                    #[cfg(desktop)]
                    WireRequest::ApproveStdio { .. } => panic!("unexpected local approval"),
                    WireRequest::OpenUrl { url, .. } => page.opened.lock().unwrap().push(url),
                    WireRequest::Prompt { id, message, default } => {
                        assert_eq!(default, None);
                        page.prompts.lock().unwrap().push(message.to_owned());
                        let text = entered(code, page.opened.lock().unwrap().last());
                        owner.page.answer(consumer, id, Some(json!(text).to_string()));
                    }
                    WireRequest::LoadRefresh { id, entry } => {
                        let record = page.records.lock().unwrap().get(&entry).cloned();
                        owner.page.answer(consumer, id, record);
                    }
                    WireRequest::StoreRefresh { entry, record, .. } => {
                        page.stored.lock().unwrap().push((entry, serde_json::from_str(record.get()).unwrap()));
                    }
                    WireRequest::LoadGoogleSearch { .. } | WireRequest::StoreGoogleSearch { .. } => panic!("unexpected search settings request"),
                    WireRequest::TokenizeLocal { .. } | WireRequest::GenerateLocal { .. } => panic!("unexpected local model request"),
                    WireRequest::Outages { failed, .. } => panic!("unexpected outage {failed:?}"),
                }
            }
        }
    })
}

/// [`google_settings_page`] for a page whose search address nobody changed.
pub(crate) async fn google_page(owner: &McpOwner, settings: &Json, answers: &[&str], mut store: impl FnMut(Json, Json) -> bool) {
    google_settings_page(owner, &json!([settings[0], settings[1], null]), answers, |[key, engine, _]| store(key, engine)).await;
}

/// Serves the search settings and prompts. A prompt filled with a text keeps it where `answers` has none for it.
pub(crate) async fn google_settings_page(owner: &McpOwner, settings: &Json, answers: &[&str], mut store: impl FnMut([Json; 3]) -> bool) {
    let consumer = Uuid::new_v4();
    let mut after = 0;
    let mut loaded = None;
    let mut answers = answers.iter();
    let mut prompts = [
        ("Please enter your Google Custom Search API Key:", None),
        ("Please enter your Google Custom Search Engine ID:", None),
        ("Custom Search API address (keep the default to use Google):", Some("https://customsearch.googleapis.com/customsearch/v1")),
    ].into_iter();
    loop {
        let requests = match owner.page.next(consumer, after, MAX_PAGE_WAIT).await {
            PageBatch::Requests { requests, through } => { after = through; requests }
            PageBatch::Idle => continue,
            PageBatch::Closed => panic!("Google Search page closed during Send"),
        };
        for request in requests {
            let (id, answer) = match request {
                WireRequest::LoadGoogleSearch { id } => {
                    loaded = Some(id);
                    (id, settings.to_string())
                }
                WireRequest::Prompt { id, message, default } => {
                    assert_eq!(Some((message, default)), prompts.next());
                    let answer = answers.next().copied().or(default).expect("unexpected Google Search prompt");
                    (id, json!(answer).to_string())
                }
                WireRequest::StoreGoogleSearch { id, load_id, key, engine, base } => {
                    assert_eq!(loaded.take(), Some(load_id));
                    if !store([key, engine, base].map(|value| serde_json::from_str(value.get()).unwrap())) {
                        owner.page.answer(consumer, id, None);
                        continue;
                    }
                    (id, "true".to_owned())
                }
                _ => panic!("unexpected MCP page request"),
            };
            owner.page.answer(consumer, id, Some(answer));
        }
    }
}

/// A search server that answers every request with `status` and `body`.
pub(crate) struct SearchServer { peer: Peer }

impl SearchServer {
    pub(crate) async fn start(status: u16, body: &'static str) -> Self {
        Self { peer: peer(move |_: &Seen| Answer::Whole(status, Vec::new(), body.as_bytes().to_vec())).await }
    }
    pub(crate) fn origin(&self) -> &str { &self.peer.origin }
    pub(crate) fn paths(&self) -> Vec<String> { self.peer.log.seen().into_iter().map(|seen| seen.path).collect() }
}

fn parse(json: Option<String>) -> Json { json.map_or(Json::Null, |json| serde_json::from_str(&json).unwrap()) }

fn returned(reply: Option<Reply>) -> Json {
    match reply {
        Some(Reply::Returned { value, .. }) => parse(value),
        other => panic!("expected a returned call, got {other:?}"),
    }
}

/// What a message gets of a remote entry: its tools, or `None` where it goes without them.
async fn message(owner: &McpOwner, entry: &str) -> Option<Json> {
    let server = McpServer::Http { url: entry.to_owned() };
    let Admission::Visit(visit) = owner.admit(entry, &server, None, Default::default()).await else { return None };
    owner.clone().visit(entry.to_owned(), visit, None, owner.message_deadline()).await.map(|tools| parse(Some(tools)))
}

fn failure(owner: &McpOwner, entry: &str) -> Option<String> {
    owner.registry().health.get(entry)?.failure.as_ref().map(|failure| failure.error.clone())
}

fn call(q: &str) -> String { json!({"name": "echo", "arguments": {"q": q}}).to_string() }

fn calls(seen: &[Seen]) -> Vec<String> { seen.iter().map(Seen::query).filter(|query| !query.is_empty()).collect() }

#[test]
fn native_mcp_json_reply() {
    run(async {
        let server = peer(|seen| match seen.rpc_method().as_str() {
            "initialize" => json_answer(200, result(seen, init_result()), &[("mcp-session-id", "s-café-한글")]),
            _ => streamable(seen),
        }).await;
        let owner = standard();
        let instance = owner.open("entry-a", &format!("{}/mcp", server.origin)).await.unwrap();
        let Some(Reply::Returned { value, server_info }) = owner.connect(instance, false).await else { panic!("handshake") };
        assert_eq!((parse(value), parse(server_info)), (init_result(), init_result()));
        assert_eq!(returned(owner.list_tools(instance).await), tools());
        assert_eq!(returned(owner.call_tool(instance, call("hi")).await), content("hi"));
        let seen = server.log.seen();
        let methods: Vec<String> = seen.iter().map(Seen::rpc_method).collect();
        assert_eq!(methods, ["initialize", "notifications/initialized", "tools/list", "tools/call"]);
        for request in &seen {
            assert_eq!((request.method.as_str(), request.path.as_str()), ("POST", "/mcp"));
            assert_eq!(request.header("accept"), Some("application/json, text/event-stream"));
            assert_eq!(request.header("content-type"), Some("application/json"));
            assert_eq!(request.header("user-agent"), Some("tauri-plugin-http/2.8.0"));
            assert!(request.header("accept-encoding").is_some_and(|value| value.contains("gzip")), "{request:?}");
        }
        assert_eq!(seen[0].header("mcp-session-id"), None);
        assert!(seen[1..].iter().all(|request| request.header("mcp-session-id") == Some("s-café-한글")));
        owner.reset();
    });
}

#[test]
fn native_mcp_sse_reply_split_at_arbitrary_points() {
    run(async {
        let text = "caf\u{e9} \u{d55c}";
        let server = peer(move |seen: &Seen| {
            if seen.rpc_method() != "tools/call" { return streamable(seen); }
            let event = format!("event: message\ndata: {}\n\n", result(seen, json!({"content": [{"type": "text", "text": text}]})));
            let bytes = event.into_bytes();
            // Cuts inside a field name, inside the two-byte and the three-byte character, and between the blank line's
            // two line ends.
            let accent = bytes.iter().position(|&byte| byte == 0xc3).unwrap();
            let hangul = bytes.iter().position(|&byte| byte == 0xed).unwrap();
            let mut cuts = vec![17, accent + 1, hangul + 1, hangul + 2, bytes.len() - 1];
            cuts.sort_unstable();
            let (pieces, rx) = mpsc::unbounded_channel();
            let mut from = 0;
            for cut in cuts.into_iter().chain([bytes.len()]) {
                pieces.send(bytes[from..cut].to_vec()).unwrap();
                from = cut;
            }
            Answer::Stream(200, vec![(SSE.0, SSE.1.to_owned())], rx)
        }).await;
        let owner = standard();
        let instance = owner.open("entry-sse", &format!("{}/mcp", server.origin)).await.unwrap();
        returned(owner.connect(instance, false).await);
        assert_eq!(returned(owner.call_tool(instance, call("split")).await), json!([{"type": "text", "text": text}]));
        owner.reset();
    });
}

#[test]
fn native_mcp_legacy_sse_handshake() {
    run(async {
        let stream: Arc<Mutex<Option<mpsc::UnboundedSender<Vec<u8>>>>> = Arc::default();
        let server = peer({
            let stream = stream.clone();
            move |seen: &Seen| match (seen.method.as_str(), seen.path.as_str()) {
                ("POST", "/sse") => empty(404),
                ("GET", "/sse") => {
                    let (events, rx) = mpsc::unbounded_channel();
                    events.send(b"event: endpoint\ndata: /messages?session=1\n\n".to_vec()).unwrap();
                    *stream.lock().unwrap() = Some(events);
                    Answer::Stream(200, vec![(SSE.0, SSE.1.to_owned())], rx)
                }
                ("POST", "/messages?session=1") => {
                    if let Answer::Whole(_, _, body) = streamable(seen) {
                        if !body.is_empty() {
                            let event = [b"data: ".as_slice(), &body, b"\n\n"].concat();
                            stream.lock().unwrap().as_ref().unwrap().send(event).unwrap();
                        }
                    }
                    empty(202)
                }
                _ => empty(500),
            }
        }).await;
        let owner = standard();
        let instance = owner.open("entry-legacy", &format!("{}/sse", server.origin)).await.unwrap();
        assert_eq!(returned(owner.connect(instance, false).await), init_result());
        assert_eq!(returned(owner.list_tools(instance).await), tools());
        let seen = server.log.seen();
        let route: Vec<(&str, &str, String)> = seen.iter().map(|request| (request.method.as_str(), request.path.as_str(), request.rpc_method())).collect();
        assert_eq!(route, [
            ("POST", "/sse", "initialize".to_owned()),
            ("GET", "/sse", String::new()),
            ("POST", "/messages?session=1", "initialize".to_owned()),
            ("POST", "/messages?session=1", "notifications/initialized".to_owned()),
            ("POST", "/messages?session=1", "tools/list".to_owned()),
        ]);
        assert_eq!(seen[1].header("accept"), Some("text/event-stream"));
        assert!(seen[2..].iter().all(|request| request.header("accept") == Some("*/*")));
        owner.reset();
    });
}

/// Servers at `/mcp` and `/other` that answer once the user logged in, their authorization server and the code helper.
fn login_required(seen: &Seen) -> Answer {
    match (seen.method.as_str(), seen.path.as_str()) {
        ("POST", "/mcp" | "/other") if seen.header("authorization") != Some("Bearer token-1") => empty(401),
        ("POST", "/mcp" | "/other") => streamable(seen),
        ("GET", "/.well-known/oauth-authorization-server") => empty(404),
        ("POST", "/register") => json_answer(201, json!({"client_id": "client-1", "client_secret": "secret-1"}), &[]),
        ("POST", "/oauthhelper/api") => helper_answer(seen),
        ("POST", "/token") => json_answer(200, json!({"access_token": "token-1", "refresh_token": "refresh-1"}), &[]),
        _ => empty(500),
    }
}

#[test]
fn native_mcp_oauth_after_401_with_the_page_prompt() {
    run(async {
        let server = peer(login_required).await;
        let (owner, _) = owner(LIMITS, http::IDLE, Some(format!("{}/oauthhelper/api", server.origin)));
        let page = Arc::new(TestPage::default());
        let serving = serve_page(owner.clone(), page.clone(), "code-1");
        let instance = owner.open("entry-oauth", &format!("{}/mcp", server.origin)).await.unwrap();
        assert_eq!(returned(owner.connect(instance, true).await), init_result());
        let seen = server.log.seen();
        let route: Vec<(&str, &str)> = seen.iter().map(|request| (request.method.as_str(), request.path.as_str())).collect();
        assert_eq!(route, [
            ("POST", "/mcp"), ("GET", "/.well-known/oauth-authorization-server"), ("POST", "/register"),
            ("POST", "/oauthhelper/api"), ("POST", "/token"), ("POST", "/mcp"), ("POST", "/mcp"),
        ]);
        let opened = page.opened.lock().unwrap().clone();
        let authorize = format!("{}/authorize?client_id=client-1&response_type=code&redirect_uri=https%3A%2F%2Faccount.sionyw.com%2Foauthhelper&scope=&state=", server.origin);
        assert!(opened.len() == 1 && opened[0].starts_with(&authorize) && opened[0].ends_with("&code_challenge_method=S256"), "{opened:?}");
        assert_eq!(*page.prompts.lock().unwrap(), ["Input Authorization Code"]);
        assert_eq!(seen[3].body, json!({"code": entered("code-1", opened.last())}).to_string());
        assert!(seen[4].body.starts_with("grant_type=authorization_code&code=exchanged-code-1&redirect_uri=https%3A%2F%2Faccount.sionyw.com%2Foauthhelper&client_id=client-1&client_secret=secret-1&code_verifier="), "{}", seen[4].body);
        assert_eq!(seen[5].header("authorization"), Some("Bearer token-1"));
        let stored = page.stored.lock().unwrap().clone();
        assert_eq!(stored, [("entry-oauth".to_owned(), json!({
            "clientId": "client-1", "clientSecret": "secret-1", "refreshToken": "refresh-1", "tokenUrl": format!("{}/token", server.origin)
        }))]);
        owner.reset();
        serving.await.unwrap();
    });
}

// The code of a login the client did not start is not exchanged, whatever server the browser came back from.
#[test]
fn native_mcp_refuses_the_code_of_another_login() {
    run(async {
        let server = peer(login_required).await;
        let (owner, _) = owner(LIMITS, http::IDLE, Some(format!("{}/oauthhelper/api", server.origin)));
        let page = Arc::new(TestPage::default());
        let serving = serve_page(owner.clone(), page.clone(), "code-1.state-of-another-login");
        let instance = owner.open("entry-oauth", &format!("{}/mcp", server.origin)).await.unwrap();
        let reply = owner.connect(instance, true).await;
        assert!(matches!(&reply, Some(Reply::Threw { error, .. }) if error == r#""Error: OAuth state mismatch""#), "{reply:?}");
        let paths: Vec<String> = server.log.seen().into_iter().map(|request| request.path).collect();
        assert_eq!(paths, ["/mcp", "/.well-known/oauth-authorization-server", "/register", "/oauthhelper/api"]);
        assert!(page.stored.lock().unwrap().is_empty());
        owner.reset();
        serving.await.unwrap();
    });
}

// A message or preview lists the tools of a server the user logged in to, and goes without one whose session needs a
// login again, until the user logs in.
#[test]
fn native_mcp_a_call_without_login_never_reaches_the_page() {
    run(async {
        let token = Arc::new(AtomicUsize::new(1));
        let server = peer({
            let token = token.clone();
            move |seen: &Seen| match (seen.method.as_str(), seen.path.as_str()) {
                ("POST", "/mcp") if seen.header("authorization") != Some(format!("Bearer token-{}", token.load(Ordering::SeqCst)).as_str()) => empty(401),
                ("POST", "/mcp") => streamable(seen),
                ("GET", "/.well-known/oauth-authorization-server") => empty(404),
                ("POST", "/register") => json_answer(201, json!({"client_id": "client-1", "client_secret": "secret-1"}), &[]),
                ("POST", "/oauthhelper/api") => helper_answer(seen),
                ("POST", "/token") => json_answer(200, json!({"access_token": format!("token-{}", token.load(Ordering::SeqCst)), "refresh_token": "refresh"}), &[]),
                _ => empty(500),
            }
        }).await;
        let (owner, _) = owner(LIMITS, http::IDLE, Some(format!("{}/oauthhelper/api", server.origin)));
        let page = Arc::new(TestPage::default());
        let serving = serve_page(owner.clone(), page.clone(), "code-1");
        let url = format!("{}/mcp", server.origin);
        let login = async || {
            let instance = owner.open(&url, &url).await.unwrap();
            returned(owner.connect(instance, true).await)
        };
        assert_eq!(message(&owner, &url).await, None);
        let paths = |log: &Log| log.seen().iter().map(|request| request.path.clone()).collect::<Vec<_>>();
        assert_eq!(paths(&server.log), ["/mcp"], "a message went past the refused handshake");
        assert!(page.opened.lock().unwrap().is_empty() && page.prompts.lock().unwrap().is_empty());

        assert_eq!(login().await, init_result());
        assert_eq!(page.opened.lock().unwrap().len(), 1);
        assert_eq!(message(&owner, &url).await, Some(tools()));
        // A tool call loses the session. Neither the call nor the next listing asks for the login.
        token.store(2, Ordering::SeqCst);
        owner.entry_call(&url, "echo", None).await.unwrap();
        assert_eq!(message(&owner, &url).await, None);
        assert_eq!((page.opened.lock().unwrap().len(), page.prompts.lock().unwrap().len()), (1, 1));
        assert_eq!(login().await, init_result());
        assert_eq!(message(&owner, &url).await, Some(tools()));
        assert_eq!(page.opened.lock().unwrap().len(), 2);
        owner.reset();
        serving.await.unwrap();
    });
}

// Only a user who waits for a server can log in, to one after the other. A message goes without the server and leaves
// the login alone.
#[test]
fn native_mcp_logins_follow_one_another() {
    run(async {
        let server = peer(login_required).await;
        let (mut owner, _) = owner(LIMITS, http::IDLE, Some(format!("{}/oauthhelper/api", server.origin)));
        Arc::get_mut(&mut owner).unwrap().timing = Timing { message: Duration::from_secs(1), pause: Duration::ZERO, ..TIMING };
        let entries = ["/mcp", "/other"].map(|path| format!("{}{path}", server.origin));
        let consumer = Uuid::new_v4();
        let (mut after, mut asked) = (0, Vec::new());
        // Serves the page until a prompt, and gives its id with the logins opened so far.
        let mut until_prompt = async |wait: Duration| loop {
            let PageBatch::Requests { requests, through } = owner.page.next(consumer, after, wait).await else { return None };
            after = through;
            let mut prompt = None;
            for request in requests {
                match request {
                    WireRequest::LoadRefresh { id, .. } => owner.page.answer(consumer, id, None),
                    WireRequest::OpenUrl { url, .. } => asked.push(url),
                    WireRequest::Prompt { id, .. } => prompt = Some(id),
                    WireRequest::StoreRefresh { .. } => {}
                    _ => panic!("unexpected page request"),
                }
            }
            if let Some(id) = prompt { return Some((id, asked.clone())); }
        };
        let login = |entry: String| {
            let owner = owner.clone();
            async move {
                let instance = owner.open(&entry, &entry).await.unwrap();
                (instance, tokio::spawn(async move { owner.connect(instance, true).await }))
            }
        };

        let (left_out, prompt) = tokio::join!(message(&owner, &entries[0]), until_prompt(Duration::from_millis(500)));
        assert_eq!((left_out, prompt), (None, None), "a message asked for a login");
        assert_eq!(failure(&owner, &entries[0]).as_deref(), Some("Error: The MCP server requires a login"));

        let registered = |count: usize| move |seen: &[Seen], _: usize| seen.iter().filter(|seen| seen.path == "/register").count() == count;
        let (_, first) = login(entries[0].clone()).await;
        let (code, opened) = until_prompt(MAX_PAGE_WAIT).await.expect("the first login asks for its code");
        let (waiting, second) = login(entries[1].clone()).await;
        assert_eq!(until_prompt(Duration::from_millis(500)).await, None, "both logins asked for a code");
        server.log.until(registered(2)).await;
        owner.select(&[]);
        let messages = tokio::join!(message(&owner, &entries[0]), message(&owner, &entries[1]));
        assert_eq!((opened.len(), messages), (1, (None, None)));
        // A login whose client closes before its turn opens no page.
        owner.close(waiting);
        owner.page.answer(consumer, code, Some(json!(entered("code-1", opened.last())).to_string()));
        assert_eq!(until_prompt(Duration::from_millis(500)).await, None);
        assert_eq!(returned(first.await.unwrap()), init_result());
        assert!(!matches!(second.await.unwrap(), Some(Reply::Returned { .. })));

        let (_, second) = login(entries[1].clone()).await;
        let (code, opened) = until_prompt(MAX_PAGE_WAIT).await.expect("the next login asks for its code");
        assert_eq!(opened.len(), 2);
        owner.page.answer(consumer, code, Some(json!(entered("code-2", opened.last())).to_string()));
        assert_eq!(returned(second.await.unwrap()), init_result());
        owner.reset();
    });
}

#[test]
fn native_mcp_refresh_record_from_the_page() {
    run(async {
        let server = peer(|seen: &Seen| match (seen.method.as_str(), seen.path.as_str()) {
            ("POST", "/mcp") if seen.header("authorization") != Some("Bearer token-r") => empty(401),
            ("POST", "/mcp") => streamable(seen),
            ("POST", "/token") => json_answer(200, json!({"access_token": "token-r"}), &[]),
            _ => empty(500),
        }).await;
        let owner = standard();
        let page = Arc::new(TestPage::default());
        page.records.lock().unwrap().insert("entry-refresh".to_owned(), json!({
            "url": "entry-refresh", "clientId": "client-0", "clientSecret": "secret-0", "refreshToken": "refresh-0",
            "tokenUrl": format!("{}/token", server.origin)
        }).to_string());
        let serving = serve_page(owner.clone(), page.clone(), "unused");
        let instance = owner.open("entry-refresh", &format!("{}/mcp", server.origin)).await.unwrap();
        assert_eq!(returned(owner.connect(instance, false).await), init_result());
        let seen = server.log.seen();
        let route: Vec<(&str, &str)> = seen.iter().map(|request| (request.method.as_str(), request.path.as_str())).collect();
        assert_eq!(route, [("POST", "/mcp"), ("POST", "/token"), ("POST", "/mcp"), ("POST", "/mcp")]);
        assert_eq!(seen[1].body, "grant_type=refresh_token&refresh_token=refresh-0&client_id=client-0&client_secret=secret-0");
        assert_eq!(seen[1].header("content-type"), Some("application/x-www-form-urlencoded"));
        assert!(page.opened.lock().unwrap().is_empty() && page.stored.lock().unwrap().is_empty());
        owner.reset();
        serving.await.unwrap();
    });
}

/// A server that holds the stream of a `tools/call` for `held` until the test sends its answer.
fn holding(held: Arc<Mutex<Option<(Seen, mpsc::UnboundedSender<Vec<u8>>)>>>) -> impl Fn(&Seen) -> Answer + Send + Sync + 'static {
    move |seen: &Seen| {
        if seen.rpc_method() != "tools/call" || seen.query() != "held" { return streamable(seen); }
        let (events, rx) = mpsc::unbounded_channel();
        *held.lock().unwrap() = Some((seen.clone(), events));
        Answer::Stream(200, vec![(SSE.0, SSE.1.to_owned())], rx)
    }
}

#[test]
fn native_mcp_interleaved_calls_on_one_client() {
    run(async {
        let held = Arc::default();
        let server = peer(holding(Arc::clone(&held))).await;
        let owner = standard();
        let instance = owner.open("entry-two", &format!("{}/mcp", server.origin)).await.unwrap();
        returned(owner.connect(instance, false).await);
        let first = tokio::spawn({
            let owner = owner.clone();
            async move { owner.call_tool(instance, call("held")).await }
        });
        server.log.until(|seen, _| calls(seen) == ["held"]).await;
        assert_eq!(returned(owner.call_tool(instance, call("quick")).await), content("quick"));
        assert!(!first.is_finished());
        let (seen, events) = held.lock().unwrap().take().unwrap();
        events.send(format!("data: {}\n\n", result(&seen, json!({"content": content("held")}))).into_bytes()).unwrap();
        assert_eq!(returned(first.await.unwrap()), content("held"));
        owner.reset();
    });
}

#[test]
fn native_mcp_close_aborts_a_held_call() {
    run(async {
        let held = Arc::default();
        let server = peer(holding(Arc::clone(&held))).await;
        let owner = standard();
        let instance = owner.open("entry-abort", &format!("{}/mcp", server.origin)).await.unwrap();
        returned(owner.connect(instance, false).await);
        let pending = tokio::spawn({
            let owner = owner.clone();
            async move { owner.page_call(instance, call("held")).await }
        });
        server.log.until(|seen, _| calls(seen) == ["held"]).await;
        // The answer to a ping on the held stream shows that the client reads it.
        let ping = json!({"jsonrpc": "2.0", "id": "beat", "method": "ping"});
        held.lock().unwrap().as_ref().unwrap().1.send(format!("data: {ping}\n\n").into_bytes()).unwrap();
        server.log.until(|seen, _| seen.iter().any(|seen| seen.rpc()["id"] == "beat")).await;
        owner.close(instance);
        // The client cancels the held response and answers the call with why it has no result.
        server.log.until(|_, closed| closed == 1).await;
        let reply = serde_json::to_value(pending.await.unwrap()).unwrap();
        assert_eq!(reply["value"], json!([{"type": "text", "text": r#"Error calling echo: {"code":-32000,"message":"Connection closed"}"#}]), "{reply}");
        assert!(matches!(owner.page_call(instance, call("after")).await, CallReply::NotStarted), "the stale call was never submitted");
        assert_eq!(owner.list_tools(instance).await, None);
        drop(held);
    });
}

#[test]
fn native_mcp_client_error_drops_the_client_and_its_calls() {
    run(async {
        let held = Arc::default();
        let holds = holding(Arc::clone(&held));
        let server = peer(move |seen: &Seen| {
            if seen.query() != "large" { return holds(seen); }
            let text = "x".repeat(2 << 20);
            json_answer(200, result(seen, json!({"content": [{"type": "text", "text": text}]})), &[])
        }).await;
        let (owner, _) = owner(Limits { max_owned_bytes: 1 << 20, ..LIMITS }, http::IDLE, None);
        let instance = owner.open("entry-stop", &format!("{}/mcp", server.origin)).await.unwrap();
        returned(owner.connect(instance, false).await);
        let pending = tokio::spawn({
            let owner = owner.clone();
            async move { owner.call_tool(instance, call("held")).await }
        });
        server.log.until(|seen, _| calls(seen) == ["held"]).await;
        let Some(Reply::Failed { message }) = owner.call_tool(instance, call("large")).await else { panic!("the client stops") };
        assert!(message.starts_with("MCP client stopped: "), "{message}");
        assert_eq!(pending.await.unwrap(), Some(Reply::Failed { message }));
        assert_eq!(owner.call_tool(instance, call("after")).await, None);
        assert!(calls(&server.log.seen()).iter().all(|query| query != "after"));
        drop(held);
    });
}

#[test]
fn native_mcp_page_start_drops_clients_and_page_requests() {
    run(async {
        let held = Arc::default();
        let holds = holding(Arc::clone(&held));
        let server = peer(move |seen: &Seen| if seen.path == "/locked" { empty(401) } else { holds(seen) }).await;
        let owner = standard();
        let open = owner.open("entry-open", &format!("{}/mcp", server.origin)).await.unwrap();
        returned(owner.connect(open, false).await);
        let pending = tokio::spawn({
            let owner = owner.clone();
            async move { owner.call_tool(open, call("held")).await }
        });
        server.log.until(|seen, _| calls(seen) == ["held"]).await;
        // With no page serving, the stored refresh record is asked for and the handshake waits.
        let locked = owner.open("entry-locked", &format!("{}/locked", server.origin)).await.unwrap();
        let waiting = tokio::spawn({
            let owner = owner.clone();
            async move { owner.connect(locked, false).await }
        });
        owner.page.until_queued(1).await;
        assert!(!waiting.is_finished());
        let earlier = Uuid::new_v4();
        // A lost poll reply must leave the same request available. Receipt alone does not answer it.
        let PageBatch::Requests { through, .. } = owner.page.next(earlier, 0, Duration::ZERO).await else { panic!("expected refresh request") };
        let PageBatch::Requests { requests, .. } = owner.page.next(earlier, 0, Duration::ZERO).await else { panic!("retry lost the pending refresh request") };
        assert!(matches!(requests.as_slice(), [WireRequest::LoadRefresh { id, entry }] if *id == through && entry == "entry-locked"));
        owner.page.post(super::page::PageRequest::OpenUrl { url: "https://auth.test/".to_owned() });
        let PageBatch::Requests { requests, .. } = owner.page.next(earlier, through, Duration::ZERO).await else { panic!("lost a newer page request") };
        assert!(matches!(requests.as_slice(), [WireRequest::OpenUrl { .. }]));
        assert!(!waiting.is_finished());
        owner.reset();
        assert_eq!(pending.await.unwrap(), None);
        assert_eq!(waiting.await.unwrap(), None);
        server.log.until(|_, closed| closed == 1).await;
        assert!(matches!(owner.page.next(earlier, 0, Duration::ZERO).await, PageBatch::Closed));
        assert!(matches!(owner.page.next(Uuid::new_v4(), 0, Duration::ZERO).await, PageBatch::Idle));
        assert_eq!(owner.list_tools(open).await, None);
        assert_eq!(owner.connected("entry-open"), None);
        drop(held);
    });
}

#[test]
fn native_mcp_deselected_entry_loses_its_client() {
    run(async {
        let server = peer(streamable).await;
        let owner = standard();
        let remote = format!("{}/mcp", server.origin);
        let instance = owner.open(&remote, &remote).await.unwrap();
        returned(owner.connect(instance, false).await);
        owner.select(&["a".to_owned(), remote.clone()]);
        assert_eq!(returned(owner.list_tools(instance).await), tools());
        owner.select(&["a".to_owned()]);
        assert_eq!(owner.list_tools(instance).await, None);
        assert_eq!(owner.connected(&remote), None);
        owner.reset();
    });
}

// An entry whose client the core cannot build within its budget is left to the TypeScript client before anything is
// built.
#[test]
fn native_mcp_declines_before_the_first_request() {
    run(async {
        let (owner, built) = owner(Limits { max_work: 4, ..LIMITS }, http::IDLE, None);
        let entry = "https://mcp.synthetic.test/mcp";
        assert_eq!(owner.open(entry, entry).await, None);
        assert_eq!(message(&owner, entry).await, None);
        assert_eq!(built.load(Ordering::SeqCst), 0);
    });
}

#[test]
fn native_mcp_send_loop_interface() {
    run(async {
        let server = peer(|seen: &Seen| match (seen.path.as_str(), seen.rpc_method().as_str()) {
            ("/broken", "initialize") => json_answer(500, json!({"jsonrpc": "2.0", "id": seen.rpc()["id"], "error": {"code": -1, "message": "no"}}), &[]),
            ("/malformed", "tools/list") => json_answer(200, result(seen, json!({"tools": {"0": 1}})), &[]),
            _ => streamable(seen),
        }).await;
        let owner = standard();
        let [good, broken, malformed] = ["/mcp", "/broken", "/malformed"].map(|path| format!("{}{path}", server.origin));
        assert_eq!(message(&owner, &good).await, Some(tools()));
        for (entry, error) in [(&broken, "MCP Handshake Failed"), (&malformed, "TypeError: Spread syntax requires ...iterable[Symbol.iterator] to be a function")] {
            assert_eq!(message(&owner, entry).await, None);
            assert_eq!(failure(&owner, entry).as_deref(), Some(error));
        }
        let arguments = RawValue::from_string(r#"{"q":"loop"}"#.to_owned()).unwrap();
        assert_eq!(returned(owner.entry_call(&good, "echo", Some(&*arguments)).await), content("loop"));
        assert_eq!(returned(owner.entry_call(&good, "echo", None).await), content(""));
        let seen = server.log.seen();
        let sent: Vec<Json> = seen.iter().filter(|request| request.rpc_method() == "tools/call").map(|request| request.rpc()["params"].clone()).collect();
        assert_eq!(sent, [json!({"name": "echo", "arguments": {"q": "loop"}}), json!({"name": "echo"})]);
        // A connected entry is not opened again. One that failed at once is tried again for each message.
        for entry in [&good, &broken] { message(&owner, entry).await; }
        let opened = |path: &str| server.log.seen().iter().filter(|request| request.path == path && request.rpc_method() == "initialize").count();
        assert_eq!((opened("/mcp"), opened("/broken")), (1, 2));
        owner.reset();
    });
}

#[test]
fn native_mcp_message_goes_without_silent_servers_for_a_while() {
    run(async {
        let server = peer(|seen: &Seen| match (seen.path.as_str(), seen.rpc_method().as_str()) {
            ("/silent", _) | ("/busy", "tools/list") => Answer::Hold,
            _ => streamable(seen),
        }).await;
        let [good, silent, busy] = ["/mcp", "/silent", "/busy"].map(|path| format!("{}{path}", server.origin));
        for pause in [Duration::from_secs(60), Duration::ZERO] {
            let before = server.log.seen().len();
            let (mut owner, _) = owner(LIMITS, http::IDLE, None);
            Arc::get_mut(&mut owner).unwrap().timing = Timing { message: Duration::from_secs(1), pause, ..TIMING };
            let (tools_of_good, first, second) = tokio::join!(message(&owner, &good), message(&owner, &silent), message(&owner, &busy));
            assert_eq!((tools_of_good, first, second), (Some(tools()), None, None));
            for entry in [&silent, &busy] { assert_eq!(failure(&owner, entry).as_deref(), Some("Error: MCP server did not answer in time")); }
            // A server that did not even connect starts over. One that has its session keeps it.
            let started = owner.registry().live.contains_key(&silent);
            assert_eq!((started, owner.connected(&busy).is_some()), (false, true));
            message(&owner, &silent).await;
            let asked = server.log.seen()[before..].iter().filter(|seen| seen.path == "/silent").count();
            assert_eq!(asked, if pause.is_zero() { 2 } else { 1 });
            // A call tries the server only for a tool that it had.
            owner.registry().health.get_mut(&silent).unwrap().listed = vec!["had".to_owned()];
            assert_eq!(["had", "other"].map(|tool| owner.due(&silent, Some(tool))), [pause.is_zero(), false]);
            owner.reset();
        }
    });
}

#[test]
fn native_mcp_page_learns_of_each_outage_and_its_end() {
    run(async {
        let owner = standard();
        let entries = ["one", "two", "never used"];
        let consumer = Uuid::new_v4();
        let mut after = 0;
        let mut told = async || {
            owner.report_outages(entries.into_iter());
            let PageBatch::Requests { mut requests, through } = owner.page.next(consumer, after, Duration::ZERO).await else { return None };
            after = through;
            let Some(WireRequest::Outages { failed, working, .. }) = requests.pop() else { panic!("expected a notice") };
            Some((failed.into_iter().map(|outage| (outage.entry, outage.error)).collect::<Vec<_>>(), working))
        };
        owner.record_tools("one", vec!["tool".to_owned()]);
        assert_eq!(told().await, None, "a working server needs no notice");
        owner.record_failure("one", "Error: gone".to_owned());
        // An entry that no client can use is left out of the message like a server that is gone.
        let unusable = McpServer::Unusable("Error: gone too");
        assert!(matches!(owner.admit("two", &unusable, None, Arc::default()).await, Admission::LeftOut));
        let gone = |entry: &str, error: &str| (entry.to_owned(), error.to_owned());
        // The page may have been unable to show the first notice.
        for _ in 0..2 {
            assert_eq!(told().await, Some((vec![gone("one", "Error: gone"), gone("two", "Error: gone too")], Vec::new())));
        }
        owner.record_tools("one", vec!["tool".to_owned()]);
        assert_eq!(told().await, Some((vec![gone("two", "Error: gone too")], vec!["one".to_owned()])));
        owner.record_tools("two", Vec::new());
        assert_eq!(told().await, Some((Vec::new(), vec!["two".to_owned()])));
        assert_eq!(told().await, None);
    });
}

fn sent(pairs: &[(&str, &str)], method: Method, has_body: bool) -> Result<Vec<(String, Vec<u8>)>, String> {
    let mut sent = http::headers_for_tests(pairs, method, has_body)?;
    sent.sort();
    Ok(sent)
}

/// Names and values, each character of a value one byte.
fn latin1(pairs: &[(&str, &str)]) -> Vec<(String, Vec<u8>)> {
    let mut pairs: Vec<_> = pairs.iter().map(|(name, value)| ((*name).to_owned(), value.chars().map(|character| character as u8).collect())).collect();
    pairs.sort();
    pairs
}

#[test]
fn native_mcp_request_headers_follow_fetch_and_the_plugin() {
    let user_agent = "tauri-plugin-http/2.8.0";
    assert_eq!(sent(&[("X-B", "2"), ("x-a", "1"), ("X-A", " 3\t"), ("Accept-Encoding", "br"), ("Authorization", "Bearer caf\u{e9}"), ("Origin", "")], Method::POST, false),
        Ok(latin1(&[("authorization", "Bearer caf\u{e9}"), ("x-a", "1, 3"), ("x-b", "2"), ("content-length", "0"), ("user-agent", user_agent)])));
    assert_eq!(sent(&[("Range", "bytes=0-1"), ("User-Agent", "own")], Method::GET, false),
        Ok(latin1(&[("range", "bytes=0-1"), ("accept-encoding", "identity"), ("user-agent", "own")])));
    assert_eq!(sent(&[("Content-Type", "application/json")], Method::POST, true),
        Ok(latin1(&[("content-type", "application/json"), ("user-agent", user_agent)])));
    assert!(sent(&[("X-Wide", "\u{100}")], Method::GET, false).unwrap_err().contains("Invalid value"));
    assert!(sent(&[("Bad Name", "1")], Method::GET, false).unwrap_err().contains("Invalid name"));
}

fn need(url: String) -> HttpNeed {
    HttpNeed {
        request: HttpRequestSpec { method: HttpMethod::Get, url, headers: Vec::new(), body: Vec::new(), response: ResponseKind::Sse },
        transport: Transport::Native,
        max_response_bytes: u64::MAX,
        read_body: ReadBody::Always,
        idle_timeout_ms: Some(risunest_services::exchange::FETCH_NATIVE_IDLE_TIMEOUT_MS),
    }
}

#[test]
fn native_mcp_idle_window_releases_a_silent_request() {
    run(async {
        let open = Arc::new(Mutex::new(Vec::new()));
        let server = peer({
            let open = open.clone();
            move |seen: &Seen| {
                if seen.path != "/head" { return Answer::Hold; }
                let (events, rx) = mpsc::unbounded_channel();
                open.lock().unwrap().push(events);
                Answer::Stream(200, vec![(SSE.0, SSE.1.to_owned())], rx)
            }
        }).await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let http = Arc::new(Ok(Http::for_tests(client, Duration::from_millis(50), |url| Ok(url.to_owned()))));
        let (out, mut inbox) = mpsc::channel(8);
        tokio::spawn(http::run(http.clone(), 1, need(format!("{}/silent", server.origin)), out.clone()));
        let Some(Msg::Http { request: 1, transfer: Transfer::Failed(error) }) = inbox.recv().await else { panic!("a failure") };
        assert_eq!(error, "Request canceled");
        tokio::spawn(http::run(http, 2, need(format!("{}/head", server.origin)), out));
        let Some(Msg::Http { request: 2, transfer: Transfer::Head { status: 200, status_text, headers } }) = inbox.recv().await else { panic!("a head") };
        assert_eq!(status_text, "OK");
        assert_eq!(headers.first(), Some(&("content-type".to_owned(), "text/event-stream".to_owned())));
        let Some(Msg::Http { request: 2, transfer: Transfer::Failed(error) }) = inbox.recv().await else { panic!("a failure") };
        assert_eq!(error, "Request cancelled");
    });
}

/// What the client reports for one request, up to `count` transfers or its last one.
async fn transfers(inbox: &mut mpsc::Receiver<Msg>, count: usize) -> Vec<String> {
    let mut reported = Vec::new();
    while reported.len() < count {
        let Some(Msg::Http { transfer, .. }) = inbox.recv().await else { break };
        let (text, last) = match transfer {
            Transfer::Head { status, .. } => (format!("head {status}"), false),
            Transfer::Chunk(bytes) => (format!("chunk {}", String::from_utf8_lossy(&bytes)), false),
            Transfer::End => ("end".to_owned(), true),
            Transfer::Failed(error) => (format!("failed {error}"), true),
        };
        reported.push(text);
        if last { break; }
    }
    reported
}

#[test]
fn native_mcp_response_headers_reach_the_client_as_the_page_reads_them() {
    run(async {
        let server = peer(|_| Answer::Whole(200, vec![("content-type", "application/json; name=café".to_owned()), ("x-tag", "한".to_owned())], b"{}".to_vec())).await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let http = Arc::new(Ok(Http::for_tests(client, http::IDLE, |url| Ok(url.to_owned()))));
        let (out, mut inbox) = mpsc::channel(8);
        tokio::spawn(http::run(http, 1, need(server.origin.clone()), out));
        let Some(Msg::Http { transfer: Transfer::Head { headers, .. }, .. }) = inbox.recv().await else { panic!("expected response headers") };
        assert!(headers.contains(&("content-type".to_owned(), "application/json; name=café".to_owned())), "{headers:?}");
        assert!(headers.contains(&("x-tag".to_owned(), "\u{ed}\u{95}\u{9c}".to_owned())), "{headers:?}");
        assert_eq!(transfers(&mut inbox, 2).await, ["chunk {}", "end"]);
    });
}

#[test]
fn native_mcp_reads_the_body_of_a_failed_status_only_when_asked() {
    run(async {
        let open = Arc::new(Mutex::new(Vec::new()));
        let server = peer({
            let open = open.clone();
            move |seen: &Seen| match seen.path.as_str() {
                "/endless" => {
                    let (pieces, rx) = mpsc::unbounded_channel();
                    pieces.send(b"body".to_vec()).unwrap();
                    open.lock().unwrap().push(pieces);
                    Answer::Stream(404, Vec::new(), rx)
                }
                "/ok" => Answer::Whole(200, Vec::new(), b"body".to_vec()),
                _ => Answer::Whole(404, Vec::new(), b"body".to_vec()),
            }
        }).await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let http = Arc::new(Ok(Http::for_tests(client, http::IDLE, |url| Ok(url.to_owned()))));
        let (out, mut inbox) = mpsc::channel(8);
        let reading = |path: &str, read_body: ReadBody| HttpNeed { read_body, ..need(format!("{}{path}", server.origin)) };
        tokio::spawn(http::run(http.clone(), 1, reading("/endless", ReadBody::WhenOk), out.clone()));
        assert_eq!(transfers(&mut inbox, 2).await, ["head 404", "end"]);
        // The body is left unread: the response is dropped with its connection while the peer still sends it.
        server.log.until(|_, closed| closed == 1).await;
        tokio::spawn(http::run(http.clone(), 2, reading("/whole", ReadBody::Always), out.clone()));
        assert_eq!(transfers(&mut inbox, 3).await, ["head 404", "chunk body", "end"]);
        tokio::spawn(http::run(http, 3, reading("/ok", ReadBody::WhenOk), out));
        assert_eq!(transfers(&mut inbox, 3).await, ["head 200", "chunk body", "end"]);
    });
}

// The plugin reads a `data:` URL itself, so the client sends nothing (the route fails every request it would send). It
// reports the head and body the MCP oracle recorded, an error of the data URL processor without a head, and a body over
// the bound as it reports an HTTP body over it.
#[test]
fn native_mcp_answers_a_data_url_as_the_plugin_does() {
    run(async {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let http = Arc::new(Ok(Http::for_tests(client, http::IDLE, |url| Err(format!("sent {url}")))));
        let (out, mut inbox) = mpsc::channel(8);
        let recorded = crate::native_services::http::recorded::mcp_data();
        assert!(!recorded.is_empty());
        for (request, row) in (1..).zip(&recorded) {
            tokio::spawn(http::run(http.clone(), request, need(row.url.clone()), out.clone()));
            let Some(Msg::Http { transfer: Transfer::Head { status, status_text, headers }, .. }) = inbox.recv().await else { panic!("{}: a head", row.case) };
            assert_eq!((status, status_text, headers), (row.status, row.status_text.clone(), row.headers.clone()), "{}", row.case);
            let mut body = Vec::new();
            loop {
                match inbox.recv().await {
                    Some(Msg::Http { transfer: Transfer::Chunk(bytes), .. }) => body.extend(bytes),
                    Some(Msg::Http { transfer: Transfer::End, .. }) => break,
                    _ => panic!("{}: a chunk or the end", row.case),
                }
            }
            assert_eq!(body, row.body, "{}", row.case);
        }
        tokio::spawn(http::run(http.clone(), 90, need("data:text/plain".to_owned()), out.clone()));
        assert_eq!(transfers(&mut inbox, 1).await, ["failed failed to process data url"]);
        let bounded = HttpNeed { max_response_bytes: 8, ..need("data:,123456789".to_owned()) };
        tokio::spawn(http::run(http, 91, bounded, out));
        assert_eq!(transfers(&mut inbox, 2).await, ["head 200", "failed Response body too large"]);
    });
}

#[test]
fn native_mcp_counts_json_values_per_event_on_the_client_budget() {
    run(async {
        // Each reply holds about a quarter of the values one event may count, so ten replies pass only when every event
        // starts a new interval on the client's one budget.
        const VALUES: usize = 1 << 13;
        let server = peer(|seen: &Seen| match seen.rpc_method().as_str() {
            "tools/call" => json_answer(200, result(seen, json!({"content": content(&seen.query()), "items": vec![0; VALUES / 4]})), &[]),
            _ => streamable(seen),
        }).await;
        let (owner, _) = owner(Limits { max_values: VALUES, ..LIMITS }, http::IDLE, None);
        let instance = owner.open("entry-values", &format!("{}/mcp", server.origin)).await.unwrap();
        returned(owner.connect(instance, false).await);
        for round in 0..10 {
            let reply = owner.call_tool(instance, call(&round.to_string())).await;
            assert!(matches!(reply, Some(Reply::Returned { .. })), "round {round}: {reply:?}");
            assert_eq!(returned(reply), content(&round.to_string()));
        }
        owner.reset();
    });
}

#[cfg(desktop)]
pub(crate) use process::scripted_stdio as stdio;

#[cfg(desktop)]
mod process {
    use super::*;
    use std::io::{self, Read, Write};
    use std::sync::mpsc::{channel, Receiver, Sender};

    const ENTRY: &str = r#"stdio:{"command":"node","args":["a b","$HOME;&",""],"env":{"Z":"last","A":"first"}}"#;

    #[derive(Default)]
    pub(crate) struct StdioLog {
        approvals: Mutex<Vec<String>>,
        launched: Mutex<Vec<Json>>,
        calls: Mutex<Vec<Json>>,
        stopped: Notify,
    }

    impl StdioLog {
        pub(crate) fn launches(&self) -> usize { self.launched.lock().unwrap().len() }
        pub(crate) fn approvals(&self) -> Vec<String> { self.approvals.lock().unwrap().clone() }
        pub(crate) fn calls(&self) -> Vec<Json> { self.calls.lock().unwrap().clone() }
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Mode { Serve, LaunchFailure, BadHandshake, WriteFailure, FinalLine, SlowStart, Silent }

    // Only the child boundary is synthetic. The owner still runs the production readers, writer and MCP client.
    struct Output(Receiver<Vec<u8>>, io::Cursor<Vec<u8>>);

    impl Read for Output {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            if self.1.position() == self.1.get_ref().len() as u64 {
                // End a stalled test peer if the client waits for a reply to a notification.
                self.1 = io::Cursor::new(self.0.recv_timeout(Duration::from_secs(15)).unwrap_or_default());
            }
            Read::read(&mut self.1, bytes)
        }
    }

    struct Input {
        output: Sender<Vec<u8>>,
        log: Arc<StdioLog>,
        mode: Mode,
        initialized: bool,
        pings: usize,
        remote: Json,
    }

    impl Write for Input {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.mode == Mode::WriteFailure { return Err(io::Error::other("private write error")); }
            let request: Json = serde_json::from_slice(bytes)?;
            let mut eof = false;
            let result = match request["method"].as_str().unwrap() {
                "initialize" if self.mode == Mode::BadHandshake => json!({"diagnostic": "private output"}),
                "initialize" => init_result(),
                "ping" => {
                    self.pings += 1;
                    if self.mode == Mode::Silent || (self.mode == Mode::SlowStart && self.pings == 1) { return Ok(bytes.len()); }
                    json!({})
                }
                "notifications/initialized" if request.get("id").is_none() => {
                    self.initialized = true;
                    return Ok(bytes.len());
                }
                "tools/list" | "tools/call" if !self.initialized => return Err(io::ErrorKind::InvalidData.into()),
                "tools/list" => json!({"tools": self.remote["tools"]}),
                "tools/call" => {
                    self.log.calls.lock().unwrap().push(request["params"].clone());
                    if self.mode == Mode::FinalLine {
                        if request["params"]["arguments"]["q"] == "held" { return Ok(bytes.len()); }
                        eof = true;
                    }
                    json!({"content": self.remote["content"]})
                }
                other => panic!("unexpected method {other}"),
            };
            let mut reply = json!({"jsonrpc": "2.0", "result": result});
            if let Some(id) = request.get("id") { reply["id"] = id.clone(); }
            let mut line = serde_json::to_vec(&reply)?;
            if !eof { line.push(b'\n'); }
            self.output.send(line).map_err(|_| io::ErrorKind::BrokenPipe)?;
            if eof { let _ = self.output.send(Vec::new()); }
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> { Ok(()) }
    }

    fn scripted(mode: Mode, remote: Json) -> (Arc<McpOwner>, Arc<StdioLog>) {
        let mut owner = standard();
        let log = Arc::new(StdioLog::default());
        let launched = log.clone();
        Arc::get_mut(&mut owner).unwrap().launch = Arc::new(move |config| {
            let log = launched.clone();
            log.launched.lock().unwrap().push(json!({"command": config.command, "args": config.args, "env": config.env}));
            if mode == Mode::LaunchFailure { return Err(io::Error::other("private launch error")); }
            let (output, receive) = channel();
            Ok(super::super::stdio::Child {
                stdin: Box::new(Input { output: output.clone(), log: log.clone(), mode, initialized: false, pings: 0, remote: remote.clone() }),
                stdout: Box::new(Output(receive, io::Cursor::new(Vec::new()))),
                stop: Box::new(move || {
                    let _ = output.send(Vec::new());
                    log.stopped.notify_one();
                }),
            })
        });
        (owner, log)
    }

    async fn approval(page: &PageQueue, consumer: Uuid) -> Option<(u64, String)> {
        let PageBatch::Requests { mut requests, .. } = page.next(consumer, 0, MAX_PAGE_WAIT).await else { return None };
        assert_eq!(requests.len(), 1, "one approval per entry");
        let WireRequest::ApproveStdio { id, entry } = requests.pop().unwrap() else { panic!("expected approval") };
        Some((id, entry))
    }

    /// `approve`: what the user answers, or `None` for a user who does not decide.
    pub(crate) fn scripted_stdio(approve: Option<bool>, fail_launch: bool, remote: &Json) -> (Arc<McpOwner>, Arc<StdioLog>) {
        let (owner, log) = scripted(if fail_launch { Mode::LaunchFailure } else { Mode::Serve }, remote.clone());
        let page = owner.page.clone();
        let prompts = log.clone();
        tokio::spawn(async move {
            let consumer = Uuid::new_v4();
            let Some((id, entry)) = approval(&page, consumer).await else { return };
            prompts.approvals.lock().unwrap().push(entry);
            if let Some(approve) = approve { page.answer(consumer, id, Some(approve.to_string())); }
        });
        (owner, log)
    }

    /// Whether the user let a message start the server of `entry`, or why the message goes without it. The end of an
    /// entry that is no longer selected is no failure.
    async fn send(owner: &McpOwner, entry: &str, stop: Arc<AtomicBool>) -> Result<bool, String> {
        match owner.admit(entry, &McpServer::Stdio, None, stop).await {
            Admission::Visit(visit) => { owner.clone().visit(entry.to_owned(), visit, None, owner.message_deadline()).await; }
            Admission::Declined => return Ok(false),
            Admission::LeftOut => {}
        }
        if owner.connected(entry).is_some() { return Ok(true); }
        Err(failure(owner, entry).unwrap_or_else(|| "not selected".to_owned()))
    }

    async fn start(owner: &McpOwner, entry: &str) -> Result<bool, String> {
        owner.select(&[entry.to_owned()]);
        let consumer = Uuid::new_v4();
        let mut opening = Box::pin(send(owner, entry, Default::default()));
        tokio::select! {
            result = &mut opening => result,
            Some((id, requested)) = approval(&owner.page, consumer) => {
                assert_eq!(requested, entry);
                owner.page.answer(consumer, id, Some("true".into()));
                opening.await
            }
        }
    }

    #[test]
    fn native_mcp_stdio_scope() {
        run(async {
            for name in ["./node", "node.exe", "Node", "node ", "other", "cmd"] {
                let (owner, log) = scripted(Mode::LaunchFailure, Json::Null);
                let entry = format!("stdio:{}", json!({"command": name, "args": []}));
                assert!(start(&owner, &entry).await.is_err());
                assert_eq!(log.launches(), 0, "out-of-scope command {name}");
            }
            for name in ["node", "npm", "npx", "docker", "uvx"] {
                let (owner, log) = scripted(Mode::LaunchFailure, Json::Null);
                let entry = format!("stdio:{}", json!({"command": name, "args": "private argument"}));
                let message = start(&owner, &entry).await.unwrap_err();
                assert_eq!(log.launched.lock().unwrap().as_slice(), &[json!({"command":name, "args":["private argument"], "env":{}})]);
                assert!(!message.contains("private"), "launch diagnostic leaked input or child error");
            }
        });
    }

    #[test]
    fn native_mcp_stdio_shared_approval() {
        run(async {
            let (owner, log) = scripted(Mode::Serve, json!({"tools": tools()}));
            owner.select(&[ENTRY.into()]);
            let consumer = Uuid::new_v4();
            assert!(matches!(owner.page.next(consumer, 0, Duration::ZERO).await, PageBatch::Idle));
            owner.select(&[]);
            let mut stale = Box::pin(owner.open_stdio(ENTRY, Some(consumer)));
            assert!(matches!(futures::poll!(&mut stale), std::task::Poll::Ready(Opened::Failed { .. })),
                "a stale first open must not prompt after deselection");
            owner.select(&[ENTRY.into()]);
            let mut page = Box::pin(owner.open_stdio(ENTRY, Some(consumer)));
            let mut send = Box::pin(send(&owner, ENTRY, Default::default()));
            assert!(futures::poll!(&mut page).is_pending());
            assert!(futures::poll!(&mut send).is_pending());
            let (id, requested) = approval(&owner.page, consumer).await.expect("missing approval");
            assert_eq!(requested, ENTRY);
            assert_eq!(log.launches(), 0);
            owner.page.answer(Uuid::new_v4(), id, Some("false".into()));
            owner.page.answer(consumer, id, Some("true".into()));
            let (opened, result) = tokio::join!(page, send);
            let Opened::Opened { instance } = opened else { panic!("approved page did not open") };
            assert_eq!(result, Ok(true));
            assert_eq!(owner.connected(ENTRY), Some(instance));
            assert_eq!(returned(owner.connect(instance, false).await), init_result());
            assert_eq!(owner.open(ENTRY, "https://peer.invalid").await, None, "HTTP cannot reuse a process entry");
            assert_eq!(returned(owner.list_tools(instance).await), tools());
            let approved: Json = serde_json::from_str(requested.strip_prefix("stdio:").unwrap()).unwrap();
            assert_eq!(log.launched.lock().unwrap().as_slice(), &[approved], "launch only the approved arguments and environment");
            owner.select(&[]);
            assert_eq!(owner.connected(ENTRY), None);
            log.stopped.notified().await;
            tokio::select! {
                reopened = owner.open_stdio(ENTRY, Some(consumer)) => assert!(matches!(reopened, Opened::Failed { .. })),
                _ = owner.page.until_queued(1) => panic!("a stale reopen must not prompt after deselection"),
            }

            // The page can end a start whose client it does not know.
            let (send_only, log) = scripted(Mode::Serve, Json::Null);
            assert_eq!(start(&send_only, ENTRY).await, Ok(true));
            send_only.close_stdio(ENTRY);
            assert_eq!(send_only.connected(ENTRY), None);
            log.stopped.notified().await;
        });
    }

    #[test]
    fn native_mcp_stdio_stop_before_approval_prevents_launch() {
        run(async {
            let (owner, log) = scripted(Mode::LaunchFailure, Json::Null);
            owner.select(&[ENTRY.into()]);
            let consumer = Uuid::new_v4();
            let stop = Arc::new(AtomicBool::new(false));
            let mut send = Box::pin(send(&owner, ENTRY, stop.clone()));
            assert!(futures::poll!(&mut send).is_pending());
            let (id, _) = approval(&owner.page, consumer).await.expect("missing approval");
            stop.store(true, Ordering::SeqCst);
            owner.page.answer(consumer, id, Some("true".into()));
            let result = send.await;
            assert_eq!(log.launches(), 0, "approval after Stop launched a command");
            assert!(result.is_err());
        });
    }

    #[test]
    fn native_mcp_stdio_stop_keeps_the_page_waiting_on_the_same_approval() {
        run(async {
            let (owner, log) = scripted(Mode::Serve, json!({"tools": tools()}));
            owner.select(&[ENTRY.into()]);
            let consumer = Uuid::new_v4();
            let stop = Arc::new(AtomicBool::new(false));
            let mut send = Box::pin(send(&owner, ENTRY, stop.clone()));
            assert!(futures::poll!(&mut send).is_pending());
            let (id, _) = approval(&owner.page, consumer).await.expect("missing approval");
            let mut page = Box::pin(owner.open_stdio(ENTRY, Some(consumer)));
            assert!(futures::poll!(&mut page).is_pending());
            stop.store(true, Ordering::SeqCst);
            drop(send);
            owner.page.answer(consumer, id, Some("true".into()));
            let Opened::Opened { instance } = page.await else { panic!("Stop withdrew the page's approval") };
            assert_eq!(log.launches(), 1);
            assert_eq!(returned(owner.list_tools(instance).await), tools());
            owner.reset();
        });
    }

    #[test]
    fn native_mcp_stdio_stale_approval() {
        run(async {
            for action in ["replace", "deselect", "closed", "reset"] {
                let (owner, log) = scripted(Mode::LaunchFailure, Json::Null);
                owner.select(&[ENTRY.into()]);
                let mut opening = Box::pin(send(&owner, ENTRY, Default::default()));
                assert!(futures::poll!(&mut opening).is_pending());
                let consumer = Uuid::new_v4();
                let (id, _) = approval(&owner.page, consumer).await.expect("missing approval");
                match action {
                    "replace" => assert!(matches!(owner.page.next(Uuid::new_v4(), 0, Duration::ZERO).await, PageBatch::Idle),
                        "replacement page must not inherit an approval"),
                    "deselect" => { owner.select(&[]); }
                    "closed" => owner.close_stdio(ENTRY),
                    _ => owner.reset(),
                }
                owner.select(&[ENTRY.into()]);
                owner.page.answer(consumer, id, Some("true".into()));
                assert!(opening.await.is_err(), "{action} must end the old registration");
                if action == "replace" {
                    assert!(matches!(owner.open_stdio(ENTRY, Some(consumer)).await, Opened::Failed { .. }));
                }
                assert_eq!(log.launches(), 0, "stale approval after {action}");
            }
        });
    }

    #[test]
    fn native_mcp_stdio_eof() {
        run(async {
            let (owner, log) = scripted(Mode::FinalLine, json!({"content": content("last")}));
            assert_eq!(start(&owner, ENTRY).await, Ok(true));
            let instance = owner.connected(ENTRY).unwrap();
            let mut held = Box::pin(owner.page_call(instance, call("held")));
            assert!(futures::poll!(&mut held).is_pending());
            assert_eq!(returned(owner.call_tool(instance, call("last")).await), content("last"));
            assert!(matches!(held.await, CallReply::Gone | CallReply::Failed { .. }), "a submitted call is never safe to replay");
            log.stopped.notified().await;
            assert_eq!(owner.list_tools(instance).await, None, "a dead actor cannot list cached tools");
            assert_eq!(owner.connected(ENTRY), None);
            assert_eq!(log.calls(), [parse(Some(call("held"))), parse(Some(call("last")))]);
            assert_eq!(log.launches(), 1);
        });
    }

    #[test]
    fn native_mcp_stdio_handshake_failure() {
        run(async {
            for (mode, expected) in [
                (Mode::BadHandshake, "Error: Failed to initialize stdio MCP: MCP Handshake Failed"),
                (Mode::WriteFailure, "Error: Failed to initialize stdio MCP: Error: MCP write failed"),
            ] {
                let (owner, log) = scripted(mode, Json::Null);
                assert_eq!(start(&owner, ENTRY).await, Err(expected.to_owned()));
                log.stopped.notified().await;
                assert_eq!(owner.connected(ENTRY), None);
                assert_eq!(log.launches(), 1);
            }
        });
    }

    // The first start can install the server, so it goes on when the message no longer waits for it.
    #[test]
    fn native_mcp_stdio_start_outlives_its_message() {
        run(async {
            let (mut owner, log) = scripted(Mode::SlowStart, json!({"tools": tools()}));
            Arc::get_mut(&mut owner).unwrap().timing = Timing { message: Duration::from_millis(50), ..TIMING };
            assert_eq!(start(&owner, ENTRY).await, Err("Error: MCP server did not answer in time".to_owned()));
            assert!(!owner.due(ENTRY, None), "the next message waits again");
            while owner.connected(ENTRY).is_none() { tokio::time::sleep(Duration::from_millis(10)).await; }
            assert_eq!(start(&owner, ENTRY).await, Ok(true));
            assert_eq!((failure(&owner, ENTRY), log.launches()), (None, 1));
            owner.reset();

            let (mut owner, log) = scripted(Mode::Silent, Json::Null);
            Arc::get_mut(&mut owner).unwrap().timing = Timing { start: Duration::from_millis(50), ..TIMING };
            let expected = "Error: Failed to initialize stdio MCP: Error: MCP server did not answer in time";
            assert_eq!(start(&owner, ENTRY).await, Err(expected.to_owned()));
            log.stopped.notified().await;
        });
    }

    // The user can add a server that no message selects yet.
    #[test]
    fn native_mcp_stdio_start_of_the_page_outlives_a_selection_without_it() {
        run(async {
            let (owner, log) = scripted(Mode::Serve, json!({"tools": tools()}));
            owner.select(&[ENTRY.into()]);
            let consumer = Uuid::new_v4();
            let mut page = Box::pin(owner.open_stdio(ENTRY, Some(consumer)));
            assert!(futures::poll!(&mut page).is_pending());
            let (id, _) = approval(&owner.page, consumer).await.expect("missing approval");
            owner.select(&[]);
            owner.page.answer(consumer, id, Some("true".into()));
            let Opened::Opened { instance } = page.await else { panic!("a message ended the start of the page") };
            assert_eq!(returned(owner.list_tools(instance).await), tools());
            owner.select(&[]);
            assert_eq!(owner.connected(ENTRY), None);
            log.stopped.notified().await;
        });
    }
}
