//! Replays the translation oracle (`benchmarks/rust-core-oracles/services-translation.oracle.test.ts`): every run of
//! every case on one session, answered from the case's reply tape, against the requests, cache operations, alerts and
//! results TypeScript recorded. A page need is answered with the value TypeScript's DOM gave for the same page, which
//! must be the page TypeScript parsed. A message the cases mark as ending in engine text matches up to the error name.

use super::{ByteBudgetCache, Call, Entry, ErrorMode, Outcome, Session, Settings, Translation, TranslationCache};
use crate::exchange::{HttpResponse, Machine, Need, Reply, ServiceError, Step, Transport};
use crate::js::{lossy, units, utf16, Units};
use risunest_ir::provider::HttpMethod;
use risunest_ir::{json, Budget, Limits, Text, Value};
use sha2::{Digest, Sha256};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

const REQUESTS: (&[u8], &[u8]) = (
    include_bytes!("../../../../../tests/fixtures/rust-core/services/translation/requests.cases.json"),
    include_bytes!("../../../../../tests/fixtures/rust-core/services/translation/requests.expected.json"),
);
const RESPONSES: (&[u8], &[u8]) = (
    include_bytes!("../../../../../tests/fixtures/rust-core/services/translation/responses.cases.json"),
    include_bytes!("../../../../../tests/fixtures/rust-core/services/translation/responses.expected.json"),
);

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
fn flag(value: &Value) -> bool { match value { Value::Bool(flag) => *flag, other => panic!("not a bool: {other:?}") } }

/// The database after the case's and the runs' assignments, as `Object.assign` leaves it.
fn settings(fixture: &Value, layers: &[&Value], b: &Budget) -> Settings {
    let base = need(fixture, "baseDb", b);
    let pick = |name: &str| layers.iter().rev().find_map(|layer| get(layer, name, b)).unwrap_or_else(|| need(base, name, b));
    let deepl = pick("deeplOptions");
    let deeplx = pick("deeplXOptions");
    Settings {
        translator_type: text(pick("translatorType"), b),
        translator: text(pick("translator"), b),
        input_language: text(pick("translatorInputLanguage"), b),
        ai_model: text(pick("aiModel"), b),
        use_plain_fetch: flag(pick("usePlainFetch")),
        deepl_key: text(need(deepl, "key", b), b),
        deepl_free_api: flag(need(deepl, "freeApi", b)),
        deeplx_url: get(deeplx, "url", b).filter(|url| !matches!(url, Value::Null)).map(|url| text(url, b)),
        deeplx_token: text(need(deeplx, "token", b), b),
        experimental_google: flag(pick("useExperimentalGoogleTranslator")),
        user_agent: text(need(fixture, "userAgent", b), b),
    }
}

type Op = (&'static str, Units, Option<Units>);

struct Recording { inner: ByteBudgetCache, ops: Arc<Mutex<Vec<Op>>> }

impl TranslationCache for Recording {
    fn get(&mut self, key: &[u16]) -> Option<Units> {
        let value = self.inner.get(key);
        self.ops.lock().unwrap().push(("get", key.to_vec(), value.clone()));
        value
    }
    fn set(&mut self, key: Units, value: Units) {
        self.ops.lock().unwrap().push(("set", key.clone(), Some(value.clone())));
        self.inner.set(key, value);
    }
}

fn reply(entry: &Value, b: &Budget) -> Reply {
    if let Some(message) = get(entry, "throws", b) {
        let mut error = utf16("TypeError: ");
        error.extend(string(message));
        return Reply::Failed { error: Text::from_units(&error, b).unwrap() };
    }
    let status = get(entry, "status", b).map_or(200, |status| match status { Value::Number(number) => *number as u16, other => panic!("status {other:?}") });
    let body = match get(entry, "text", b) {
        Some(body) => lossy(&string(body)).into_bytes(),
        None => {
            let value = get(entry, "json", b).unwrap_or(&Value::Null);
            lossy(&units(&json::stringify(value, b).unwrap().unwrap())).into_bytes()
        }
    };
    Reply::Http(HttpResponse { status, headers: Vec::new(), body })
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

fn check_run(id: &str, run: &Value, expected: &Value, outcome: Outcome, ops: Vec<Op>, requests: Vec<crate::exchange::HttpNeed>, b: &Budget) {
    let sent = list(need(expected, "requests", b));
    assert_eq!(requests.len(), sent.len(), "{id}: request count");
    for (index, (actual, wanted)) in requests.iter().zip(sent).enumerate() {
        let transport = match lossy(&string(need(wanted, "transport", b))).as_str() { "webview" => Transport::WebView, "native" => Transport::Native, other => panic!("{other}") };
        assert_eq!(actual.transport, transport, "{id}: request {index} transport");
        let method = match lossy(&string(need(wanted, "method", b))).as_str() { "POST" => HttpMethod::Post, "GET" => HttpMethod::Get, other => panic!("{other}") };
        assert_eq!(actual.request.method, method, "{id}: request {index} method");
        assert_eq!(actual.request.url, lossy(&string(need(wanted, "url", b))), "{id}: request {index} url");
        let headers: Vec<(String, String)> = list(need(wanted, "headers", b)).iter()
            .map(|pair| (lossy(&string(&list(pair)[0])), lossy(&string(&list(pair)[1])))).collect();
        assert_eq!(actual.request.headers, headers, "{id}: request {index} headers");
        let body = match need(wanted, "body", b) { Value::Null => Vec::new(), body => lossy(&string(body)).into_bytes() };
        assert_eq!(String::from_utf8_lossy(&actual.request.body), String::from_utf8_lossy(&body), "{id}: request {index} body");
    }
    let cache: Vec<Op> = list(need(expected, "cache", b)).iter().map(|op| {
        let parts = list(op);
        let kind = match lossy(&string(&parts[0])).as_str() { "get" => "get", "set" => "set", other => panic!("{other}") };
        (kind, string(&parts[1]), match &parts[2] { Value::Null => None, value => Some(string(value)) })
    }).collect();
    assert_eq!(ops.len(), cache.len(), "{id}: cache operation count");
    for (index, (actual, wanted)) in ops.iter().zip(&cache).enumerate() {
        assert!(actual == wanted, "{id}: cache operation {index}: {} {} {:?} instead of {} {} {:?}",
            actual.0, lossy(&actual.1), actual.2.as_deref().map(lossy), wanted.0, lossy(&wanted.1), wanted.2.as_deref().map(lossy));
    }
    let engine = get(run, "engine", b).map(string);
    let throws = get(run, "errorMode", b).is_some_and(|mode| lossy(&string(mode)) == "throw");
    let alerts: Vec<Units> = list(need(expected, "alerts", b)).iter().map(string).collect();
    let wanted = need(expected, "outcome", b);
    match outcome {
        Outcome::Returned { text, alert } => {
            let resolved = get(wanted, "resolved", b).unwrap_or_else(|| panic!("{id}: returned {} where TS threw", lossy(&units(&text))));
            assert_eq!(lossy(&units(&text)), lossy(&string(resolved)), "{id}: result");
            assert_eq!(alert.is_some() as usize, alerts.len(), "{id}: alerts");
            if let Some(alert) = alert { same_message(id, &alerts[0], &units(&alert), engine.as_deref()); }
        }
        Outcome::Threw(message) => {
            let thrown = get(wanted, "thrown", b).unwrap_or_else(|| panic!("{id}: threw {} where TS returned", lossy(&units(&message))));
            assert!(alerts.is_empty(), "{id}: alerts");
            let prefix = engine.map(|engine| if engine.is_empty() { engine } else { let mut prefix = utf16(if throws { "Error: " } else { "" }); prefix.extend(engine); prefix });
            same_message(id, &string(thrown), &units(&message), prefix.as_deref());
        }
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
    assert_eq!(entries.len(), results.len());
    for (entry, result) in entries.iter().zip(results) {
        let id = lossy(&string(need(entry, "id", &b)));
        assert_eq!(lossy(&string(need(result, "id", &b))), id);
        let result = need(result, "result", &b);
        assert!(list(need(result, "sleeps", &b)).is_empty(), "{id}: TS waited");
        let ops = Arc::new(Mutex::new(Vec::new()));
        let mut session = Session::new(Box::new(Recording { inner: ByteBudgetCache::new(16 * 1024 * 1024), ops: ops.clone() }));
        let mut replies = list(need(entry, "replies", &b)).iter();
        let mut layers: Vec<&Value> = get(entry, "db", &b).into_iter().collect();
        let outcomes = list(need(result, "runs", &b));
        let runs = list(need(entry, "runs", &b));
        assert_eq!(runs.len(), outcomes.len(), "{id}: runs");
        for (run, expected_run) in runs.iter().zip(outcomes) {
            if let Some(layer) = get(run, "db", &b) { layers.push(layer); }
            let settings = settings(&fixture, &layers, &b);
            let entry_kind = match lossy(&string(need(run, "call", &b))).as_str() {
                "translate" => Entry::Translate,
                "runTranslator" => Entry::RunTranslator { from: text(need(run, "from", &b), &b), target: text(need(run, "target", &b), &b) },
                other => panic!("{other}"),
            };
            let call = Call {
                entry: entry_kind,
                text: text(need(run, "text", &b), &b),
                reverse: flag(need(run, "reverse", &b)),
                live: get(run, "live", &b).is_none_or(flag),
                error_mode: if get(run, "errorMode", &b).is_some_and(|mode| lossy(&string(mode)) == "throw") { ErrorMode::Throw } else { ErrorMode::Alert },
            };
            let mut machine = Translation::new(&settings, call, &b).unwrap_or_else(|error| panic!("{id}: {error:?}"));
            let mut requests = Vec::new();
            let mut parses = list(need(expected_run, "parses", &b)).iter();
            let mut step = machine.start(&mut session, &b).unwrap_or_else(|error| panic!("{id}: {error:?}"));
            let outcome = loop {
                let answer = match step {
                    Step::Need(Need::Http(need)) => {
                        requests.push(need);
                        reply(replies.next().unwrap_or_else(|| panic!("{id}: more requests than replies")), &b)
                    }
                    Step::Need(Need::SelectText { html, selector }) => {
                        let parse = parses.next().unwrap_or_else(|| panic!("{id}: a page TS did not parse"));
                        assert_eq!(lossy(&units(&html)), lossy(&string(need(parse, "html", &b))), "{id}: parsed page");
                        assert_eq!(selector, lossy(&string(need(parse, "selector", &b))), "{id}: selector");
                        Reply::SelectedText(match need(parse, "value", &b) { Value::Null => None, value => Some(text(value, &b)) })
                    }
                    Step::Need(other) => panic!("{id}: unexpected need {other:?}"),
                    Step::Done(outcome) => break outcome,
                };
                step = machine.resume(&mut session, answer, &b).unwrap_or_else(|error| panic!("{id}: {error:?}"));
            };
            assert!(parses.next().is_none(), "{id}: TS parsed a page the machine did not ask for");
            let recorded = std::mem::take(&mut *ops.lock().unwrap());
            check_run(&id, run, expected_run, outcome, recorded, requests, &b);
        }
        assert!(replies.next().is_none(), "{id}: replies left over");
    }
}

#[test]
fn oracle_requests() { replay(REQUESTS); }

#[test]
fn oracle_responses() { replay(RESPONSES); }

fn call(value: &str, b: &Budget) -> Call {
    Call { entry: Entry::Translate, text: Text::from_str(value, b).unwrap(), reverse: false, live: true, error_mode: ErrorMode::Alert }
}

fn first_step(settings: &Settings, value: &str, b: &Budget) -> Result<Step<Outcome>, ServiceError> {
    let mut session = Session::new(Box::new(ByteBudgetCache::new(1024)));
    Translation::new(settings, call(value, b), b)?.start(&mut session, b)
}

// The stored settings decide a decline or a call the machine is not for in the call's first step.
#[test]
fn declines_and_routes_follow_the_stored_settings() {
    let b = budget();
    let fixture = parse(REQUESTS.0, &b);
    let with = |change: &dyn Fn(&mut Settings)| { let mut settings = settings(&fixture, &[], &b); change(&mut settings); settings };
    let declines = [
        (with(&|settings| settings.translator_type = Text::from_str("llm", &b).unwrap()), "translation-llm"),
        (with(&|settings| {
            settings.translator_type = Text::from_str("deeplX", &b).unwrap();
            settings.deeplx_url = Some(Text::from_str("http://[::1]:1188", &b).unwrap());
        }), "translation-url-form"),
    ];
    for (settings, form) in declines {
        // An empty text and a blank chunk return before any service is asked.
        assert!(matches!(first_step(&settings, "", &b), Ok(Step::Done(Outcome::Returned { .. }))), "{form}");
        assert!(matches!(first_step(&settings, " \n\n ", &b), Ok(Step::Done(Outcome::Returned { .. }))), "{form}");
        assert_eq!(first_step(&settings, "Hello", &b).unwrap_err(), ServiceError::Unsupported(form));
    }
    let bergamot = with(&|settings| settings.translator_type = Text::from_str("bergamot", &b).unwrap());
    for value in ["", "Hello"] {
        assert_eq!(first_step(&bergamot, value, &b).unwrap_err(), ServiceError::Protocol("translation-bergamot"), "{value:?}");
    }
}
