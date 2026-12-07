//! Replays the built-in tool oracle (`benchmarks/rust-core-oracles/services-tools.oracle.test.ts`): each case runs one
//! method of `internal:dice` on a fresh server whose `Math.random` is the case's tape, against what TypeScript resolved
//! with (as `JSON.stringify` wrote it) or threw, and the number of values it drew. A `route` case looks the name up as
//! `mcp.ts` does over one selected entry. A thrown message the case marks as engine text matches up to the error name.
//! A googlesearch or graphmem case runs its ops in order on one server, against the prompts, requests, stored values,
//! embeddings and chat variable writes TypeScript made and what each op resolved with.

use super::{not_found, Builtin, Call, Outcome, Run, Server};
use crate::exchange::{EmbedInput, EmbedPurpose, HttpResponse, Machine, Need, Reply, ServiceError, Setting, Step, Transport};
use crate::js::{lossy, units};
use risunest_ir::provider::HttpMethod;
use risunest_ir::rng::{Rng, Tape};
use risunest_ir::{json, Budget, Error, Limits, OwnedVec, Text, Value};
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const DICE: (&[u8], &[u8]) = (
    include_bytes!("../../../../../tests/fixtures/rust-core/services/tools/dice.cases.json"),
    include_bytes!("../../../../../tests/fixtures/rust-core/services/tools/dice.expected.json"),
);

fn limited(max_text_units: usize, max_work: usize) -> Budget {
    Budget::new(Limits { max_owned_bytes: 1 << 30, max_json_bytes: 1 << 28, max_text_units, max_values: 1 << 26, max_depth: 100, max_work },
        Arc::new(AtomicBool::new(false))).unwrap()
}

fn budget() -> Budget { limited(1 << 28, 1 << 40) }

fn parse(bytes: &[u8], b: &Budget) -> Value {
    assert!(!bytes.contains(&13), "fixtures use LF");
    json::parse_json(std::str::from_utf8(bytes).unwrap(), b).unwrap()
}

fn get<'a>(value: &'a Value, key: &str, b: &Budget) -> Option<&'a Value> { value.get(key.as_bytes(), b).unwrap() }
fn need<'a>(value: &'a Value, key: &str, b: &Budget) -> &'a Value { get(value, key, b).unwrap_or_else(|| panic!("missing `{key}`")) }
fn list(value: &Value) -> &[Value] { value.array().expect("an array") }
fn string(value: &Value) -> String { match value { Value::Text(text) => lossy(&units(text)), other => panic!("not a string: {other:?}") } }
fn number(value: &Value) -> f64 { match value { Value::Number(number) => *number, other => panic!("not a number: {other:?}") } }
fn text(value: &Value, b: &Budget) -> Text { match value { Value::Text(text) => text.copy(b).unwrap(), other => panic!("not a string: {other:?}") } }
fn copy(value: &Value, b: &Budget) -> Value { risunest_ir::chat::copy_value(value, 0, b).unwrap() }
fn encoded(value: &Value, b: &Budget) -> String { lossy(&units(&json::stringify(value, b).unwrap().expect("a JSON value"))) }

/// The error name of `String(error)`, the part before the first colon.
fn error_name(message: &str) -> &str { &message[..message.find(':').unwrap_or(message.len())] }

/// The case's tape, shared so the test can read how much of it the server drew.
struct Shared(Arc<Mutex<Tape>>);

impl Rng for Shared {
    fn random(&mut self) -> Result<f64, Error> { self.0.lock().unwrap().random() }
}

fn run(server: &mut Server, call: Call, b: &Budget) -> Outcome {
    match Run::new(call).start(server, b) {
        Ok(Step::Done(outcome)) => outcome,
        Ok(Step::Need(need)) => panic!("unexpected need {need:?}"),
        Err(error) => panic!("the run ended with {error:?}"),
    }
}

/// `callTool` of `mcp.ts` over one selected entry: the entry when its list has the name, else no entry.
fn route(server: &mut Server, name: Text, arguments: Option<Value>, b: &Budget) -> Outcome {
    let Outcome::Returned(tools) = run(server, Call::ListTools, b) else { panic!("the list threw") };
    let listed = list(&tools).iter().any(|tool| matches!(get(tool, "name", b), Some(Value::Text(listed)) if listed.equals(&name)));
    if listed { run(server, Call::CallTool { name, arguments }, b) } else { Outcome::Returned(not_found(&name, b).unwrap()) }
}

#[test]
fn oracle_dice() {
    let b = budget();
    let fixture = parse(DICE.0, &b);
    let expected = parse(DICE.1, &b);
    let digest: String = Sha256::digest(DICE.0).iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(string(need(&expected, "fixtureSha256", &b)), digest, "the expectations were generated from other fixtures");
    let entries = list(need(&fixture, "cases", &b));
    let results = list(need(&expected, "cases", &b));
    assert_eq!((entries.len(), results.len()), (68, 68), "dice case count");
    for (entry, result) in entries.iter().zip(results) {
        let id = string(need(entry, "id", &b));
        assert_eq!(string(need(result, "id", &b)), id);
        let result = need(result, "result", &b);
        let values: Vec<f64> = get(entry, "tape", &b).map_or_else(Vec::new, |tape| list(tape).iter().map(number).collect());
        let tape = Arc::new(Mutex::new(Tape::new(values)));
        let mut server = Server::new(Builtin::from_url(&Text::from_str("internal:dice", &b).unwrap()).unwrap(), Box::new(Shared(tape.clone())));
        let name = || text(need(entry, "name", &b), &b);
        let arguments = || get(entry, "args", &b).map(|args| copy(args, &b));
        let outcome = match string(need(entry, "op", &b)).as_str() {
            "connect" => run(&mut server, Call::Connect, &b),
            "serverInfo" => Outcome::Returned(server.server_info(&b).unwrap()),
            "listTools" => run(&mut server, Call::ListTools, &b),
            "close" => run(&mut server, Call::Close, &b),
            "callTool" => run(&mut server, Call::CallTool { name: name(), arguments: arguments() }, &b),
            "route" => route(&mut server, name(), arguments(), &b),
            other => panic!("{id}: op {other}"),
        };
        match (outcome, get(result, "returned", &b), get(result, "thrown", &b)) {
            (Outcome::Returned(Value::Undefined), None, None) => assert!(get(result, "undefined", &b).is_some(), "{id}: undefined"),
            (Outcome::Returned(value), Some(returned), None) => assert_eq!(encoded(&value, &b), string(returned), "{id}: returned"),
            (Outcome::Threw(message), None, Some(thrown)) => {
                let (message, thrown) = (lossy(&units(&message)), string(thrown));
                if get(entry, "engine", &b).is_some() { assert_eq!(error_name(&message), error_name(&thrown), "{id}: {message}") }
                else { assert_eq!(message, thrown, "{id}: thrown") }
            }
            (outcome, _, _) => panic!("{id}: {outcome:?} where TypeScript gave {}", encoded(result, &b)),
        }
        assert_eq!(tape.lock().unwrap().consumed() as f64, number(need(result, "draws", &b)), "{id}: draws");
    }
}

struct Counting(Arc<AtomicUsize>);

impl Rng for Counting {
    fn random(&mut self) -> Result<f64, Error> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Ok(0.5)
    }
}

fn rolls(notation: &str, b: &Budget) -> Call {
    let arguments = json::parse_json(&format!(r#"{{"notation":"{notation}"}}"#), b).unwrap();
    Call::CallTool { name: Text::from_str("rollDice", b).unwrap(), arguments: Some(arguments) }
}

// TypeScript keeps every roll until the call ends and has no bound: a large count runs until the engine's array or
// string limits or the page's memory end it, and a count that reads as Infinity never ends. A run writes each roll
// into the details as it draws it, so it ends at the budget and stops drawing there.
#[test]
fn a_large_count_stops_drawing_at_the_budget() {
    let draws = Arc::new(AtomicUsize::new(0));
    let mut server = Server::new(Builtin::Dice, Box::new(Counting(draws.clone())));
    let ended = Run::new(rolls("10000d6", &budget())).start(&mut server, &limited(4096, 1 << 40));
    assert_eq!(ended.err(), Some(ServiceError::Limit(Error::Limit("text-units"))));
    let drawn = draws.load(Ordering::Relaxed);
    assert!(drawn < 2000, "{drawn} draws before the text limit");
    let infinite = format!("{}d6", "9".repeat(310));
    let ended = Run::new(rolls(&infinite, &budget())).start(&mut server, &limited(1 << 28, 1 << 20));
    assert_eq!(ended.err(), Some(ServiceError::Limit(Error::Limit("work"))));
}

// The owner runs each call once: a run that already ended is not started again, and nothing it asks for is pending.
#[test]
fn a_run_ends_at_its_first_step() {
    let b = budget();
    let mut server = Server::new(Builtin::Dice, Box::new(Tape::new(Vec::new())));
    let mut run = Run::new(Call::ListTools);
    assert!(matches!(run.start(&mut server, &b), Ok(Step::Done(Outcome::Returned(_)))));
    assert_eq!(run.start(&mut server, &b).err(), Some(ServiceError::Protocol("tools-step-order")));
    assert_eq!(Run::new(Call::Connect).resume(&mut server, Reply::Waited, &b).err(), Some(ServiceError::Protocol("tools-step-order")));
}

// The googlesearch and graphmem sets run each case's ops in order on one server. The host's part is played from the
// case: the stored settings, the prompt answers and the responses for googlesearch; the chat variable and the
// embedding outcomes TypeScript recorded for graphmem. Each set reports every failing case before it fails.

const GOOGLE: (&[u8], &[u8]) = (
    include_bytes!("../../../../../tests/fixtures/rust-core/services/tools/googlesearch.cases.json"),
    include_bytes!("../../../../../tests/fixtures/rust-core/services/tools/googlesearch.expected.json"),
);

type Checked = Result<(), String>;

macro_rules! ensure {
    ($condition:expr, $($message:tt)+) => { if !$condition { return Err(format!($($message)+)); } };
}

/// The cases and their results, after checking the digest, the count and the ids.
fn load(files: (&[u8], &[u8]), count: usize, b: &Budget) -> (Value, Value) {
    let (fixture, expected) = (parse(files.0, b), parse(files.1, b));
    let digest: String = Sha256::digest(files.0).iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(string(need(&expected, "fixtureSha256", b)), digest, "the expectations were generated from other fixtures");
    let (entries, results) = (list(need(&fixture, "cases", b)), list(need(&expected, "cases", b)));
    assert_eq!((entries.len(), results.len()), (count, count), "case count");
    for (entry, result) in entries.iter().zip(results) { assert_eq!(string(need(entry, "id", b)), string(need(result, "id", b))); }
    (fixture, expected)
}

/// Runs every case and fails with the list of the cases that did not match.
fn replay_set(fixture: &Value, expected: &Value, b: &Budget, case: impl Fn(&Value, &Value) -> Checked) {
    let failures: Vec<String> = list(need(fixture, "cases", b)).iter().zip(list(need(expected, "cases", b)))
        .filter_map(|(entry, result)| case(entry, need(result, "result", b)).err().map(|error| format!("{}: {error}", string(need(entry, "id", b)))))
        .collect();
    assert!(failures.is_empty(), "{} cases failed:\n{}", failures.len(), failures.join("\n"));
}

fn op_call(op: &Value, b: &Budget) -> Call {
    match string(need(op, "op", b)).as_str() {
        "connect" => Call::Connect,
        "listTools" => Call::ListTools,
        "close" => Call::Close,
        "callTool" => Call::CallTool { name: text(need(op, "name", b), b), arguments: get(op, "args", b).map(|args| copy(args, b)) },
        other => panic!("op {other}"),
    }
}

/// Runs one op to its outcome, answering each need with `host`.
fn drive(server: &mut Server, op: &Value, b: &Budget, mut host: impl FnMut(Need) -> Result<Reply, String>) -> Result<Outcome, String> {
    if string(need(op, "op", b)) == "serverInfo" { return Ok(Outcome::Returned(server.server_info(b).map_err(|error| format!("{error:?}"))?)); }
    let mut run = Run::new(op_call(op, b));
    let mut step = run.start(server, b);
    loop {
        match step {
            Ok(Step::Done(outcome)) => return Ok(outcome),
            Ok(Step::Need(need)) => step = run.resume(server, host(need)?, b),
            Err(error) => return Err(format!("the run ended with {error:?}")),
        }
    }
}

/// The outcome against TypeScript's; text the op marks as engine text matches up to its prefix.
fn compare_outcome(outcome: Outcome, op: &Value, expected: &Value, b: &Budget) -> Checked {
    let encoded_outcome = match &outcome {
        Outcome::Returned(Value::Undefined) => r#"{"undefined":true}"#.to_owned(),
        Outcome::Returned(value) => format!(r#"{{"returned":{}}}"#, encoded(&Value::Text(json::stringify(value, b).unwrap().unwrap()), b)),
        Outcome::Threw(message) => format!(r#"{{"thrown":{}}}"#, encoded(&Value::Text(message.copy(b).unwrap()), b)),
    };
    let Some(prefix) = get(op, "engine", b).map(string) else {
        ensure!(encoded_outcome == encoded(expected, b), "{encoded_outcome} where TypeScript gave {}", encoded(expected, b));
        return Ok(());
    };
    let content_text = |returned: &str| -> Option<String> {
        let parts = parse(returned.as_bytes(), b);
        let [part] = list(&parts) else { return None };
        get(part, "text", b).map(string)
    };
    let ours = match &outcome { Outcome::Returned(value) => content_text(&encoded(value, b)), _ => None };
    let theirs = get(expected, "returned", b).and_then(|returned| content_text(&string(returned)));
    ensure!(theirs.as_deref().is_some_and(|text| text.starts_with(&prefix)), "TypeScript gave {}", encoded(expected, b));
    ensure!(ours.as_deref().is_some_and(|text| text.starts_with(&prefix) && text.len() > prefix.len()), "{encoded_outcome} is no engine text after {prefix:?}");
    Ok(())
}

/// A scripted response or transport failure, as the host answers a request: `String(error)` of the `TypeError` or of
/// the rejected string.
fn http_reply(reply: &Value, b: &Budget) -> Reply {
    if let Some(message) = get(reply, "throws", b).map(string) {
        let error = if message.is_empty() { "TypeError".to_owned() } else { format!("TypeError: {message}") };
        return Reply::Failed { error: Text::from_str(&error, b).unwrap() };
    }
    if let Some(rejected) = get(reply, "rejects", b) { return Reply::Failed { error: text(rejected, b) }; }
    let body = if let Some(bytes) = get(reply, "bytes", b) { list(bytes).iter().map(|byte| number(byte) as u8).collect() }
        else if let Some(body) = get(reply, "text", b) { string(body).into_bytes() }
        else { encoded(get(reply, "json", b).unwrap_or(&Value::Null), b).into_bytes() };
    let status = get(reply, "status", b).map_or(200.0, number) as u16;
    Reply::Http(HttpResponse { status, headers: Vec::new(), body })
}

fn setting_index(setting: Setting) -> usize {
    match setting {
        Setting::GoogleSearchApiKey => 0,
        Setting::GoogleSearchEngineId => 1,
    }
}

fn google_case(entry: &Value, result: &Value, b: &Budget) -> Checked {
    let mut server = Server::new(Builtin::GoogleSearch, Box::new(Tape::new(Vec::new())));
    let db = get(entry, "db", b);
    let mut stored: [Option<Value>; 2] = [Setting::GoogleSearchApiKey, Setting::GoogleSearchEngineId]
        .map(|setting| db.and_then(|db| get(db, setting.key(), b)).map(|value| copy(value, b)));
    let mut replies = get(entry, "replies", b).map_or(&[][..], list).iter();
    let ops = list(need(entry, "ops", b));
    let results = list(need(result, "ops", b));
    ensure!(ops.len() == results.len(), "{} ops, {} results", ops.len(), results.len());
    for (index, (op, expected)) in ops.iter().zip(results).enumerate() {
        let mut events = list(need(expected, "events", b)).iter();
        let outcome = drive(&mut server, op, b, |asked| {
            match asked {
                Need::ReadSetting(setting) => Ok(Reply::Setting(stored[setting_index(setting)].as_ref().map_or(Value::Undefined, |value| copy(value, b)))),
                Need::WriteSetting { setting, value } => {
                    stored[setting_index(setting)] = Some(Value::Text(value));
                    Ok(Reply::Written)
                }
                Need::Prompt { message } => {
                    let event = events.next().and_then(|event| get(event, "prompt", b).map(|prompt| (prompt, need(event, "answer", b))));
                    let Some((prompt, answer)) = event else { return Err(format!("op {index}: a prompt TypeScript did not show: {message}")) };
                    ensure!(string(prompt) == message, "op {index}: prompt {message:?} where TypeScript showed {}", string(prompt));
                    Ok(Reply::Answer(text(answer, b)))
                }
                Need::Http(http) => {
                    let request = events.next().and_then(|event| get(event, "request", b));
                    let Some(request) = request else { return Err(format!("op {index}: a request TypeScript did not send: {}", http.request.url)) };
                    let headers: Vec<String> = list(need(request, "headers", b)).iter().map(|pair| { let pair = list(pair); format!("{}: {}", string(&pair[0]), string(&pair[1])) }).collect();
                    let ours: Vec<String> = http.request.headers.iter().map(|(name, value)| format!("{name}: {value}")).collect();
                    ensure!(http.request.method == HttpMethod::Get && string(need(request, "method", b)) == "GET", "op {index}: method");
                    ensure!(http.request.url == string(need(request, "url", b)), "op {index}: url {} where TypeScript sent {}", http.request.url, string(need(request, "url", b)));
                    ensure!(ours == headers, "op {index}: headers {ours:?} where TypeScript sent {headers:?}");
                    ensure!(http.transport == Transport::Native && http.request.body.is_empty(), "op {index}: transport or body");
                    let reply = replies.next().ok_or_else(|| format!("op {index}: no scripted reply"))?;
                    Ok(http_reply(reply, b))
                }
                other => Err(format!("op {index}: unexpected need {other:?}")),
            }
        })?;
        ensure!(events.next().is_none(), "op {index}: TypeScript showed or sent more");
        compare_outcome(outcome, op, need(expected, "outcome", b), b).map_err(|error| format!("op {index}: {error}"))?;
        let ours: Vec<String> = stored.iter().map(|value| value.as_ref().map_or_else(|| "null".to_owned(), |value| encoded(value, b))).collect();
        let theirs: Vec<String> = list(need(expected, "stored", b)).iter().map(|value| encoded(value, b)).collect();
        ensure!(ours == theirs, "op {index}: stored {ours:?} where TypeScript stored {theirs:?}");
    }
    ensure!(replies.next().is_none(), "scripted replies were left");
    Ok(())
}

const GOOGLE_CASES: usize = 107;

#[test]
fn oracle_googlesearch() {
    let b = budget();
    let (fixture, expected) = load(GOOGLE, GOOGLE_CASES, &b);
    replay_set(&fixture, &expected, &b, |entry, result| google_case(entry, result, &b));
}

/// Plays the host's part of one connect: no stored settings, `answer` at both prompts.
fn prompted_connect(server: &mut Server, answer: &str, b: &Budget) {
    let mut run = Run::new(Call::Connect);
    let mut step = run.start(server, b).unwrap();
    while let Step::Need(asked) = step {
        let reply = match asked {
            Need::ReadSetting(_) => Reply::Setting(Value::Undefined),
            Need::Prompt { .. } => Reply::Answer(Text::from_str(answer, b).unwrap()),
            Need::WriteSetting { .. } => Reply::Written,
            other => panic!("{other:?}"),
        };
        step = run.resume(server, reply, b).unwrap();
    }
}

// The credentials a handshake keeps are charged to the budget until the server is closed.
#[test]
fn kept_credentials_are_charged() {
    let b = budget();
    let base = b.owned_bytes();
    let mut server = Server::new(Builtin::GoogleSearch, Box::new(Tape::new(Vec::new())));
    prompted_connect(&mut server, &"k".repeat(100_000), &b);
    let held = b.owned_bytes().saturating_sub(base);
    assert!(held >= 200_000, "{held} bytes held for two credentials of 100,000 bytes");
    assert!(matches!(Run::new(Call::Close).start(&mut server, &b), Ok(Step::Done(Outcome::Returned(Value::Undefined)))));
    let left = b.owned_bytes().saturating_sub(base);
    assert!(left < 1_000, "{left} bytes held after the close");
}

const GRAPH: (&[u8], &[u8]) = (
    include_bytes!("../../../../../tests/fixtures/rust-core/services/tools/graphmem.cases.json"),
    include_bytes!("../../../../../tests/fixtures/rust-core/services/tools/graphmem.expected.json"),
);

const GRAPH_CASES: usize = 93;

fn purpose_name(purpose: EmbedPurpose) -> &'static str {
    match purpose {
        EmbedPurpose::Document => "document",
        EmbedPurpose::Query => "query",
    }
}

/// The input of an embedding the run asked for, as JSON.
fn sent_input(input: &EmbedInput, b: &Budget) -> String {
    let value = match input {
        EmbedInput::One(text) => Value::Text(text.copy(b).unwrap()),
        EmbedInput::Batch(texts) => {
            let mut items = OwnedVec::new(b).unwrap();
            for text in texts { items.push(Value::Text(text.copy(b).unwrap())).unwrap(); }
            Value::Array(items)
        }
    };
    encoded(&value, b)
}

/// The input TypeScript passed to `getEmbeds`, as JSON. In a case marked `converts` it holds values that are not
/// strings, which the run sends as text the way a stored value reads (empty for null, an array or an object).
fn expected_input(purpose: &str, input: &Value, converts: bool, b: &Budget) -> String {
    if !converts { return encoded(input, b); }
    let text = |value: &Value| Value::Text(value.stored_text(b).unwrap().unwrap_or_else(|| Text::from_str("", b).unwrap()));
    let value = if purpose == "document" {
        let mut items = OwnedVec::new(b).unwrap();
        for item in list(input) { items.push(text(item)).unwrap(); }
        Value::Array(items)
    } else {
        text(input)
    };
    encoded(&value, b)
}

/// `count` vectors, as the harness's embeddings hold them.
fn vectors(count: usize) -> Vec<Vec<f64>> { (0..count).map(|index| vec![0.25, -0.5, index as f64 / 8.0]).collect() }

fn graph_case(entry: &Value, result: &Value, b: &Budget) -> Checked {
    let mut server = Server::new(Builtin::GraphMem, Box::new(Tape::new(Vec::new())));
    let converts = get(entry, "converts", b).is_some_and(Value::truthy);
    let ops = list(need(entry, "ops", b));
    let results = list(need(result, "ops", b));
    ensure!(ops.len() == results.len(), "{} ops, {} results", ops.len(), results.len());
    // What `getChatVar` gives: TypeScript's reading before the first op, then what the run wrote.
    let mut variable: Option<Vec<u16>> = None;
    for (index, (op, expected)) in ops.iter().zip(results).enumerate() {
        let read = units(&text(need(expected, "read", b), b));
        if let Some(current) = &variable { ensure!(*current == read, "op {index}: the variable reads {} where the run left {}", lossy(&read), lossy(current)); }
        variable = Some(read);
        let mut embeds = list(need(expected, "embeds", b)).iter();
        let mut written: Option<Vec<u16>> = None;
        let outcome = drive(&mut server, op, b, |asked| match asked {
            Need::ReadChatVariable { key } => {
                ensure!(key == "graphmem_graph", "op {index}: read of {key}");
                Ok(Reply::ChatVariable(Text::from_units(variable.as_deref().unwrap_or_default(), b).unwrap()))
            }
            Need::WriteChatVariable { key, value } => {
                ensure!(key == "graphmem_graph" && written.is_none(), "op {index}: write of {key}");
                variable = Some(units(&value));
                written = Some(units(&value));
                Ok(Reply::Written)
            }
            Need::Embed { purpose, input } => {
                let embed = embeds.next().ok_or_else(|| format!("op {index}: an embedding TypeScript did not ask for"))?;
                let purpose = purpose_name(purpose);
                ensure!(string(need(embed, "purpose", b)) == purpose, "op {index}: a {purpose} embedding where TypeScript asked for {}", string(need(embed, "purpose", b)));
                let (ours, theirs) = (sent_input(&input, b), expected_input(purpose, need(embed, "input", b), converts, b));
                ensure!(ours == theirs, "op {index}: embedding input {ours} where TypeScript passed {theirs}");
                let ended = need(embed, "outcome", b);
                Ok(match (get(ended, "vectors", b), get(ended, "error", b)) {
                    (Some(count), _) => Reply::Embedded(vectors(number(count) as usize)),
                    (None, Some(message)) => Reply::EmbedFailed(Some(text(message, b))),
                    (None, None) => Reply::EmbedFailed(None),
                })
            }
            other => Err(format!("op {index}: unexpected need {other:?}")),
        })?;
        ensure!(embeds.next().is_none(), "op {index}: TypeScript asked for more embeddings");
        let theirs = match need(expected, "written", b) { Value::Null => None, value => Some(units(&text(value, b))) };
        ensure!(written == theirs, "op {index}: wrote {:?} where TypeScript wrote {:?}", written.as_deref().map(lossy), theirs.as_deref().map(lossy));
        compare_outcome(outcome, op, need(expected, "outcome", b), b).map_err(|error| format!("op {index}: {error}"))?;
    }
    Ok(())
}

#[test]
fn oracle_graphmem() {
    let b = budget();
    let (fixture, expected) = load(GRAPH, GRAPH_CASES, &b);
    replay_set(&fixture, &expected, &b, |entry, result| graph_case(entry, result, &b));
}

fn read_memory(arguments: &str, b: &Budget) -> Run {
    Run::new(Call::CallTool { name: Text::from_str("readMemory", b).unwrap(), arguments: Some(json::parse_json(arguments, b).unwrap()) })
}

// A read keeps the parsed entries while its batches are out, charged to the budget until the run is dropped.
#[test]
fn kept_entries_are_charged() {
    let b = budget();
    let base = b.owned_bytes();
    let graph: Vec<String> = (0..120).map(|index| format!(r#"{{"name":"{index}{}"}}"#, "n".repeat(1_000))).collect();
    let graph = Text::from_str(&format!("[{}]", graph.join(",")), &b).unwrap();
    let mut server = Server::new(Builtin::GraphMem, Box::new(Tape::new(Vec::new())));
    let mut run = read_memory(r#"{"query":["a"]}"#, &b);
    assert!(matches!(run.start(&mut server, &b), Ok(Step::Need(Need::ReadChatVariable { .. }))));
    let step = run.resume(&mut server, Reply::ChatVariable(graph), &b);
    assert!(matches!(&step, Ok(Step::Need(Need::Embed { input: EmbedInput::Batch(names), .. })) if names.len() == 50));
    drop(step);
    let held = b.owned_bytes().saturating_sub(base);
    assert!(held >= 120_000, "{held} bytes held for 120 names of 1,000 bytes");
    drop(run);
    let left = b.owned_bytes().saturating_sub(base);
    assert!(left < 1_000, "{left} bytes held after the run");
}

// The loop over the query terms charges work where it sends nothing, so a long query with `search_depth` 0 ends at
// the work limit. A depth TypeScript loops through without end (each depth after the first has nothing to search for)
// ends after one embedding per term.
#[test]
fn query_term_loops_charge_work() {
    let b = budget();
    let terms = vec![r#""t""#; 200_000].join(",");
    let mut server = Server::new(Builtin::GraphMem, Box::new(Tape::new(Vec::new())));
    let mut run = read_memory(&format!(r#"{{"query":[{terms}],"search_depth":0}}"#), &b);
    assert!(matches!(run.start(&mut server, &b), Ok(Step::Need(Need::ReadChatVariable { .. }))));
    let entries = || Reply::ChatVariable(Text::from_str(r#"[{"name":"a"}]"#, &b).unwrap());
    assert!(matches!(run.resume(&mut server, entries(), &b), Ok(Step::Need(Need::Embed { .. }))));
    let ended = run.resume(&mut server, Reply::Embedded(vectors(1)), &limited(1 << 28, 100_000));
    assert_eq!(ended.err(), Some(ServiceError::Limit(Error::Limit("work"))));

    let mut run = read_memory(r#"{"query":["a","b"],"search_depth":1e300}"#, &b);
    assert!(matches!(run.start(&mut server, &b), Ok(Step::Need(Need::ReadChatVariable { .. }))));
    let mut step = run.resume(&mut server, entries(), &b).unwrap();
    let mut queries = 0;
    while let Step::Need(Need::Embed { purpose, .. }) = step {
        queries += usize::from(purpose == EmbedPurpose::Query);
        step = run.resume(&mut server, Reply::Embedded(vectors(1)), &b).unwrap();
    }
    assert!(matches!(step, Step::Done(Outcome::Returned(_))));
    assert_eq!(queries, 2);
}
