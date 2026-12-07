//! Replays the polling sets of the image oracle (comfy, comfyui, wavespeed and kei) on a clock that moves only as the
//! cases say: by each wait the machine asks for and by a reply's `elapse`, the time its request took. Beside what every
//! set compares, it compares the waits with the number of requests sent before each, the `Math.random()` draws, the
//! stored image read and, for kei, the `account` the database holds after the call.

use super::super::{Device, Generated, Generation, Session, Settings};
use super::{budget, call_of, check_requests, check_result, decode_base64, get, list, need, number, parse, reply, stored, string, text};
use crate::exchange::{HttpResponse, Machine, Need, Reply, ServiceError, Step};
use crate::js::{lossy, units};
use risunest_ir::chat::AssetRef;
use risunest_ir::clock::Clock;
use risunest_ir::rng::{Rng, Tape};
use risunest_ir::{json, Budget, Error, Limits, Text, Value};
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

macro_rules! set {
    ($name:literal) => {
        (
            include_bytes!(concat!("../../../../../../tests/fixtures/rust-core/services/image/", $name, ".cases.json")),
            include_bytes!(concat!("../../../../../../tests/fixtures/rust-core/services/image/", $name, ".expected.json")),
        )
    };
}

const COMFY: (&[u8], &[u8]) = set!("comfy");
const COMFYUI: (&[u8], &[u8]) = set!("comfyui");
const WAVESPEED: (&[u8], &[u8]) = set!("wavespeed");
const KEI: (&[u8], &[u8]) = set!("kei");

/// A clock the replay moves.
#[derive(Clone)]
struct Moved(Arc<AtomicU64>);

impl Moved {
    fn new(now: f64) -> Self { Self(Arc::new(AtomicU64::new(now.to_bits()))) }
    fn advance(&self, ms: f64) { self.0.store((self.now_ms() + ms).to_bits(), Ordering::SeqCst); }
}

impl Clock for Moved {
    fn now_ms(&self) -> f64 { f64::from_bits(self.0.load(Ordering::SeqCst)) }
}

/// A `Math.random()` tape that counts its draws.
struct Counted(Tape, Arc<AtomicUsize>);

impl Rng for Counted {
    fn random(&mut self) -> Result<f64, Error> {
        let value = self.0.random()?;
        self.1.fetch_add(1, Ordering::SeqCst);
        Ok(value)
    }
}

/// `readFile` for `readImage`: the case's bytes, nothing (`missing`), or the string it rejects with.
fn asset_reply(asset: &Value, b: &Budget) -> Reply {
    if let Some(error) = get(asset, "throws", b) { return Reply::Failed { error: text(error, b) }; }
    if get(asset, "missing", b).is_some() { return Reply::Asset(Vec::new()); }
    Reply::Asset(decode_base64(&string(need(asset, "base64", b))))
}

fn json_of(value: &Value, b: &Budget) -> String { lossy(&units(&json::stringify(value, b).unwrap().unwrap())) }

/// The database's `account` after the call: the write the host applies, or the stored value.
fn check_account(id: &str, database: &Value, generated: &Generated, wanted: &Value, b: &Budget) {
    let after = generated.account.as_ref().map(|write| &write.0).or_else(|| get(database, "account", b));
    match (after, wanted) {
        (None, Value::Null) => {}
        (Some(after), Value::Object(_)) => assert_eq!(json_of(after, b), json_of(need(wanted, "value", b), b), "{id}: account"),
        (after, wanted) => panic!("{id}: account {} where TS holds {}", after.map_or("undefined".to_owned(), |after| json_of(after, b)), json_of(wanted, b)),
    }
}

fn replay((cases, expected): (&[u8], &[u8])) {
    let b = budget();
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
        let database = need(result, "db", &b);
        let mut settings = Settings::from_database(database, &b).unwrap();
        if let Some(hub_url) = get(result, "hubUrl", &b) {
            let fallback_token = get(entry, "fallbackToken", &b).map(|token| text(token, &b));
            settings = settings.with_device(Device { hub_url: text(hub_url, &b), fallback_token });
        }
        let clock = Moved::new(number(need(&fixture, "now", &b)));
        let draws = Arc::new(AtomicUsize::new(0));
        let tape = get(entry, "random", &b).map_or_else(Vec::new, |values| list(values).iter().map(number).collect());
        let mut session = Session::new(Box::new(clock.clone()), Box::new(Counted(Tape::new(tape), draws.clone())));
        let mut machine = Generation::new(settings, call_of(entry, &b), &b).unwrap_or_else(|error| panic!("{id}: {error:?}"));
        let mut replies = list(need(entry, "replies", &b)).iter();
        let (mut requests, mut waits, mut asset_read) = (Vec::new(), Vec::new(), None);
        let mut step = machine.start(&mut session, &b).unwrap_or_else(|error| panic!("{id}: {error:?}"));
        let generated = loop {
            let answer = match step {
                Step::Need(Need::Http(need)) => {
                    requests.push(need);
                    let next = replies.next().unwrap_or_else(|| panic!("{id}: more requests than replies"));
                    if let Some(elapse) = get(next, "elapse", &b) { clock.advance(number(elapse)); }
                    reply(next, &b)
                }
                Step::Need(Need::Wait { ms }) => {
                    waits.push((requests.len() as f64, ms));
                    clock.advance(ms);
                    Reply::Waited
                }
                Step::Need(Need::ReadAsset(AssetRef(path))) => {
                    assert!(asset_read.replace(lossy(&units(&path))).is_none(), "{id}: a second image read");
                    asset_reply(need(entry, "asset", &b), &b)
                }
                Step::Need(other) => panic!("{id}: unexpected need {other:?}"),
                Step::Done(generated) => break generated,
            };
            step = machine.resume(&mut session, answer, &b).unwrap_or_else(|error| panic!("{id}: {error:?}"));
        };
        assert!(replies.next().is_none(), "{id}: replies left over");
        check_requests(&id, &requests, list(need(result, "requests", &b)), &b);
        let wanted: Vec<(f64, f64)> = list(need(result, "waits", &b)).iter().map(|wait| (number(need(wait, "before", &b)), number(need(wait, "ms", &b)))).collect();
        assert_eq!(waits, wanted, "{id}: waits");
        assert_eq!(draws.load(Ordering::SeqCst) as f64, number(need(result, "randomDraws", &b)), "{id}: Math.random() draws");
        match (asset_read, need(result, "assetRead", &b)) {
            (None, Value::Null) => {}
            (Some(path), wanted @ Value::Text(_)) => assert_eq!(path, lossy(&string(wanted)), "{id}: image read"),
            (path, wanted) => panic!("{id}: read {path:?} where TS read {wanted:?}"),
        }
        match get(result, "account", &b) {
            Some(wanted) => check_account(&id, database, &generated, wanted, &b),
            None => assert!(generated.account.is_none(), "{id}: an account write"),
        }
        check_result(&id, entry, result, generated, &b);
    }
}

#[test]
fn oracle_comfy() { replay(COMFY); }

#[test]
fn oracle_comfyui() { replay(COMFYUI); }

#[test]
fn oracle_wavespeed() { replay(WAVESPEED); }

#[test]
fn oracle_kei() { replay(KEI); }

fn start(changes: &[(&str, &str)], device: Option<Device>, b: &Budget) -> (Generation, Session, Result<Step<Generated>, ServiceError>) {
    let settings = stored(changes, b);
    let settings = match device { Some(device) => settings.with_device(device), None => settings };
    let empty = || Text::from_str("", b).unwrap();
    let call = super::super::Call { prompt: Text::from_str("a", b).unwrap(), negative: empty(), return_sd_data: Text::from_str("inlay", b).unwrap(), orientation: None, character_image: Some(empty()) };
    let mut machine = Generation::new(settings, call, b).unwrap();
    let mut session = Session::new(Box::new(Moved::new(0.0)), Box::new(Tape::new(vec![0.5; 4])));
    let step = machine.start(&mut session, b);
    (machine, session, step)
}

// Forms the machine does not run decline before the first need: a URL form the URL model does not cover, read from
// the stored settings, and a legacy ComfyUI node whose `inputs` is an array.
#[test]
fn polling_forms_decline_before_the_first_need() {
    let b = budget();
    let declined = |changes: &[(&str, &str)]| start(changes, None, &b).2.unwrap_err();
    let url_form = ServiceError::Unsupported("image-url-form");
    let config = ("comfyConfig", "{\"workflow\":\"{}\",\"timeout\":30}");
    assert_eq!(declined(&[("sdProvider", "\"comfyui\""), ("comfyUiUrl", "\"http://[::1]:8188\""), config]), url_form);
    assert_eq!(declined(&[("sdProvider", "\"comfy\""), ("comfyUiUrl", "\"http://127.0.0.1:8188/a/../api\""), config]), url_form);
    let wavespeed = "{\"key\":\"k\",\"model\":\"a/../b\",\"reference_mode\":\"character\"}";
    assert_eq!(declined(&[("sdProvider", "\"wavespeed\""), ("wavespeedImage", wavespeed)]), url_form);
    let legacy = "{\"workflow\":\"{\\\"3\\\":{\\\"inputs\\\":[\\\"x\\\"]}}\",\"posNodeID\":\"3\",\"posInputName\":\"0\",\"negNodeID\":\"3\",\"negInputName\":\"1\",\"timeout\":30}";
    let legacy = [("sdProvider", "\"comfy\""), ("comfyUiUrl", "\"http://127.0.0.1:8188\""), ("comfyConfig", legacy)];
    assert_eq!(declined(&legacy), ServiceError::Unsupported("image-comfy-workflow-form"));
}

// kei reads the device's hub URL and fallback token, which the host must give; a poll ends when the host cancels its
// wait, and a reply of another kind than the outstanding need is a protocol error.
#[test]
fn polling_needs_the_device_and_follows_the_host() {
    let b = budget();
    assert_eq!(start(&[("sdProvider", "\"kei\"")], None, &b).2.unwrap_err(), ServiceError::Protocol("image-kei-device"));
    let workflow = "{\"workflow\":\"{}\",\"timeout\":\"x\"}";
    let comfy = [("sdProvider", "\"comfyui\""), ("comfyUiUrl", "\"http://127.0.0.1:8188\""), ("comfyConfig", workflow)];
    let history = |machine: &mut Generation, session: &mut Session| {
        let response = HttpResponse { status: 200, headers: Vec::new(), body: b"{\"prompt_id\":\"p\"}".to_vec() };
        assert!(matches!(machine.resume(session, Reply::Http(response), &b), Ok(Step::Need(Need::Http(_)))));
        let empty = HttpResponse { status: 200, headers: Vec::new(), body: b"{}".to_vec() };
        machine.resume(session, Reply::Http(empty), &b)
    };
    let (mut machine, mut session, step) = start(&comfy, None, &b);
    assert!(matches!(step, Ok(Step::Need(Need::Http(_)))));
    // A timeout that is not a number never passes.
    assert!(matches!(history(&mut machine, &mut session), Ok(Step::Need(Need::Wait { ms })) if ms == 1000.0));
    assert_eq!(machine.resume(&mut session, Reply::Cancelled, &b).unwrap_err(), ServiceError::Cancelled);
    let (mut machine, mut session, _) = start(&comfy, None, &b);
    assert!(matches!(history(&mut machine, &mut session), Ok(Step::Need(Need::Wait { .. }))));
    assert_eq!(machine.resume(&mut session, Reply::Asset(Vec::new()), &b).unwrap_err(), ServiceError::Protocol("image-reply"));
}

// A response close to the owned-byte limit ends on that limit before the copy the machine keeps is built, at two bytes
// a unit: the data URL of a 300,000-byte image and a `data` string of 2^18 units, where the response and the final text
// would fit.
#[test]
fn polling_response_copies_are_charged_before_they_are_built() {
    let b = budget();
    let http = |body: &[u8]| Reply::Http(HttpResponse { status: 200, headers: Vec::new(), body: body.to_vec() });
    let outcome = |changes: &[(&str, &str)], device: Option<Device>, replies: Vec<Reply>| {
        let small = Budget::new(Limits { max_owned_bytes: 650_000, max_json_bytes: 1 << 28, max_text_units: 1 << 28, max_values: 1 << 26, max_depth: 100, max_work: 1 << 40 },
            Arc::new(AtomicBool::new(false))).unwrap();
        let (mut machine, mut session, mut step) = start(changes, device, &small);
        for reply in replies {
            assert!(matches!(step, Ok(Step::Need(_))), "{changes:?}");
            step = machine.resume(&mut session, reply, &small);
        }
        match step {
            Err(ServiceError::Limit(_)) => "limit",
            Ok(Step::Done(_)) => "done",
            _ => "other",
        }
    };
    let image = vec![0; 300_000];
    let comfy = [("sdProvider", "\"comfyui\""), ("comfyUiUrl", "\"http://127.0.0.1:8188\""), ("comfyConfig", "{\"workflow\":\"{}\",\"timeout\":30}")];
    let history = b"{\"p\":{\"outputs\":{\"9\":{\"images\":[{\"filename\":\"a.png\",\"subfolder\":\"\",\"type\":\"output\"}]}}}}";
    let wavespeed = [("sdProvider", "\"wavespeed\""), ("wavespeedImage", "{\"key\":\"k\",\"model\":\"m\"}")];
    let completed = b"{\"data\":{\"status\":\"completed\",\"outputs\":[\"https://example.test/r.png\"]}}";
    let kei = format!("{{\"success\":true,\"data\":\"{}\"}}", "A".repeat(1 << 18));
    let device = Device { hub_url: Text::from_str("https://hub.example.test", &b).unwrap(), fallback_token: None };
    assert_eq!([
        outcome(&comfy, None, vec![http(b"{\"prompt_id\":\"p\"}"), http(history), http(&image)]),
        outcome(&wavespeed, None, vec![http(b"{\"data\":{\"id\":\"t\"}}"), http(completed), http(&image)]),
        outcome(&[("sdProvider", "\"kei\""), ("account", "{\"token\":\"t\"}")], Some(device), vec![http(kei.as_bytes())]),
    ], ["limit", "limit", "limit"]);
}
