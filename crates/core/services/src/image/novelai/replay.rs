//! Replays the `novelai` set of the image oracle (`benchmarks/rust-core-oracles/services-image.oracle.test.ts`): each
//! case on a fresh session that draws from the case's `random`, with the host needs answered from what TypeScript
//! recorded for `readImage`, the canvas and `processZip`, and the requests from the case's replies. It compares the
//! requests, the bytes handed to each need, the draws, the result, the alert and the emotion. Where TypeScript never
//! settles (a reference image that does not load), the machine goes on to its request, and the replay stops there.

use super::super::{copy, Alert, Call, Generated, Generation, Orientation, Outcome, Returned, Session, Settings};
use crate::exchange::{letterbox, HttpNeed, HttpResponse, Machine, Need, Placement, Reply, ServiceError, Step, Transport};
use crate::js::{lossy, units, utf16, Units};
use risunest_ir::chat::AssetRef;
use risunest_ir::clock::Fixed;
use risunest_ir::provider::{HttpMethod, ResponseKind};
use risunest_ir::rng::{Rng, Tape};
use risunest_ir::{json, Budget, Error, Limits, Text, Value};
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

const CASES: &[u8] = include_bytes!("../../../../../../tests/fixtures/rust-core/services/image/novelai.cases.json");
const EXPECTED: &[u8] = include_bytes!("../../../../../../tests/fixtures/rust-core/services/image/novelai.expected.json");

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
fn numbers(value: &Value) -> Vec<f64> { list(value).iter().map(number).collect() }
fn kind(record: &Value, b: &Budget) -> String { lossy(&string(need(record, "kind", b))) }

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

/// The case's `Math.random` values, counting the draws.
struct Counted {
    tape: Tape,
    draws: Arc<AtomicUsize>,
}

impl Rng for Counted {
    fn random(&mut self) -> Result<f64, Error> {
        let value = self.tape.random()?;
        self.draws.fetch_add(1, Ordering::SeqCst);
        Ok(value)
    }
}

fn http_reply(entry: &Value, b: &Budget) -> Reply {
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

/// A record that stands for no need here: a reference image whose URL decodes to nothing, which never loads in the
/// WebView, and `processZip` of parsed JSON, which this machine rejects itself.
fn silent(record: &Value, b: &Budget) -> bool {
    match kind(record, b).as_str() {
        "letterbox" => match get(record, "image", b) { None | Some(Value::Null) => true, Some(image) => string(image).is_empty() },
        "archive" => matches!(need(record, "archive", b), Value::Null),
        _ => false,
    }
}

fn read_reply(id: &str, record: Option<&Value>, path: &Text, b: &Budget) -> Reply {
    let record = record.unwrap_or_else(|| panic!("{id}: read {} where TypeScript read nothing more", lossy(&units(path))));
    assert_eq!(kind(record, b), "readImage", "{id}: need order");
    assert_eq!(lossy(&units(path)), lossy(&string(need(record, "path", b))), "{id}: readImage path");
    match get(record, "bytes", b) {
        Some(bytes) => Reply::Asset(decode_base64(&string(bytes))),
        None => Reply::Failed { error: text(need(record, "error", b), b) },
    }
}

fn letterbox_reply(id: &str, record: Option<&Value>, image: &[u8], side: u32, b: &Budget) -> Reply {
    let record = record.unwrap_or_else(|| panic!("{id}: a letterbox where TypeScript drew nothing more"));
    assert_eq!(kind(record, b), "letterbox", "{id}: need order");
    assert_eq!(image, decode_base64(&string(need(record, "image", b))), "{id}: the bytes of the reference image");
    assert_eq!(side, 1472, "{id}: side");
    let Some(Value::Array(size)) = get(record, "size", b) else {
        // The WebView does not load the image; a host that cannot decode it fails the need.
        return Reply::Failed { error: Text::from_str("image does not decode", b).unwrap() };
    };
    let size: Vec<f64> = size.as_slice().iter().map(number).collect();
    let side_f = f64::from(side);
    assert_eq!(numbers(need(record, "side", b)), [side_f, side_f], "{id}: canvas size");
    let fill = need(record, "fill", b);
    assert_eq!(lossy(&string(need(fill, "style", b))), "black", "{id}: fill style");
    assert_eq!(numbers(need(fill, "rect", b)), [0.0, 0.0, side_f, side_f], "{id}: fill");
    let Placement { x, y, width, height } = letterbox(size[0] as u32, size[1] as u32, side);
    assert_eq!(numbers(need(record, "draw", b)), [x, y, width, height], "{id}: placement of {size:?}");
    assert_eq!(lossy(&string(need(record, "type", b))), "image/png", "{id}: blob type");
    match need(record, "png", b) {
        Value::Null => Reply::Failed { error: Text::from_str("no blob", b).unwrap() },
        png => Reply::Png(decode_base64(&string(png))),
    }
}

fn archive_reply(id: &str, record: Option<&Value>, archive: &[u8], max_entry_bytes: u64, b: &Budget) -> Reply {
    let record = record.unwrap_or_else(|| panic!("{id}: an archive where TypeScript unzipped nothing more"));
    assert_eq!(kind(record, b), "archive", "{id}: need order");
    assert_eq!(archive, decode_base64(&string(need(record, "archive", b))), "{id}: archive bytes");
    assert_eq!(max_entry_bytes, 128 << 20, "{id}: entry bound");
    if let Some(entry) = get(record, "entry", b) { return Reply::ArchiveImage(Some(decode_base64(&string(entry)))); }
    if get(record, "none", b).is_some() { return Reply::ArchiveImage(None); }
    Reply::Failed { error: text(need(record, "error", b), b) }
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
        assert_eq!(actual.max_response_bytes, 128 << 20, "{id}: request {index} response bound");
        assert_eq!(actual.request.response, ResponseKind::Buffered, "{id}: request {index} response kind");
        assert_eq!(lossy(&string(need(wanted, "method", b))), "POST", "{id}: request {index} method");
        assert_eq!(actual.request.method, HttpMethod::Post, "{id}: request {index} method");
        assert_eq!(actual.request.url, lossy(&string(need(wanted, "url", b))), "{id}: request {index} url");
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
    assert!(alerts.len() <= 1, "{id}: TS alerted more than once");
    let wanted = need(expected, "outcome", b);
    match generated.outcome {
        Outcome::Resolved(returned) => {
            let resolved = get(wanted, "resolved", b).unwrap_or_else(|| panic!("{id}: resolved where TS did not resolve"));
            match (returned, resolved) {
                (Returned::False, Value::Bool(false)) => {}
                (Returned::Text(value), Value::Text(_)) => assert_eq!(lossy(&units(&value)), lossy(&string(resolved)), "{id}: result"),
                (returned, resolved) => panic!("{id}: returned {returned:?} where TS returned {resolved:?}"),
            }
        }
        Outcome::Rejected(message) => {
            let rejected = get(wanted, "rejected", b).unwrap_or_else(|| panic!("{id}: rejected {} where TS did not reject", lossy(&units(&message))));
            let engine = if alerts.is_empty() { engine.as_deref() } else { None };
            same_message(id, &string(rejected), &units(&message), engine);
        }
    }
    assert!(generated.alerts.len() <= 1, "{id}: alerted {:?}", generated.alerts);
    match (generated.alerts.into_iter().next(), alerts.first()) {
        (None, None) => {}
        (Some(Alert::Message(message)), Some(alert)) => {
            let wanted = get(alert, "message", b).unwrap_or_else(|| panic!("{id}: alerted a message where TS alerted an error"));
            same_message(id, &string(wanted), &units(&message), engine.as_deref());
        }
        (Some(Alert::Error(error)), Some(alert)) => {
            let wanted = get(alert, "error", b).unwrap_or_else(|| panic!("{id}: alerted an error where TS alerted a message"));
            same_message(id, &string(wanted), &units(&error), engine.as_deref());
        }
        (alert, wanted) => panic!("{id}: alert {alert:?} where TS alerted {wanted:?}"),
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

fn replay_case(fixture: &Value, entry: &Value, result: &Value, b: &mut Budget) {
    let id = lossy(&string(need(entry, "id", b)));
    let settings = Settings::from_database(need(result, "db", b), b).unwrap();
    let call = need(entry, "call", b);
    let orientation = get(entry, "options", b).and_then(|options| get(options, "orientation", b)).map(|orientation| match lossy(&string(orientation)).as_str() {
        "landscape" => Orientation::Landscape,
        "portrait" => Orientation::Portrait,
        other => panic!("{id}: orientation {other}"),
    });
    let options = get(entry, "options", b);
    let characters = options.and_then(|options| get(options, "characters", b)).map_or(Value::Undefined, |characters| copy(characters, b).unwrap());
    let use_coords = match options.and_then(|options| get(options, "use_coords", b)) { Some(Value::Bool(coords)) => Some(*coords), _ => None };
    let character_image = match get(entry, "character", b) {
        None => Some(Text::from_str("", b).unwrap()),
        Some(character) => get(character, "image", b).map(|image| text(image, b)),
    };
    let call = Call {
        prompt: text(need(call, "prompt", b), b),
        negative: text(need(call, "neg", b), b),
        return_sd_data: text(need(call, "returnSdData", b), b),
        orientation,
        characters,
        use_coords,
        character_image,
    };
    let draws = Arc::new(AtomicUsize::new(0));
    let tape = Tape::new(list(need(entry, "random", b)).iter().map(number).collect());
    let mut session = Session::new(Box::new(Fixed(number(need(fixture, "now", b)))), Box::new(Counted { tape, draws: draws.clone() }));
    let mut machine = Generation::new(settings, call, b).unwrap_or_else(|error| panic!("{id}: {error:?}"));
    let pending = get(need(result, "outcome", b), "pending", b).is_some();
    let mut records = list(need(result, "needs", b)).iter().peekable();
    let mut replies = list(need(entry, "replies", b)).iter();
    let mut requests = Vec::new();
    let mut step = machine.start(&mut session, b).unwrap_or_else(|error| panic!("{id}: {error:?}"));
    let generated = loop {
        let need_now = match step {
            Step::Done(generated) => break Some(generated),
            Step::Need(need_now) => need_now,
        };
        let answer = match need_now {
            Need::Letterbox { image, side } => letterbox_reply(&id, records.next(), &image, side, b),
            Need::ArchiveImage { archive, max_entry_bytes } => archive_reply(&id, records.next(), &archive, max_entry_bytes, b),
            other => {
                while records.peek().is_some_and(|record| silent(record, b)) { records.next(); }
                match other {
                    // TypeScript waits on the image for good; the machine goes on to its request with the image it had.
                    Need::Http(_) if pending => break None,
                    Need::Http(http) => {
                        requests.push(http);
                        http_reply(replies.next().unwrap_or_else(|| panic!("{id}: more requests than replies")), b)
                    }
                    Need::ReadAsset(AssetRef(path)) => read_reply(&id, records.next(), &path, b),
                    other => panic!("{id}: unexpected need {other:?}"),
                }
            }
        };
        // The replay stands for the host, which starts a new interval before every resume.
        b.restart_interval().unwrap();
        step = machine.resume(&mut session, answer, b).unwrap_or_else(|error| panic!("{id}: {error:?}"));
    };
    while records.peek().is_some_and(|record| silent(record, b)) { records.next(); }
    assert!(records.next().is_none(), "{id}: TypeScript asked the host for more");
    assert!(replies.next().is_none(), "{id}: replies left over");
    assert_eq!(draws.load(Ordering::SeqCst) as f64, number(need(result, "randomDraws", b)), "{id}: Math.random draws");
    check_requests(&id, &requests, list(need(result, "requests", b)), b);
    match generated {
        Some(generated) => check_result(&id, entry, result, generated, b),
        None => {
            assert!(list(need(result, "alerts", b)).is_empty() && matches!(need(result, "emotion", b), Value::Null), "{id}: a pending call alerted or set an emotion");
        }
    }
}

#[test]
fn oracle_novelai() {
    let mut b = budget();
    let fixture = parse(CASES, &b);
    let expected = parse(EXPECTED, &b);
    let digest: String = Sha256::digest(CASES).iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(lossy(&string(need(&expected, "fixtureSha256", &b))), digest, "the expectations were generated from other fixtures");
    let entries = list(need(&fixture, "cases", &b));
    let results = list(need(&expected, "cases", &b));
    assert!(!entries.is_empty());
    assert_eq!(entries.len(), results.len());
    for (entry, result) in entries.iter().zip(results) {
        assert_eq!(lossy(&string(need(result, "id", &b))), lossy(&string(need(entry, "id", &b))));
        replay_case(&fixture, entry, need(result, "result", &b), &mut b);
    }
}

// What Node 24.12.0's `fetch` returns for `data:image/png;base64,` followed by the input, `None` where it rejects.
#[test]
fn data_urls_decode_as_fetch_does() {
    let b = budget();
    let cases: &[(&str, Option<&[u8]>)] = &[
        ("", Some(b"")), ("QUJD", Some(b"ABC")), ("QUJ", Some(b"AB")), ("QU", Some(b"A")), ("Q", None), ("QUJD=", None), ("QQ==", Some(b"A")),
        ("QQ=", None), ("QQ===", None), (" Q Q = = ", Some(b"A")), ("%51%51", Some(b"A")), ("QQ#frag", Some(b"A")), ("Q\tQ", Some(b"A")),
        ("Q\u{c}Q", Some(b"A")), ("QQ\u{1}", Some(b"A")), ("\u{1}QQ", None), ("QQ\u{d55c}", None), ("QQ?x", None), ("%zz", None), ("QR==", Some(b"A")),
        ("QUJD\n", Some(b"ABC")), ("Q%20Q", Some(b"A")), ("Q%0cQ", Some(b"A")), ("QQ  ", Some(b"A")), ("QUJDRA", Some(b"ABCD")), ("A%3D%3D", None),
        ("QQ%3D%3D", Some(b"A")),
    ];
    for (input, expected) in cases {
        assert_eq!(super::data_url_bytes(&utf16(input), &b).unwrap().as_deref(), *expected, "{input:?}");
    }
}

const URL: &str = "https://image.novelai.example.test/ai/generate-image";

fn novelai_settings(url: &str, config: &str, b: &Budget) -> Settings {
    let database = format!(
        "{{\"sdProvider\":\"novelai\",\"NAIImgUrl\":\"{url}\",\"NAIApiKey\":\"k\",\"NAIImgModel\":\"nai-diffusion-4-5-full\",\"NAII2I\":false,\
         \"NAIImgConfig\":{config}}}"
    );
    Settings::from_database(&json::parse_json(&database, b).unwrap(), b).unwrap()
}

fn novelai_call(b: &Budget) -> Call {
    Call {
        prompt: Text::from_str("a castle", b).unwrap(),
        negative: Text::from_str("", b).unwrap(),
        return_sd_data: Text::from_str("inlay", b).unwrap(),
        orientation: None,
        characters: Value::Undefined,
        use_coords: None,
        character_image: Some(Text::from_str("assets/a.png", b).unwrap()),
    }
}

fn novelai_session() -> Session { Session::new(Box::new(Fixed(0.0)), Box::new(Tape::new(vec![0.5, 0.5, 0.5]))) }

fn sent_body(step: Step<Generated>) -> String {
    match step {
        Step::Need(Need::Http(need)) => String::from_utf8(need.request.body).unwrap(),
        other => panic!("{other:?}"),
    }
}

// A reference image the WebView cannot load leaves TypeScript waiting for good; the machine sends the stored value as
// the reference, as the `catch` around the canvas does for every other failure there.
#[test]
fn a_reference_image_that_does_not_load_is_sent_as_stored() {
    let b = budget();
    let config = |image: &str| format!("{{\"reference_mode\":\"character\",\"character_image\":\"x\",\"character_base64image\":\"{image}\"}}");
    let mut machine = Generation::new(novelai_settings(URL, &config("not base64!"), &b), novelai_call(&b), &b).unwrap();
    let body = sent_body(machine.start(&mut novelai_session(), &b).unwrap());
    assert!(body.contains("\"director_reference_images\":[\"not base64!\"]"), "{body}");
    let mut session = novelai_session();
    let mut machine = Generation::new(novelai_settings(URL, &config("bm90IGFuIGltYWdl"), &b), novelai_call(&b), &b).unwrap();
    match machine.start(&mut session, &b).unwrap() {
        Step::Need(Need::Letterbox { image, side }) => assert_eq!((image.as_slice(), side), (&b"not an image"[..], 1472)),
        other => panic!("{other:?}"),
    }
    let body = sent_body(machine.resume(&mut session, Reply::Failed { error: Text::from_str("undecodable", &b).unwrap() }, &b).unwrap());
    assert!(body.contains("\"director_reference_images\":[\"bm90IGFuIGltYWdl\"]"), "{body}");
}

// One need at a time: a reply of another kind is a protocol error, and the host's cancellation ends the call.
#[test]
fn novelai_replies_answer_the_outstanding_need() {
    let b = budget();
    let own_image = "{\"reference_mode\":\"character\",\"character_image\":\"\"}";
    let machine = |config: &str| Generation::new(novelai_settings(URL, config, &b), novelai_call(&b), &b).unwrap();
    let mut session = novelai_session();
    let mut reading = machine(own_image);
    assert!(matches!(reading.start(&mut session, &b), Ok(Step::Need(Need::ReadAsset(_)))));
    assert_eq!(reading.resume(&mut session, Reply::Png(Vec::new()), &b).unwrap_err(), ServiceError::Protocol("image-reply"));
    let mut session = novelai_session();
    let mut drawing = machine(own_image);
    assert!(matches!(drawing.start(&mut session, &b), Ok(Step::Need(Need::ReadAsset(_)))));
    assert!(matches!(drawing.resume(&mut session, Reply::Asset(b"\x89PNG".to_vec()), &b), Ok(Step::Need(Need::Letterbox { .. }))));
    assert_eq!(drawing.resume(&mut session, Reply::Asset(Vec::new()), &b).unwrap_err(), ServiceError::Protocol("image-reply"));
    let mut session = novelai_session();
    let mut unzipping = machine("{}");
    assert!(matches!(unzipping.start(&mut session, &b), Ok(Step::Need(Need::Http(_)))));
    let archive = Reply::Http(HttpResponse { status: 200, headers: Vec::new(), body: b"PK".to_vec() });
    assert!(matches!(unzipping.resume(&mut session, archive, &b), Ok(Step::Need(Need::ArchiveImage { .. }))));
    assert_eq!(unzipping.resume(&mut session, Reply::Png(Vec::new()), &b).unwrap_err(), ServiceError::Protocol("image-reply"));
    let mut session = novelai_session();
    let mut cancelled = machine(own_image);
    assert!(matches!(cancelled.start(&mut session, &b), Ok(Step::Need(Need::ReadAsset(_)))));
    assert_eq!(cancelled.resume(&mut session, Reply::Cancelled, &b).unwrap_err(), ServiceError::Cancelled);
}

// The base64 copy of an asset and the data URL of an archive entry close to the owned-byte limit end on that limit
// before they are built: both are charged at two bytes a unit.
#[test]
fn image_copies_are_charged_before_they_are_built() {
    let b = budget();
    let small = Budget::new(Limits { max_owned_bytes: 650_000, max_json_bytes: 1 << 28, max_text_units: 1 << 28, max_values: 1 << 26, max_depth: 100, max_work: 1 << 40 },
        Arc::new(AtomicBool::new(false))).unwrap();
    let outcome = |config: &str, replies: Vec<Reply>| {
        let mut machine = Generation::new(novelai_settings(URL, config, &b), novelai_call(&small), &small).unwrap();
        let mut session = novelai_session();
        let mut step = machine.start(&mut session, &small);
        for reply in replies {
            assert!(matches!(step, Ok(Step::Need(_))), "{config}");
            step = machine.resume(&mut session, reply, &small);
        }
        match step {
            Err(ServiceError::Limit(_)) => "limit".to_owned(),
            Err(other) => format!("{other:?}"),
            Ok(Step::Done(_)) => "done".to_owned(),
            Ok(Step::Need(_)) => "need".to_owned(),
        }
    };
    let archive = Reply::Http(HttpResponse { status: 200, headers: Vec::new(), body: b"PK".to_vec() });
    let own_image = "{\"reference_mode\":\"character\",\"character_image\":\"\"}";
    assert_eq!(
        [outcome("{}", vec![archive, Reply::ArchiveImage(Some(vec![0; 300_000]))]), outcome(own_image, vec![Reply::Asset(vec![0; 300_000])])],
        ["limit", "limit"]
    );
}

// What the branch keeps while it waits on a need is charged as owned bytes, since a host starts a new interval before
// every resume: image to image without a stored image reads the character's image with the weighted prompt and the
// vibe encoding's JSON kept, two bytes a unit.
#[test]
fn the_draft_kept_across_a_need_is_charged() {
    let b = budget();
    let encoding = "A".repeat(100_000);
    let database = format!(
        "{{\"sdProvider\":\"novelai\",\"NAIImgUrl\":\"{URL}\",\"NAIApiKey\":\"k\",\"NAIImgModel\":\"nai-diffusion-4-5-full\",\"NAII2I\":true,\
         \"NAIImgConfig\":{{\"reference_mode\":\"vibe\",\"vibe_data\":{{\"encodings\":{{\"v4-5full\":{{\"x\":{{\"encoding\":\"{encoding}\"}}}}}}}}}}}}"
    );
    let settings = Settings::from_database(&json::parse_json(&database, &b).unwrap(), &b).unwrap();
    let mut machine = Generation::new(settings, novelai_call(&b), &b).unwrap();
    let before = b.owned_bytes();
    assert!(matches!(machine.start(&mut novelai_session(), &b), Ok(Step::Need(Need::ReadAsset(_)))));
    let kept = b.owned_bytes() - before;
    assert!(kept >= 2 * (encoding.len() + "a castle".len()), "the draft kept {kept} bytes");
}
