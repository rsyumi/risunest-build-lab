//! Replays the built-in tool oracle (`benchmarks/rust-core-oracles/services-tools.oracle.test.ts`): each case runs one
//! method of `internal:dice` on a fresh server whose `Math.random` is the case's tape, against what TypeScript resolved
//! with (as `JSON.stringify` wrote it) or threw, and the number of values it drew. A `route` case looks the name up as
//! `mcp.ts` does over one selected entry. A thrown message the case marks as engine text matches up to the error name.

use super::{not_found, Builtin, Call, Outcome, Run, Server};
use crate::exchange::{Machine, Reply, ServiceError, Step};
use crate::js::{lossy, units};
use risunest_ir::rng::{Rng, Tape};
use risunest_ir::{json, Budget, Error, Limits, Text, Value};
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
