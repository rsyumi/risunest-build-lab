//! Replays the image oracle (`benchmarks/rust-core-oracles/services-image.oracle.test.ts`): each case on a fresh session
//! with the settings TypeScript read, answered from the case's reply tape, against the requests, result, alerts and
//! emotion TypeScript recorded. A message the cases mark as ending in engine text matches up to the error name.

use super::{Alert, Call, Generated, Generation, Outcome, Returned, Session, Settings};
use crate::exchange::{HttpNeed, HttpResponse, Machine, Need, Reply, ServiceError, Step, Transport};
use crate::js::{lossy, units, utf16, Units};
use risunest_ir::clock::Fixed;
use risunest_ir::provider::{HttpMethod, ResponseKind};
use risunest_ir::rng::Tape;
use risunest_ir::{json, Budget, Limits, Text, Value};
use sha2::{Digest, Sha256};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

mod polling;

macro_rules! set {
    ($name:literal) => {
        (
            include_bytes!(concat!("../../../../../tests/fixtures/rust-core/services/image/", $name, ".cases.json")),
            include_bytes!(concat!("../../../../../tests/fixtures/rust-core/services/image/", $name, ".expected.json")),
        )
    };
}

const WEBUI: (&[u8], &[u8]) = set!("webui");
const DALLE: (&[u8], &[u8]) = set!("dalle");
const STABILITY: (&[u8], &[u8]) = set!("stability");
const FAL: (&[u8], &[u8]) = set!("fal");
const IMAGEN: (&[u8], &[u8]) = set!("imagen");
const OPENAI_COMPAT: (&[u8], &[u8]) = set!("openai-compat");
const SELECTION: (&[u8], &[u8]) = set!("selection");

fn budget() -> Budget {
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
fn string(value: &Value) -> Units { match value { Value::Text(text) => units(text), other => panic!("not a string: {other:?}") } }
fn text(value: &Value, b: &Budget) -> Text { match value { Value::Text(text) => text.copy(b).unwrap(), other => panic!("not a string: {other:?}") } }
fn number(value: &Value) -> f64 { match value { Value::Number(number) => *number, other => panic!("not a number: {other:?}") } }

fn session(fixture: &Value, b: &Budget) -> Session {
    let tape = list(need(fixture, "boundaryTape", b)).iter().map(number).collect();
    Session::new(Box::new(Fixed(number(need(fixture, "now", b)))), Box::new(Tape::new(tape)))
}

/// The case's call without `options`, on the case's `character`: its stored image is empty without one and `undefined`
/// for one without an `image`.
fn call_of(entry: &Value, b: &Budget) -> Call {
    let call = need(entry, "call", b);
    let character_image = match get(entry, "character", b) {
        None => Some(Text::from_str("", b).unwrap()),
        Some(character) => get(character, "image", b).map(|image| text(image, b)),
    };
    let returned = text(need(call, "returnSdData", b), b);
    Call { prompt: text(need(call, "prompt", b), b), negative: text(need(call, "neg", b), b), return_sd_data: returned, orientation: None, character_image }
}

fn decode_base64(source: &[u16]) -> Vec<u8> {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let digits: Vec<u32> = source.iter().filter(|&&unit| unit != u16::from(b'='))
        .map(|&unit| ALPHABET.iter().position(|&digit| u16::from(digit) == unit).expect("a base64 digit") as u32).collect();
    let mut bytes = Vec::new();
    for chunk in digits.chunks(4) {
        let value = chunk.iter().enumerate().fold(0u32, |value, (index, digit)| value | digit << (18 - 6 * index));
        bytes.extend(value.to_be_bytes()[1..chunk.len()].iter().copied());
    }
    bytes
}

fn reply(entry: &Value, b: &Budget) -> Reply {
    // The native plugin rejects with its error's text, a string.
    if let Some(message) = get(entry, "rejects", b) { return Reply::Failed { error: text(message, b) }; }
    if let Some(message) = get(entry, "throws", b) {
        let mut error = utf16("TypeError: ");
        error.extend(string(message));
        return Reply::Failed { error: Text::from_units(&error, b).unwrap() };
    }
    let status = get(entry, "status", b).map_or(200, |status| number(status) as u16);
    let headers = get(entry, "headers", b).map_or_else(Vec::new, |headers| headers.object().expect("an object").iter()
        .map(|(name, value)| (lossy(&units(name)), lossy(&string(value)))).collect());
    let body = if let Some(encoded) = get(entry, "base64", b) {
        decode_base64(&string(encoded))
    } else if let Some(body) = get(entry, "text", b) {
        lossy(&string(body)).into_bytes()
    } else {
        let value = get(entry, "json", b).unwrap_or(&Value::Null);
        lossy(&units(&json::stringify(value, b).unwrap().unwrap())).into_bytes()
    };
    Reply::Http(HttpResponse { status, headers, body })
}

/// The error name of `String(error)`, the part before the first colon.
fn error_name(message: &[u16]) -> &[u16] { &message[..message.iter().position(|&unit| unit == u16::from(b':')).unwrap_or(message.len())] }

fn same_message(id: &str, expected: &[u16], actual: &[u16], engine: Option<&[u16]>) {
    match engine {
        None => assert_eq!(lossy(actual), lossy(expected), "{id}: message"),
        Some(prefix) => {
            assert!(expected.starts_with(prefix) && actual.starts_with(prefix), "{id}: {} and {} must start with {}", lossy(expected), lossy(actual), lossy(prefix));
            assert_eq!(lossy(error_name(&actual[prefix.len()..])), lossy(error_name(&expected[prefix.len()..])), "{id}: engine error {}", lossy(actual));
        }
    }
}

fn check_requests(id: &str, requests: &[HttpNeed], sent: &[Value], b: &Budget) {
    assert_eq!(requests.len(), sent.len(), "{id}: request count");
    for (index, (actual, wanted)) in requests.iter().zip(sent).enumerate() {
        let transport = match lossy(&string(need(wanted, "transport", b))).as_str() { "webview" => Transport::WebView, "native" => Transport::Native, other => panic!("{other}") };
        assert_eq!(actual.transport, transport, "{id}: request {index} transport");
        let method = match lossy(&string(need(wanted, "method", b))).as_str() { "POST" => HttpMethod::Post, "GET" => HttpMethod::Get, other => panic!("{other}") };
        assert_eq!(actual.request.method, method, "{id}: request {index} method");
        assert_eq!(actual.request.url, lossy(&string(need(wanted, "url", b))), "{id}: request {index} url");
        assert_eq!(actual.max_response_bytes, 128 << 20, "{id}: request {index} response bound");
        assert_eq!(actual.request.response, ResponseKind::Buffered, "{id}: request {index} response kind");
        let headers: Vec<(String, String)> = list(need(wanted, "headers", b)).iter()
            .map(|pair| (lossy(&string(&list(pair)[0])), lossy(&string(&list(pair)[1])))).collect();
        assert_eq!(actual.request.headers, headers, "{id}: request {index} headers");
        let body = match need(wanted, "body", b) { Value::Null => Vec::new(), body => lossy(&string(body)).into_bytes() };
        assert_eq!(String::from_utf8_lossy(&actual.request.body), String::from_utf8_lossy(&body), "{id}: request {index} body");
        assert_eq!(actual.request.body, body, "{id}: request {index} body bytes");
    }
}

fn check_result(id: &str, entry: &Value, expected: &Value, generated: Generated, b: &Budget) {
    let engine = get(entry, "engine", b).map(string);
    let alerts = list(need(expected, "alerts", b));
    let wanted = need(expected, "outcome", b);
    match generated.outcome {
        Outcome::Resolved(returned) => {
            let resolved = get(wanted, "resolved", b).unwrap_or_else(|| panic!("{id}: resolved where TS rejected"));
            match (returned, resolved) {
                (Returned::False, Value::Bool(false)) => {}
                (Returned::Text(value), Value::Text(_)) => assert_eq!(lossy(&units(&value)), lossy(&string(resolved)), "{id}: result"),
                (returned, resolved) => panic!("{id}: returned {returned:?} where TS returned {resolved:?}"),
            }
        }
        Outcome::Rejected(message) => {
            let rejected = get(wanted, "rejected", b).unwrap_or_else(|| panic!("{id}: rejected {} where TS resolved", lossy(&units(&message))));
            let engine = if alerts.is_empty() { engine.as_deref() } else { None };
            same_message(id, &string(rejected), &units(&message), engine);
        }
    }
    assert_eq!(generated.alerts.len(), alerts.len(), "{id}: alerted {:?} where TS alerted {alerts:?}", generated.alerts);
    // The engine text the cases mark is in the first alert.
    for (index, (alert, wanted)) in generated.alerts.into_iter().zip(alerts).enumerate() {
        let engine = if index == 0 { engine.as_deref() } else { None };
        match alert {
            Alert::Message(message) => {
                let wanted = get(wanted, "message", b).unwrap_or_else(|| panic!("{id}: alerted a message where TS alerted an error"));
                same_message(id, &string(wanted), &units(&message), engine);
            }
            Alert::Error(error) => {
                let wanted = get(wanted, "error", b).unwrap_or_else(|| panic!("{id}: alerted an error where TS alerted a message"));
                same_message(id, &string(wanted), &units(&error), engine);
            }
        }
    }
    match (generated.emotion, need(expected, "emotion", b)) {
        (None, Value::Null) => {}
        (Some(emotion), Value::Array(entries)) => {
            let entries = entries.as_slice();
            assert_eq!(entries.len(), 1, "{id}: emotion entries");
            let entry = list(&entries[0]);
            assert_eq!(entry.len(), 3, "{id}: emotion entry");
            assert_eq!(lossy(&units(&emotion.image)), lossy(&string(&entry[0])), "{id}: emotion name");
            assert_eq!(lossy(&units(&emotion.image)), lossy(&string(&entry[1])), "{id}: emotion image");
            assert_eq!(emotion.time, number(&entry[2]), "{id}: emotion time");
        }
        (emotion, wanted) => panic!("{id}: emotion {emotion:?} where TS set {wanted:?}"),
    }
}

fn replay((cases, expected): (&[u8], &[u8])) {
    let mut b = budget();
    let fixture = parse(cases, &b);
    let expected = parse(expected, &b);
    let digest: String = Sha256::digest(cases).iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(lossy(&string(need(&expected, "fixtureSha256", &b))), digest, "the expectations were generated from other fixtures");
    let entries = list(need(&fixture, "cases", &b));
    let results = list(need(&expected, "cases", &b));
    assert!(!entries.is_empty(), "the set has no cases");
    assert_eq!(entries.len(), results.len());
    for (entry, result) in entries.iter().zip(results) {
        let id = lossy(&string(need(entry, "id", &b)));
        assert_eq!(lossy(&string(need(result, "id", &b))), id);
        let result = need(result, "result", &b);
        let settings = Settings::from_database(need(result, "db", &b), &b).unwrap();
        let call = call_of(entry, &b);
        let mut session = session(&fixture, &b);
        let mut machine = Generation::new(settings, call, &b).unwrap_or_else(|error| panic!("{id}: {error:?}"));
        let mut replies = list(need(entry, "replies", &b)).iter();
        let mut requests = Vec::new();
        let mut step = machine.start(&mut session, &b).unwrap_or_else(|error| panic!("{id}: {error:?}"));
        let generated = loop {
            let answer = match step {
                Step::Need(Need::Http(need)) => {
                    requests.push(need);
                    reply(replies.next().unwrap_or_else(|| panic!("{id}: more requests than replies")), &b)
                }
                Step::Need(other) => panic!("{id}: unexpected need {other:?}"),
                Step::Done(generated) => break generated,
            };
            // The replay stands for the host, which starts a new interval before every resume.
            b.restart_interval().unwrap();
            step = machine.resume(&mut session, answer, &b).unwrap_or_else(|error| panic!("{id}: {error:?}"));
        };
        assert!(replies.next().is_none(), "{id}: replies left over");
        check_requests(&id, &requests, list(need(result, "requests", &b)), &b);
        check_result(&id, entry, result, generated, &b);
    }
}

#[test]
fn oracle_webui() { replay(WEBUI); }

#[test]
fn oracle_dalle() { replay(DALLE); }

#[test]
fn oracle_stability() { replay(STABILITY); }

#[test]
fn oracle_fal() { replay(FAL); }

#[test]
fn oracle_imagen() { replay(IMAGEN); }

#[test]
fn oracle_openai_compat() { replay(OPENAI_COMPAT); }

#[test]
fn oracle_selection() { replay(SELECTION); }

/// The base settings of the oracle with `changes` stored over them.
fn stored(changes: &[(&str, &str)], b: &Budget) -> Settings {
    let mut fixture = parse(WEBUI.0, b);
    let mut database = fixture.take(b"baseDb", b).unwrap().unwrap();
    for (key, value) in changes {
        database.define(Text::from_str(key, b).unwrap(), json::parse_json(value, b).unwrap(), b).unwrap();
    }
    Settings::from_database(&database, b).unwrap()
}

fn first_step(settings: Settings, b: &Budget) -> Result<Step<Generated>, ServiceError> {
    let call = Call { prompt: Text::from_str("a castle", b).unwrap(), negative: Text::from_str("", b).unwrap(), return_sd_data: Text::from_str("inlay", b).unwrap(), orientation: None, character_image: None };
    let fixture = parse(WEBUI.0, b);
    Generation::new(settings, call, b)?.start(&mut session(&fixture, b), b)
}

// A stored value that names no provider TS runs resolves without a request.
#[test]
fn other_provider_values_run_no_provider() {
    let b = budget();
    for provider in ["\"NovelAI\"", "\"comfy \"", "null", "[\"kei\"]"] {
        let settings = stored(&[("sdProvider", provider)], &b);
        assert!(matches!(first_step(settings, &b), Ok(Step::Done(Generated { outcome: Outcome::Resolved(Returned::Text(_)), .. }))), "{provider}");
    }
}

// A stored array or object where TS makes a string of it reads as empty text (the stored-value rule), where TS would
// send `Bearer [object Object]` or join the array into a URL.
#[test]
fn stored_arrays_and_objects_read_as_empty_text() {
    let b = budget();
    let dalle = stored(&[("sdProvider", "\"dalle\""), ("openAIKey", "{\"key\":\"x\"}")], &b);
    match first_step(dalle, &b) {
        Ok(Step::Need(Need::Http(need))) => assert_eq!(need.request.headers, [
            ("Content-Type".to_owned(), "application/json".to_owned()),
            ("Authorization".to_owned(), "Bearer".to_owned()),
        ]),
        other => panic!("{other:?}"),
    }
    let webui = stored(&[("webUiUrl", "[\"http://127.0.0.1:7860\"]")], &b);
    match first_step(webui, &b) {
        Ok(Step::Done(Generated { outcome: Outcome::Rejected(message), .. })) => assert_eq!(lossy(&units(&message)), "TypeError: Invalid URL"),
        other => panic!("{other:?}"),
    }
}

// A request URL in a form the URL model does not cover, which may be one `new URL` rejects, is declined before any
// request; for webui also before the settings TS reads after `new URL`.
#[test]
fn unmodeled_url_forms_decline_before_the_first_need() {
    let b = budget();
    let declined = |changes: &[(&str, &str)]| first_step(stored(changes, &b), &b).unwrap_err();
    let url_form = ServiceError::Unsupported("image-url-form");
    assert_eq!(declined(&[("webUiUrl", "\"http://[::1]:7860/old?q#f\"")]), url_form);
    assert_eq!(declined(&[("webUiUrl", "\"http://1.2.3.4.5:7860\""), ("sdConfig", "null")]), url_form);
    assert_eq!(declined(&[("sdProvider", "\"openai-compat\""), ("openaiCompatImage", "{\"url\":\"http://256.1.1.1:8080/v1/images\"}")]), url_form);
    assert_eq!(declined(&[("sdProvider", "\"fal\""), ("falModel", "\"fal-ai/../flux/dev\"")]), url_form);
}

// One need at a time: a reply out of order or of another kind is a protocol error, and the host's cancellation ends
// the call.
#[test]
fn replies_answer_the_outstanding_need() {
    let b = budget();
    let fixture = parse(WEBUI.0, &b);
    let call = || Call { prompt: Text::from_str("a", &b).unwrap(), negative: Text::from_str("", &b).unwrap(), return_sd_data: Text::from_str("inlay", &b).unwrap(), orientation: None, character_image: None };
    let mut session = session(&fixture, &b);
    let mut machine = Generation::new(stored(&[], &b), call(), &b).unwrap();
    assert_eq!(machine.resume(&mut session, Reply::Waited, &b).unwrap_err(), ServiceError::Protocol("image-step-order"));
    let mut machine = Generation::new(stored(&[], &b), call(), &b).unwrap();
    assert!(matches!(machine.start(&mut session, &b), Ok(Step::Need(Need::Http(_)))));
    assert_eq!(machine.resume(&mut session, Reply::Waited, &b).unwrap_err(), ServiceError::Protocol("image-reply"));
    let mut machine = Generation::new(stored(&[("sdProvider", "\"stability\"")], &b), call(), &b).unwrap();
    assert!(matches!(machine.start(&mut session, &b), Ok(Step::Need(Need::Http(_)))));
    assert_eq!(machine.resume(&mut session, Reply::Cancelled, &b).unwrap_err(), ServiceError::Cancelled);
    assert_eq!(machine.start(&mut session, &b).unwrap_err(), ServiceError::Protocol("image-step-order"));
}

// A call that ends where its result does not fit the budget is over: a second start does not run it again.
#[test]
fn a_call_ending_on_a_limit_does_not_run_again() {
    let b = budget();
    let fixture = parse(WEBUI.0, &b);
    let limit = 1 << 16;
    let small = Budget::new(Limits { max_owned_bytes: limit, max_json_bytes: 1 << 20, max_text_units: 1 << 20, max_values: 1 << 16, max_depth: 100, max_work: 1 << 30 },
        Arc::new(AtomicBool::new(false))).unwrap();
    let call = Call { prompt: Text::from_str("a", &small).unwrap(), negative: Text::from_str("", &small).unwrap(), return_sd_data: Text::from_str("inlay", &small).unwrap(), orientation: None, character_image: None };
    // openai-compat without a URL ends at once with an alert, whose text then finds eight bytes left.
    let settings = stored(&[("sdProvider", "\"openai-compat\""), ("openaiCompatImage", "{}")], &b);
    let mut machine = Generation::new(settings, call, &small).unwrap();
    let _rest = small.reserve_owned(limit - small.owned_bytes() - 8).unwrap();
    let mut session = session(&fixture, &b);
    assert!(matches!(machine.start(&mut session, &small), Err(ServiceError::Limit(_))));
    assert_eq!(machine.start(&mut session, &small).unwrap_err(), ServiceError::Protocol("image-step-order"));
}

// A response close to the owned-byte limit ends on that limit before its copies are built: stability's data URL and
// dalle's `b64_json` string are charged at two bytes a unit, so they fail where parsing the response and the final
// text (a power-of-two buffer of 512 KiB in both) would fit.
#[test]
fn response_copies_are_charged_before_they_are_built() {
    let b = budget();
    let fixture = parse(WEBUI.0, &b);
    let outcome = |provider: &str, body: Vec<u8>| {
        let small = Budget::new(Limits { max_owned_bytes: 650_000, max_json_bytes: 1 << 28, max_text_units: 1 << 28, max_values: 1 << 26, max_depth: 100, max_work: 1 << 40 },
            Arc::new(AtomicBool::new(false))).unwrap();
        let call = Call { prompt: Text::from_str("a", &small).unwrap(), negative: Text::from_str("", &small).unwrap(), return_sd_data: Text::from_str("inlay", &small).unwrap(), orientation: None, character_image: None };
        let mut machine = Generation::new(stored(&[("sdProvider", provider)], &b), call, &small).unwrap();
        let mut session = session(&fixture, &b);
        assert!(matches!(machine.start(&mut session, &small), Ok(Step::Need(Need::Http(_)))), "{provider}");
        match machine.resume(&mut session, Reply::Http(HttpResponse { status: 200, headers: Vec::new(), body }), &small) {
            Err(ServiceError::Limit(_)) => "limit".to_owned(),
            Err(other) => format!("{other:?}"),
            Ok(Step::Done(_)) => "done".to_owned(),
            Ok(Step::Need(_)) => "need".to_owned(),
        }
    };
    let dalle = format!("{{\"data\":[{{\"b64_json\":\"{}\"}}]}}", "A".repeat(1 << 18));
    assert_eq!([outcome("\"stability\"", vec![0; 300_000]), outcome("\"dalle\"", dalle.into_bytes())], ["limit", "limit"]);
}

// `uri.pathname = path` as the URL parser applies it to the URL forms webui accepts.
#[test]
fn with_path_sets_the_path_as_the_setter_does() {
    for (source, expected) in [
        ("http://127.0.0.1:7860/old?q#f", "http://127.0.0.1:7860/sdapi/v1/txt2img?q#f"),
        ("https:\\\\host\\ui\\", "https://host/sdapi/v1/txt2img"),
        (" http://h:1/a\t/b?x ", "http://h:1/sdapi/v1/txt2img?x"),
        ("foo://host/x?q", "foo://host/sdapi/v1/txt2img?q"),
        ("FOO:/x?q#f", "foo:/sdapi/v1/txt2img?q#f"),
        ("foo:x?q", "foo:x?q"),
    ] {
        assert_eq!(super::with_path(source, "/sdapi/v1/txt2img"), expected, "{source}");
    }
}
