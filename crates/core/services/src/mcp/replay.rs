//! Replays the MCP oracle (`benchmarks/rust-core-oracles/services-mcp.oracle.test.ts`): each case's steps as events on
//! one client, against what TypeScript sent, aborted, settled, opened, asked, loaded, stored, timed, wrote and killed
//! in each step. A write is answered as soon as it is asked for, as the case's child process does. The calls one step
//! ends are compared without their order. A thrown message of an operation the case marks as engine text matches up to
//! the error name.

use super::{Action, Call, Client, Event, Outcome, RefreshRecord};
use crate::exchange::{HttpNeed, ReadBody, Transport};
use crate::js::{lossy, units};
use risunest_ir::provider::{HttpMethod, HttpRequestSpec, ResponseKind};
use risunest_ir::rng::Rng;
use risunest_ir::{json, Budget, Error, Limits, Text, Value};
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

const STREAMABLE: (&[u8], &[u8]) = (
    include_bytes!("../../../../../tests/fixtures/rust-core/services/mcp/streamable.cases.json"),
    include_bytes!("../../../../../tests/fixtures/rust-core/services/mcp/streamable.expected.json"),
);
const LEGACY: (&[u8], &[u8]) = (
    include_bytes!("../../../../../tests/fixtures/rust-core/services/mcp/legacy.cases.json"),
    include_bytes!("../../../../../tests/fixtures/rust-core/services/mcp/legacy.expected.json"),
);
const OAUTH: (&[u8], &[u8]) = (
    include_bytes!("../../../../../tests/fixtures/rust-core/services/mcp/oauth.cases.json"),
    include_bytes!("../../../../../tests/fixtures/rust-core/services/mcp/oauth.expected.json"),
);
const STDIO: (&[u8], &[u8]) = (
    include_bytes!("../../../../../tests/fixtures/rust-core/services/mcp/stdio.cases.json"),
    include_bytes!("../../../../../tests/fixtures/rust-core/services/mcp/stdio.expected.json"),
);

pub(super) fn budget() -> Budget {
    Budget::new(Limits { max_owned_bytes: 1 << 30, max_json_bytes: 1 << 28, max_text_units: 1 << 28, max_values: 1 << 26, max_depth: 100, max_work: 1 << 40 },
        Arc::new(AtomicBool::new(false))).unwrap()
}

fn parse(bytes: &[u8], b: &Budget) -> Value {
    assert!(!bytes.contains(&13), "fixtures use LF");
    json::parse_json(std::str::from_utf8(bytes).unwrap(), b).unwrap()
}

fn get<'a>(value: &'a Value, key: &str, b: &Budget) -> Option<&'a Value> { value.get(key.as_bytes(), b).unwrap() }
fn need<'a>(value: &'a Value, key: &str, b: &Budget) -> &'a Value { get(value, key, b).unwrap_or_else(|| panic!("missing `{key}`")) }
fn list(value: &Value) -> &[Value] { value.array().expect("an array") }
fn string(value: &Value) -> String { match value { Value::Text(text) => lossy(&units(text)), other => panic!("not a string: {other:?}") } }
fn number(value: &Value) -> u64 { match value { Value::Number(number) => *number as u64, other => panic!("not a number: {other:?}") } }
fn copy(value: &Value, b: &Budget) -> Value { risunest_ir::chat::copy_value(value, 0, b).unwrap() }
fn encoded(value: &Value, b: &Budget) -> String { json::stringify(value, b).unwrap().map_or_else(|| "undefined".to_owned(), |text| lossy(&units(&text))) }
pub(super) fn text(value: &str, b: &Budget) -> Text { Text::from_str(value, b).unwrap() }

/// The `n`th id `v4()` gives in the oracle is `${pad8(n)}-0000-4000-8000-${pad12(n)}`: its sixteen draws are the bytes
/// of that id.
pub(super) struct Numbered { draws: Arc<AtomicUsize> }

impl Rng for Numbered {
    fn random(&mut self) -> Result<f64, Error> {
        let draw = self.draws.fetch_add(1, Ordering::Relaxed);
        let n = draw / 16 + 1;
        let hex = format!("{n:08}000040008000{n:012}");
        let byte = u8::from_str_radix(&hex[(draw % 16) * 2..][..2], 16).unwrap();
        Ok(f64::from(byte) / 256.0)
    }
}

fn base64(source: &str) -> Vec<u8> {
    let (mut bits, mut count, mut output) = (0u32, 0, Vec::new());
    for byte in source.bytes().filter(|byte| *byte != b'=') {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            other => panic!("base64 {other}"),
        };
        bits = (bits << 6) | u32::from(value);
        count += 6;
        if count >= 8 {
            count -= 8;
            output.push((bits >> count) as u8);
            bits &= (1 << count) - 1;
        }
    }
    output
}

/// A step's record, in the oracle's form.
#[derive(Default, Debug, PartialEq)]
struct Record {
    sent: Vec<String>,
    aborted: Vec<u64>,
    settled: Vec<String>,
    opened: Vec<String>,
    asked: Vec<String>,
    loads: Vec<u64>,
    stored: Vec<String>,
    timers: Vec<String>,
    writes: Vec<String>,
    kills: u64,
}

fn sent(request: u64, method: &str, url: &str, headers: &[(String, String)], body: Option<&str>, b: &Budget) -> String {
    let headers: Vec<String> = headers.iter().map(|(name, value)| format!("{}={}", encoded(&Value::Text(text(name, b)), b), encoded(&Value::Text(text(value, b)), b))).collect();
    format!("#{request} {method} {url} [{}] {}", headers.join(", "), body.unwrap_or("null"))
}

fn settled(op: &str, outcome: &str) -> String { format!("{op} {outcome}") }

fn field(value: &Value, b: &Budget) -> String {
    if let Some(value) = get(value, "value", b) { return encoded(value, b); }
    assert!(matches!(get(value, "undefined", b), Some(Value::Bool(true))));
    "undefined".to_owned()
}

fn expected_record(step: &Value, ops: &[String], engine: &[String], b: &Budget) -> Record {
    let strings = |key: &str| get(step, key, b).map_or_else(Vec::new, |values| list(values).iter().map(string).collect());
    let numbers = |key: &str| get(step, key, b).map_or_else(Vec::new, |values| list(values).iter().map(number).collect());
    let entries = |key: &str| get(step, key, b).map_or(&[][..], list);
    let mut record = Record {
        sent: entries("sent").iter().map(|entry| {
            let headers: Vec<(String, String)> = list(need(entry, "headers", b)).iter().map(|pair| (string(&list(pair)[0]), string(&list(pair)[1]))).collect();
            let body = match need(entry, "body", b) { Value::Null => None, body => Some(string(body)) };
            sent(number(need(entry, "request", b)), &string(need(entry, "method", b)), &string(need(entry, "url", b)), &headers, body.as_deref(), b)
        }).collect(),
        aborted: numbers("aborted"),
        settled: entries("settled").iter().map(|entry| {
            let op = string(need(entry, "op", b));
            assert!(ops.contains(&op), "settled op {op} was never started");
            let outcome = match get(entry, "thrown", b) {
                Some(thrown) if engine.contains(&op) => format!("threw {}", error_name(&string(thrown))),
                Some(thrown) => format!("threw {}", string(thrown)),
                None => format!("returned {}", field(entry, b)),
            };
            settled(&op, &outcome)
        }).collect(),
        opened: strings("opened"),
        asked: strings("asked"),
        loads: numbers("loads"),
        stored: entries("stored").iter().map(|entry| {
            ["clientId", "clientSecret", "refreshToken", "tokenUrl"].iter().map(|key| field(need(entry, key, b), b)).collect::<Vec<_>>().join(" ")
        }).collect(),
        timers: entries("timers").iter().map(|entry| format!("{} {}", number(need(entry, "timer", b)), number(need(entry, "ms", b)))).collect(),
        writes: strings("writes"),
        kills: get(step, "kills", b).map_or(0, number),
    };
    record.settled.sort();
    record
}

/// The error name of `String(error)`, the part before the first colon.
fn error_name(message: &str) -> &str { &message[..message.find(':').unwrap_or(message.len())] }

fn record_actions(actions: Vec<Action>, record: &mut Record, ops: &[String], engine: &[String], b: &Budget) -> Vec<u64> {
    let mut writes = Vec::new();
    for action in actions {
        match action {
            Action::Send { request, need } => {
                let method = match need.request.method { HttpMethod::Get => "GET", HttpMethod::Post => "POST", other => panic!("{other:?}") };
                let body = (method != "GET").then(|| String::from_utf8(need.request.body.clone()).unwrap());
                assert!(method != "GET" || need.request.body.is_empty());
                record.sent.push(sent(request, method, &need.request.url, &need.request.headers, body.as_deref(), b));
            }
            Action::Abort { request } => record.aborted.push(request),
            Action::StartTimer { timer, ms } => record.timers.push(format!("{timer} {ms}")),
            Action::Write { write, bytes } => {
                record.writes.push(String::from_utf8(bytes).unwrap());
                writes.push(write);
            }
            Action::Kill => record.kills += 1,
            Action::OpenUrl { url } => record.opened.push(url),
            Action::Prompt { message, .. } => record.asked.push(message.to_owned()),
            Action::LoadRefresh { load } => record.loads.push(load),
            Action::StoreRefresh(RefreshRecord { client_id, client_secret, refresh_token, token_url }) => {
                let fields = [client_id, client_secret, refresh_token, token_url].iter()
                    .map(|value| if matches!(value, Value::Undefined) { "undefined".to_owned() } else { encoded(value, b) }).collect::<Vec<_>>();
                record.stored.push(fields.join(" "));
            }
            Action::Settled { op, outcome } => {
                let name = &ops[op as usize - 1];
                let outcome = match outcome {
                    Outcome::Returned(Value::Undefined) => "returned undefined".to_owned(),
                    Outcome::Returned(value) => format!("returned {}", encoded(&value, b)),
                    Outcome::Threw(message) if engine.contains(name) => format!("threw {}", error_name(&lossy(&units(&message)))),
                    Outcome::Threw(message) => format!("threw {}", lossy(&units(&message))),
                };
                record.settled.push(settled(name, &outcome));
            }
        }
    }
    writes
}

fn event(step: &Value, ops: &mut Vec<String>, b: &Budget) -> Event {
    if let Some(start) = get(step, "start", b) {
        let op = string(need(start, "op", b));
        let id = match ops.iter().position(|known| *known == op) {
            Some(index) => index as u64 + 1,
            None => { ops.push(op); ops.len() as u64 }
        };
        let call = match string(need(start, "call", b)).as_str() {
            "connect" => Call::Connect,
            "listTools" => Call::ListTools,
            "callTool" => Call::CallTool { name: text(&string(need(start, "name", b)), b), arguments: get(start, "args", b).map(|args| copy(args, b)) },
            "close" => Call::Close,
            other => panic!("call {other}"),
        };
        return Event::Start { op: id, call };
    }
    if let Some(head) = get(step, "head", b) {
        let headers = get(head, "headers", b).map_or_else(Vec::new, |headers| list(headers).iter().map(|pair| (string(&list(pair)[0]), string(&list(pair)[1]))).collect());
        return Event::Head {
            request: number(need(head, "request", b)), status: number(need(head, "status", b)) as u16,
            status_text: get(head, "statusText", b).map_or_else(String::new, string), headers,
        };
    }
    if let Some(chunk) = get(step, "chunk", b) {
        let bytes = match get(chunk, "base64", b) { Some(encoded) => base64(&string(encoded)), None => string(need(chunk, "text", b)).into_bytes() };
        return Event::Chunk { request: number(need(chunk, "request", b)), bytes };
    }
    if let Some(end) = get(step, "end", b) { return Event::End { request: number(need(end, "request", b)) }; }
    if let Some(fail) = get(step, "fail", b) {
        let error = format!("TypeError: {}", string(need(fail, "error", b)));
        return Event::Failed { request: number(need(fail, "request", b)), error: text(&error, b) };
    }
    if let Some(timer) = get(step, "timer", b) { return Event::Timer { timer: number(timer) }; }
    if let Some(answer) = get(step, "answer", b) {
        return Event::Answer { prompt: number(need(answer, "prompt", b)), text: text(&string(need(answer, "text", b)), b) };
    }
    if let Some(refresh) = get(step, "refresh", b) {
        let record = match need(refresh, "record", b) { Value::Null => None, record => Some(copy(record, b)) };
        return Event::Refresh { load: number(need(refresh, "load", b)), record };
    }
    Event::Stdout { bytes: string(need(step, "stdout", b)).into_bytes() }
}

fn replay((cases, expected): (&[u8], &[u8])) -> usize {
    let b = budget();
    let fixture = parse(cases, &b);
    let expected = parse(expected, &b);
    let digest: String = Sha256::digest(cases).iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(string(need(&expected, "fixtureSha256", &b)), digest, "the expectations were generated from other fixtures");
    let entries = list(need(&fixture, "cases", &b));
    let results = list(need(&expected, "cases", &b));
    assert_eq!(entries.len(), results.len());
    for (entry, result) in entries.iter().zip(results) {
        let id = string(need(entry, "id", &b));
        assert_eq!(string(need(result, "id", &b)), id);
        let result = need(result, "result", &b);
        let engine: Vec<String> = get(entry, "engine", &b).map_or_else(Vec::new, |engine| list(engine).iter().map(string).collect());
        let draws = Arc::new(AtomicUsize::new(0));
        let rng = Box::new(Numbered { draws: draws.clone() });
        let client = need(entry, "client", &b);
        let may_login = !matches!(get(client, "mayLogin", &b), Some(Value::Bool(false)));
        let mut client = match get(client, "url", &b) {
            Some(url) => Client::http(&text(&string(url), &b), rng, &b),
            None => Client::stdio(rng, &b),
        }.unwrap_or_else(|error| panic!("{id}: {error:?}"));
        client.set_may_login(may_login);
        let mut ops: Vec<String> = Vec::new();
        let steps = list(need(entry, "steps", &b));
        let wanted = list(need(result, "steps", &b));
        assert_eq!(steps.len(), wanted.len(), "{id}: steps");
        for (index, (step, wanted)) in steps.iter().zip(wanted).enumerate() {
            let event = event(step, &mut ops, &b);
            let mut record = Record::default();
            let actions = client.handle(event, &b).unwrap_or_else(|error| panic!("{id} step {index}: {error:?}"));
            let mut writes = record_actions(actions, &mut record, &ops, &engine, &b);
            while let Some(write) = (!writes.is_empty()).then(|| writes.remove(0)) {
                let actions = client.handle(Event::Written { write, error: None }, &b).unwrap_or_else(|error| panic!("{id} step {index}: {error:?}"));
                writes.extend(record_actions(actions, &mut record, &ops, &engine, &b));
            }
            record.settled.sort();
            assert_eq!(record, expected_record(wanted, &ops, &engine, &b), "{id} step {index}");
        }
        let mut pending: Vec<String> = client.pending().iter().map(|op| ops[*op as usize - 1].clone()).collect();
        pending.sort();
        let wanted: Vec<String> = list(need(result, "pending", &b)).iter().map(string).collect();
        assert_eq!(pending, wanted, "{id}: pending");
        let draws = draws.load(Ordering::Relaxed);
        assert_eq!(draws % 16, 0, "{id}: draws");
        assert_eq!(draws / 16, number(need(result, "uuids", &b)) as usize, "{id}: ids drawn");
    }
    entries.len()
}

#[test]
fn oracle_streamable() { assert_ne!(replay(STREAMABLE), 0); }

#[test]
fn oracle_legacy() { assert_ne!(replay(LEGACY), 0); }

#[test]
fn oracle_oauth() { assert_ne!(replay(OAUTH), 0); }

#[test]
fn oracle_stdio() { assert_ne!(replay(STDIO), 0); }

pub(super) fn numbered() -> Box<Numbered> { Box::new(Numbered { draws: Arc::new(AtomicUsize::new(0)) }) }

pub(super) fn run(client: &mut Client, events: Vec<Event>, b: &Budget) -> Vec<Action> {
    let mut actions = Vec::new();
    for event in events { actions.extend(client.handle(event, b).unwrap()); }
    actions
}

fn stdio_until_initialized_write(b: &Budget) -> Client {
    let mut client = Client::stdio(numbered(), b).unwrap();
    let actions = run(&mut client, vec![Event::Start { op: 1, call: Call::Connect }], b);
    assert!(matches!(actions.as_slice(), [Action::Write { write: 1, .. }]), "{actions:?}");
    let actions = run(&mut client, vec![
        Event::Written { write: 1, error: None },
        Event::Stdout { bytes: b"\xff\xfe\n not json\n{\"jsonrpc\":\"2.0\",\"id\":\"00000002-00".to_vec() },
        Event::Stdout { bytes: b"00-4000-8000-000000000002\",\"result\":{}}\r\n".to_vec() },
        Event::Timer { timer: 1 },
    ], b);
    let Some(Action::Write { write: 2, bytes }) = actions.last() else { panic!("{actions:?}") };
    assert!(String::from_utf8_lossy(bytes).contains("\"method\":\"initialize\""));
    let answer = r#"{"jsonrpc":"2.0","id":"00000003-0000-4000-8000-000000000003","result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"s","version":"1"}}}"#;
    let (first, second) = answer.as_bytes().split_at(40);
    let actions = run(&mut client, vec![
        Event::Written { write: 2, error: None },
        Event::Stdout { bytes: first.to_vec() },
        Event::Stdout { bytes: second.to_vec() },
    ], b);
    assert!(actions.is_empty(), "a line without its end waits: {actions:?}");
    let actions = run(&mut client, vec![Event::Stdout { bytes: b"\n".to_vec() }], b);
    let [Action::Write { write: 3, bytes }] = actions.as_slice() else { panic!("{actions:?}") };
    assert_eq!(bytes, b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n");
    client
}

// The stdio server's output is read a line at a time: a line may arrive in pieces, or several in one piece with the start
// of the next, one that is not UTF-8 or not JSON is dropped, and the end of the output ends the last line.
#[test]
fn stdio_output_is_framed_by_line() {
    let b = budget();
    let mut client = stdio_until_initialized_write(&b);
    let actions = run(&mut client, vec![Event::Written { write: 3, error: None }], &b);
    assert!(matches!(actions.as_slice(), [Action::Settled { op: 1, outcome: Outcome::Returned(_) }]), "{actions:?}");
    let actions = run(&mut client, vec![Event::Start { op: 2, call: Call::ListTools }], &b);
    assert!(matches!(actions.as_slice(), [Action::Write { write: 4, .. }]), "{actions:?}");
    let mut output = b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/message\"}\n".to_vec();
    output.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":\"00000005-0000-4000-8000-000000000005\",\"result\":{\"tools\":[]}}");
    let actions = run(&mut client, vec![Event::Written { write: 4, error: None }, Event::Stdout { bytes: output }], &b);
    assert!(actions.is_empty(), "the tool list still waits for its line end: {actions:?}");
    let actions = run(&mut client, vec![Event::StdoutClosed], &b);
    assert!(matches!(actions.as_slice(), [Action::Settled { op: 2, outcome: Outcome::Returned(Value::Array(tools)) }] if tools.as_slice().is_empty()), "{actions:?}");
    assert!(client.pending().is_empty());
}

#[test]
fn stdio_initialized_write_failure_rejects_connect() {
    let b = budget();
    let mut client = stdio_until_initialized_write(&b);
    let actions = run(&mut client, vec![Event::Stdout { bytes: b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/message\"}\n".to_vec() }], &b);
    assert!(actions.is_empty(), "an unrelated notification cannot complete the handshake: {actions:?}");
    let actions = run(&mut client, vec![Event::Written { write: 3, error: Some(text("Error: EPIPE", &b)) }], &b);
    assert!(matches!(actions.as_slice(), [Action::Kill, Action::Settled { op: 1, outcome: Outcome::Threw(error) }]
        if error.equals_ascii(b"Error: Failed to initialize stdio MCP: Error: Failed to send stdio MCP notification")), "{actions:?}");
    assert!(client.pending().is_empty());
}

// What a request carries and what a user typed never reach `Debug` output.
#[test]
fn debug_output_hides_payloads() {
    let b = budget();
    let secret = "secret-7f3a";
    let mut client = Client::http(&text("https://mcp.synthetic.test/mcp", &b), numbered(), &b).unwrap();
    let mut shown = run(&mut client, vec![Event::Start { op: 1, call: Call::CallTool { name: text(secret, &b), arguments: Some(Value::Text(text(secret, &b))) } }], &b)
        .iter().map(|action| format!("{action:?}")).collect::<Vec<_>>();
    let events = [
        Event::Answer { prompt: 1, text: text(secret, &b) },
        Event::Failed { request: 1, error: text(secret, &b) },
        Event::Head { request: 1, status: 200, status_text: secret.into(), headers: vec![("x".into(), secret.into())] },
        Event::Chunk { request: 1, bytes: secret.as_bytes().to_vec() },
        Event::Refresh { load: 1, record: Some(Value::Text(text(secret, &b))) },
        Event::Written { write: 1, error: Some(text(secret, &b)) },
        Event::Start { op: 2, call: Call::CallTool { name: text(secret, &b), arguments: None } },
    ];
    shown.extend(events.iter().map(|event| format!("{event:?}")));
    let request = HttpRequestSpec {
        method: HttpMethod::Post, url: format!("https://mcp.synthetic.test/{secret}"), headers: vec![("Authorization".into(), secret.into())],
        body: secret.as_bytes().to_vec(), response: ResponseKind::Sse,
    };
    let actions = [
        Action::Send { request: 1, need: HttpNeed { request, transport: Transport::Native, max_response_bytes: u64::MAX, read_body: ReadBody::Always, idle_timeout_ms: Some(crate::exchange::FETCH_NATIVE_IDLE_TIMEOUT_MS) } },
        Action::OpenUrl { url: secret.into() },
        Action::Write { write: 1, bytes: secret.as_bytes().to_vec() },
        Action::Settled { op: 1, outcome: Outcome::Threw(text(secret, &b)) },
        Action::Settled { op: 1, outcome: Outcome::Returned(Value::Text(text(secret, &b))) },
        Action::StoreRefresh(RefreshRecord { client_id: Value::Undefined, client_secret: Value::Text(text(secret, &b)), refresh_token: Value::Undefined, token_url: Value::Undefined }),
    ];
    shown.extend(actions.iter().map(|action| format!("{action:?}")));
    for line in shown { assert!(!line.contains(secret), "{line}"); }
}
