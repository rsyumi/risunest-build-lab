//! The contract paths the oracle cannot show: what a step that stops the client hands back, `serverInfo`, the protocol
//! errors, and what a stdio call does when a write fails or the client is closed while it starts.

use super::replay::{budget, numbered, run, text, Numbered};
use super::{Action, Call, Client, Event, Outcome, Stopped};
use crate::exchange::ServiceError;
use crate::js::{lossy, units};
use risunest_ir::rng::Rng;
use risunest_ir::{json, Budget, Error, Value};

const URL: &str = "https://mcp.synthetic.test/mcp";
const INFO: &str = r#"{"protocolVersion":"2025-03-26","capabilities":{"tools":{}},"serverInfo":{"name":"Synthetic MCP","version":"1.0.0"}}"#;
const AUTHORIZE: &str = "https://auth.synthetic.test/authorize";
const TOKEN: &str = "https://auth.synthetic.test/token";
const REGISTER: &str = "https://auth.synthetic.test/register";
const REGISTERED: &str = r#"{"client_id":"client-1","client_secret":"secret-1"}"#;

fn id(n: u64) -> String { format!("{n:08}-0000-4000-8000-{n:012}") }
fn result(n: u64, value: &str) -> String { format!(r#"{{"jsonrpc":"2.0","id":"{}","result":{value}}}"#, id(n)) }
fn event(data: &str) -> String { format!("data: {data}\n\n") }

fn head(request: u64, status: u16, content_type: Option<&str>) -> Event {
    let headers = content_type.map(|kind| vec![("Content-Type".to_owned(), kind.to_owned())]).unwrap_or_default();
    Event::Head { request, status, status_text: String::new(), headers }
}

fn json_answer(request: u64, body: &str) -> Vec<Event> {
    vec![head(request, 200, Some("application/json")), Event::Chunk { request, bytes: body.as_bytes().to_vec() }, Event::End { request }]
}

fn encoded(value: &Value, b: &Budget) -> String { json::stringify(value, b).unwrap().map_or_else(|| "undefined".to_owned(), |text| lossy(&units(&text))) }

/// The `Settled` actions, as `op returned <JSON>` or `op threw <text>`.
fn settled(actions: &[Action], b: &Budget) -> Vec<String> {
    actions.iter().filter_map(|action| match action {
        Action::Settled { op, outcome: Outcome::Returned(value) } => Some(format!("{op} returned {}", encoded(value, b))),
        Action::Settled { op, outcome: Outcome::Threw(message) } => Some(format!("{op} threw {}", lossy(&units(message)))),
        _ => None,
    }).collect()
}

/// The requests sent: number, URL and body.
fn sends(actions: &[Action]) -> Vec<(u64, String, String)> {
    actions.iter().filter_map(|action| match action {
        Action::Send { request, need } => Some((*request, need.request.url.clone(), String::from_utf8_lossy(&need.request.body).into_owned())),
        _ => None,
    }).collect()
}

fn opens_or_asks(actions: &[Action]) -> bool { actions.iter().any(|action| matches!(action, Action::OpenUrl { .. } | Action::Prompt { .. })) }

fn http(rng: Box<dyn Rng + Send>, b: &Budget) -> Client { Client::http(&text(URL, b), rng, b).unwrap() }

/// A streamable client after its handshake: requests 1 and 2 sent, ids 1 to 3 drawn.
fn connected(rng: Box<dyn Rng + Send>, b: &Budget) -> Client {
    let mut client = http(rng, b);
    let mut events = vec![Event::Start { op: 1, call: Call::Connect }];
    events.extend(json_answer(1, &result(2, INFO)));
    events.push(head(2, 202, None));
    let actions = run(&mut client, events, b);
    assert_eq!(settled(&actions, b), [format!("1 returned {INFO}")]);
    client
}

/// The ids [`Numbered`] gives until the `from`th, whose first draw fails as a budget limit does.
struct FailFrom { ids: Box<Numbered>, draws: usize, from: usize }

impl Rng for FailFrom {
    fn random(&mut self) -> Result<f64, Error> {
        self.draws += 1;
        if self.draws > (self.from - 1) * 16 { return Err(Error::Limit("synthetic-entropy")); }
        self.ids.random()
    }
}

fn fail_from(from: usize) -> Box<FailFrom> { Box::new(FailFrom { ids: numbered(), draws: 0, from }) }

fn discovery(authorize: &str, token: &str, register: &str) -> String {
    format!(r#"{{"authorization_endpoint":"{authorize}","token_endpoint":"{token}","registration_endpoint":"{register}"}}"#)
}

/// Connect on a new client, answered with `401`: the refresh lookup comes next.
fn unauthorized(rng: Box<dyn Rng + Send>, b: &Budget) -> Client {
    let mut client = http(rng, b);
    client.set_may_login(true);
    let actions = run(&mut client, vec![Event::Start { op: 1, call: Call::Connect }, head(1, 401, Some("text/plain"))], b);
    assert!(matches!(actions.last(), Some(Action::LoadRefresh { load: 1 })), "{actions:?}");
    client
}

/// No stored record, and the discovery (request 2) answered with `found`.
fn discovered(client: &mut Client, found: &str, b: &Budget) -> Vec<Action> {
    let mut events = vec![Event::Refresh { load: 1, record: None }];
    events.extend(json_answer(2, found));
    run(client, events, b)
}

/// The registration (request 3) answered.
fn registered(client: &mut Client, b: &Budget) -> Vec<Action> {
    run(client, vec![head(3, 201, Some("application/json")), Event::Chunk { request: 3, bytes: REGISTERED.as_bytes().to_vec() }, Event::End { request: 3 }], b)
}

// A step that stops the client hands back what it did before the failure: a call that ended in it keeps its `Settled`,
// `pending()` names the call whose failure stopped the client, and every later event is refused.
#[test]
fn a_failing_step_keeps_its_earlier_actions() {
    let b = budget();
    // Ids 4 and 5 go to the two calls; the sixth, for the next tool page, fails.
    let mut client = connected(fail_from(6), &b);
    let actions = run(&mut client, vec![
        Event::Start { op: 2, call: Call::CallTool { name: text("echo", &b), arguments: None } }, Event::Start { op: 3, call: Call::ListTools },
        head(3, 200, Some("text/event-stream")), head(4, 200, Some("text/event-stream")),
    ], &b);
    assert_eq!(sends(&actions).len(), 2, "{actions:?}");
    let both = format!("{}{}", event(&result(4, r#"{"content":[]}"#)), event(&result(5, r#"{"tools":[],"nextCursor":"page-2"}"#)));
    let Err(Stopped { error, actions }) = client.handle(Event::Chunk { request: 3, bytes: both.into_bytes() }, &b) else { panic!("the step went on") };
    assert_eq!(error, ServiceError::Limit(Error::Limit("synthetic-entropy")));
    assert_eq!(settled(&actions, &b), ["2 returned []"]);
    assert_eq!(client.pending(), [3]);
    let Err(Stopped { error, actions }) = client.handle(Event::End { request: 3 }, &b) else { panic!("a stopped client went on") };
    assert_eq!((error, actions.len()), (ServiceError::Protocol("mcp-stopped"), 0));
}

// The refresh record stored in the step that stops the client reaches the owner.
#[test]
fn a_failing_step_keeps_its_refresh_record() {
    let b = budget();
    // Ids 3 to 5 are the verifier and the state the login page returns; the sixth, for the `initialize` after it, fails.
    let mut client = unauthorized(fail_from(6), &b);
    discovered(&mut client, &discovery(AUTHORIZE, TOKEN, REGISTER), &b);
    assert!(opens_or_asks(&registered(&mut client, &b)));
    run(&mut client, vec![Event::Answer { prompt: 1, text: text("synthetic-code", &b) }], &b);
    let helper = format!(r#"{{"success":true,"payload":{{"code":"auth-code-1","state":"{}"}}}}"#, id(5));
    run(&mut client, json_answer(4, &helper), &b);
    let token = r#"{"access_token":"token-1","refresh_token":"refresh-1","token_type":"Bearer"}"#;
    run(&mut client, vec![head(5, 200, Some("application/json")), Event::Chunk { request: 5, bytes: token.as_bytes().to_vec() }], &b);
    let Err(Stopped { error, actions }) = client.handle(Event::End { request: 5 }, &b) else { panic!("the step went on") };
    assert_eq!(error, ServiceError::Limit(Error::Limit("synthetic-entropy")));
    assert!(matches!(actions.as_slice(), [Action::StoreRefresh(record)] if encoded(&record.refresh_token, &b) == r#""refresh-1""#), "{actions:?}");
    assert_eq!(client.pending(), [1]);
}

// A message nested deeper than the budget allows stops the client, and the call it answers stays pending for the owner
// to end.
#[test]
fn a_call_that_stops_the_client_stays_pending() {
    let b = budget();
    let mut client = connected(numbered(), &b);
    run(&mut client, vec![Event::Start { op: 2, call: Call::CallTool { name: text("echo", &b), arguments: None } }], &b);
    let deep = format!("{}{}", "[".repeat(200), "]".repeat(200));
    let mut events = json_answer(3, &deep);
    let end = events.pop().unwrap();
    run(&mut client, events, &b);
    let Err(Stopped { error, actions }) = client.handle(end, &b) else { panic!("the step went on") };
    assert_eq!(error, ServiceError::Limit(Error::Limit("json-depth")));
    assert!(actions.is_empty(), "{actions:?}");
    assert_eq!(client.pending(), [2]);
}

// `serverInfo` is set as soon as an `initialize` answer with one arrives, replaced by a later one, and kept by a
// handshake whose answer has none and by `destroy()`.
#[test]
fn server_info_follows_the_latest_handshake() {
    let b = budget();
    let info = |client: &Client| encoded(&client.server_info(&b).unwrap(), &b);
    let mut client = http(numbered(), &b);
    assert_eq!(info(&client), "undefined");
    let in_session = |request| Event::Head {
        request, status: 200, status_text: String::new(),
        headers: vec![("Content-Type".to_owned(), "application/json".to_owned()), ("Mcp-Session-Id".to_owned(), "session".to_owned())],
    };
    let call = |op| Event::Start { op, call: Call::CallTool { name: text("echo", &b), arguments: None } };
    let answer = |request, body: String| vec![in_session(request), Event::Chunk { request, bytes: body.into_bytes() }, Event::End { request }];
    let mut events = vec![Event::Start { op: 1, call: Call::Connect }];
    events.extend(answer(1, result(2, INFO)));
    run(&mut client, events, &b);
    assert_eq!(info(&client), INFO, "before the notification is answered");
    let actions = run(&mut client, vec![head(2, 202, None)], &b);
    assert_eq!(settled(&actions, &b), [format!("1 returned {INFO}")]);
    // The server forgot the session of the call, so the client connects again.
    let second = INFO.replace("Synthetic MCP", "Second");
    let mut events = vec![call(2), head(3, 404, None)];
    events.extend(answer(4, result(5, &second)));
    run(&mut client, events, &b);
    assert_eq!(info(&client), second);
    run(&mut client, vec![head(5, 202, None), head(6, 200, None)], &b);
    let mut events = vec![call(3), head(7, 404, None)];
    events.extend(answer(8, result(9, r#"{"protocolVersion":"2025-03-26","capabilities":{}}"#)));
    let actions = run(&mut client, events, &b);
    assert_eq!(settled(&actions, &b), [r#"3 returned [{"type":"text","text":"Error calling echo: {\"code\":500,\"message\":\"Internal Error\"}"}]"#]);
    run(&mut client, vec![Event::Start { op: 4, call: Call::Close }], &b);
    assert_eq!(info(&client), second);
}

// An event that answers nothing the core asked for stops the client, and every later event is refused.
#[test]
fn protocol_errors_stop_the_client() {
    let b = budget();
    let connect = || Event::Start { op: 1, call: Call::Connect };
    let json_head = || head(1, 200, Some("application/json"));
    let cases: Vec<(&str, Vec<Event>, Event)> = vec![
        ("mcp-op-id", vec![connect()], connect()),
        ("mcp-event-order", vec![connect(), json_head()], json_head()),
        ("mcp-event-order", vec![connect()], Event::Chunk { request: 1, bytes: b"{}".to_vec() }),
        ("mcp-unknown-request", vec![connect()], head(2, 200, None)),
        ("mcp-unknown-timer", vec![], Event::Timer { timer: 1 }),
        ("mcp-unknown-write", vec![], Event::Written { write: 1, error: None }),
        ("mcp-unknown-prompt", vec![], Event::Answer { prompt: 1, text: text("code", &b) }),
        ("mcp-unknown-load", vec![], Event::Refresh { load: 1, record: None }),
        ("mcp-not-stdio", vec![], Event::Stdout { bytes: b"{}\n".to_vec() }),
    ];
    for (name, before, event) in cases {
        let mut client = http(numbered(), &b);
        run(&mut client, before, &b);
        let Err(Stopped { error, .. }) = client.handle(event, &b) else { panic!("{name}: the event was taken") };
        assert_eq!(error, ServiceError::Protocol(name));
        let Err(Stopped { error, actions }) = client.handle(Event::Start { op: 9, call: Call::Close }, &b) else { panic!("{name}: a stopped client went on") };
        assert_eq!((error, actions.len()), (ServiceError::Protocol("mcp-stopped"), 0), "{name}");
    }
}

// A failed write in the stdio start ends the Connect as `initializeMCPs` wraps the error.
#[test]
fn stdio_start_write_failure_is_wrapped() {
    let b = budget();
    let mut client = Client::stdio(numbered(), &b).unwrap();
    let actions = run(&mut client, vec![Event::Start { op: 1, call: Call::Connect }], &b);
    assert!(matches!(actions.as_slice(), [Action::Write { write: 1, .. }]), "{actions:?}");
    let actions = run(&mut client, vec![Event::Written { write: 1, error: Some(text("Error: EPIPE", &b)) }], &b);
    assert_eq!(settled(&actions, &b), ["1 threw Error: Failed to initialize stdio MCP: Error: EPIPE"]);
    assert!(client.pending().is_empty());
}

// A server that is closed before it answered ends the start at once, also while the pipe to it is full.
#[test]
fn closing_ends_a_stdio_start() {
    let b = budget();
    for written in [vec![], vec![Event::Written { write: 1, error: None }]] {
        let mut client = Client::stdio(numbered(), &b).unwrap();
        run(&mut client, vec![Event::Start { op: 1, call: Call::Connect }], &b);
        run(&mut client, written, &b);
        let actions = run(&mut client, vec![Event::Start { op: 2, call: Call::Close }], &b);
        assert_eq!(settled(&actions, &b), ["2 returned undefined", "1 threw Error: Failed to initialize stdio MCP: Error: MCP client stopped"]);
        assert_eq!(actions.iter().filter(|action| matches!(action, Action::Kill)).count(), 1, "{actions:?}");
    }
}

// The message of a call that could not be written ends the call, and an answer to it is ignored.
#[test]
fn a_failed_write_ends_its_stdio_call() {
    let b = budget();
    let mut client = Client::stdio(numbered(), &b).unwrap();
    run(&mut client, vec![
        Event::Start { op: 1, call: Call::Connect }, Event::Written { write: 1, error: None },
        Event::Stdout { bytes: format!("{}\n", result(2, "{}")).into_bytes() }, Event::Written { write: 2, error: None },
        Event::Stdout { bytes: format!("{}\n", result(3, INFO)).into_bytes() }, Event::Written { write: 3, error: None },
    ], &b);
    let actions = run(&mut client, vec![Event::Start { op: 2, call: Call::ListTools }, Event::Written { write: 4, error: Some(text("Error: EPIPE", &b)) }], &b);
    assert_eq!(settled(&actions, &b), ["2 threw Error: Failed to send stdio MCP request"]);
    let actions = run(&mut client, vec![Event::Stdout { bytes: format!("{}\n", result(5, r#"{"tools":[]}"#)).into_bytes() }], &b);
    assert!(actions.is_empty(), "{actions:?}");
}
