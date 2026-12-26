use super::*;
use crate::native_services::tests::{Answer, Received, Server};
use crate::native_services::http::PLUGIN_USER_AGENT;
use crate::native_services::{WireBody, WireNeed, WireReadBody};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use risunest_ir::{json, Text, Value};
use risunest_services::exchange::{Machine, Step};
use serde_json::json;
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use tauri::Manager;

const REQUESTS: (&str, &str) = (
    include_str!("../../../tests/fixtures/rust-core/services/translation/requests.cases.json"),
    include_str!("../../../tests/fixtures/rust-core/services/translation/requests.expected.json"),
);
const RESPONSES: (&str, &str) = (
    include_str!("../../../tests/fixtures/rust-core/services/translation/responses.cases.json"),
    include_str!("../../../tests/fixtures/rust-core/services/translation/responses.expected.json"),
);

fn budget() -> Budget {
    Budget::new(risunest_ir::Limits { max_owned_bytes: 1 << 30, max_json_bytes: 1 << 28, max_text_units: 1 << 28, max_values: 1 << 26, max_depth: 100, max_work: 1 << 40 },
        Arc::new(AtomicBool::new(false))).unwrap()
}

fn get<'a>(value: &'a Value, key: &str, b: &Budget) -> Option<&'a Value> { value.get(key.as_bytes(), b).unwrap() }
fn need<'a>(value: &'a Value, key: &str, b: &Budget) -> &'a Value { get(value, key, b).unwrap_or_else(|| panic!("missing `{key}`")) }
fn list(value: &Value) -> &[Value] { value.array().expect("an array") }
fn text(value: &Value) -> &Text { match value { Value::Text(text) => text, other => panic!("not a string: {other:?}") } }
fn lossy(value: &Value) -> String { String::from_utf16_lossy(&text(value).units().collect::<Vec<u16>>()) }
fn wire(value: &Value) -> WireText { WireText::of(text(value)) }
fn flag(value: &Value) -> bool { match value { Value::Bool(flag) => *flag, other => panic!("not a bool: {other:?}") } }
fn read(value: &WireText) -> String {
    match value { WireText::Text(text) => text.clone(), WireText::Units { u } => String::from_utf16_lossy(u) }
}

fn cache() -> WireCache { WireCache { generation: 0, bytes: 16 << 20 } }

/// A read of the app core cache that writes nothing and tells whether it found an entry.
struct Lookup {
    view: CacheView,
    found: Arc<AtomicBool>,
}

impl TranslationCache for Lookup {
    fn get(&mut self, key: &[u16]) -> Option<Vec<u16>> {
        let value = self.view.get(key);
        self.found.store(value.is_some(), Ordering::Relaxed);
        value
    }

    fn set(&mut self, _key: Vec<u16>, _value: Vec<u16>) {}
}

/// What `translate(text, reverse)` finds in the app core's session cache, read with the machine's own key. The page
/// reads its own cache, which holds the same live translations.
fn cached_in(state: &TranslationState, settings: WireSettings, text: &WireText, reverse: bool, wire: WireCache) -> Option<WireText> {
    state.cache.prepare(&wire);
    let b = budget();
    let text = text.text(&b).unwrap();
    if text.len_units() == 0 {
        return Some(WireText::Text(String::new()));
    }
    let found = Arc::new(AtomicBool::new(false));
    let mut session = Session::new(Box::new(Lookup { view: state.cache.view(), found: found.clone() }));
    let call = Call { entry: Entry::Translate, text, reverse, live: true, error_mode: ErrorMode::Alert };
    match Translation::new(&settings.settings(&b).unwrap(), call, &b).and_then(|mut machine| machine.start(&mut session, &b)) {
        Ok(Step::Done(Outcome::Returned { text, alert: None })) if found.load(Ordering::Relaxed) => Some(WireText::of(&text)),
        _ => None,
    }
}

/// The database after the case's and the runs' assignments, as the page sends it.
fn settings(fixture: &Value, layers: &[&Value], b: &Budget) -> WireSettings {
    let base = need(fixture, "baseDb", b);
    let pick = |name: &str| layers.iter().rev().find_map(|layer| get(layer, name, b)).unwrap_or_else(|| need(base, name, b));
    let deepl = pick("deeplOptions");
    let deeplx = pick("deeplXOptions");
    WireSettings {
        translator_type: wire(pick("translatorType")),
        translator: wire(pick("translator")),
        input_language: wire(pick("translatorInputLanguage")),
        ai_model: wire(pick("aiModel")),
        use_plain_fetch: flag(pick("usePlainFetch")),
        deepl_key: wire(need(deepl, "key", b)),
        deepl_free_api: flag(need(deepl, "freeApi", b)),
        deeplx_url: get(deeplx, "url", b).filter(|url| !matches!(url, Value::Null)).map(wire),
        deeplx_token: wire(need(deeplx, "token", b)),
        experimental_google: flag(pick("useExperimentalGoogleTranslator")),
        user_agent: wire(need(fixture, "userAgent", b)),
    }
}

/// A taped reply: a response, or the message of what `fetch` throws.
enum Taped {
    Respond(u16, Vec<u8>),
    Throw(String),
}

fn taped(entry: &Value, b: &Budget) -> Taped {
    if let Some(message) = get(entry, "throws", b) {
        return Taped::Throw(lossy(message));
    }
    let status = get(entry, "status", b).map_or(200, |status| match status { Value::Number(number) => *number as u16, other => panic!("status {other:?}") });
    let body = match get(entry, "text", b) {
        Some(body) => lossy(body),
        None => {
            let value = get(entry, "json", b).unwrap_or(&Value::Null);
            String::from_utf16_lossy(&json::stringify(value, b).unwrap().unwrap().units().collect::<Vec<u16>>())
        }
    };
    Taped::Respond(status, body.into_bytes())
}

/// A request in the order the case sent it.
enum Sent {
    WebView { url: String, method: &'static str, headers: Vec<(String, String)>, body: Option<String> },
    Native { url: String, received: Received },
}

/// Where a request to `url` goes on the loopback server: its path and query.
fn path(url: &str) -> &str {
    let rest = &url[url.find("://").unwrap() + 3..];
    rest.find('/').map_or("/", |at| &rest[at..])
}

/// The error name of `String(error)`, the part before the first colon.
fn error_name(message: &str) -> &str { &message[..message.find(':').unwrap_or(message.len())] }

fn same_message(id: &str, expected: &str, actual: &str, engine: Option<&str>, native_failure: bool) {
    if native_failure {
        // The native client's error text stands where TS has the text of its plugin.
        let cut = expected.find("TypeError").unwrap_or(expected.len());
        assert!(actual.starts_with(&expected[..cut]), "{id}: {actual} instead of {expected}");
        return;
    }
    match engine {
        None => assert_eq!(actual, expected, "{id}: message"),
        Some(prefix) => {
            assert!(expected.starts_with(prefix) && actual.starts_with(prefix), "{id}: {expected} and {actual} must start with {prefix}");
            assert_eq!(error_name(&actual[prefix.len()..]), error_name(&expected[prefix.len()..]), "{id}: engine error {actual}");
        }
    }
}

/// Runs every case as the TypeScript route runs it: `translate` reads the cache, then runs `runTranslator` natively, and
/// the test answers each WebView need from the case's tape while the loopback server answers the native requests.
fn replay((cases, expected): (&str, &str)) {
    let b = budget();
    let fixture = json::parse_json(cases, &b).unwrap();
    let expected = json::parse_json(expected, &b).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    for (entry, result) in list(need(&fixture, "cases", &b)).iter().zip(list(need(&expected, "cases", &b))) {
        let id = lossy(need(entry, "id", &b));
        assert_eq!(lossy(need(result, "id", &b)), id);
        let result = need(result, "result", &b);
        assert!(list(need(result, "sleeps", &b)).is_empty(), "{id}: TS waited");
        let tape: Arc<Mutex<VecDeque<Taped>>> =
            Arc::new(Mutex::new(list(need(entry, "replies", &b)).iter().map(|reply| taped(reply, &b)).collect()));
        let native_failure = Arc::new(AtomicBool::new(false));
        let server = {
            let (tape, native_failure) = (tape.clone(), native_failure.clone());
            Server::start(move |_| match tape.lock().unwrap().pop_front().expect("more requests than replies") {
                Taped::Respond(status, body) => Answer::Respond { status, body },
                Taped::Throw(_) => {
                    native_failure.store(true, Ordering::Relaxed);
                    Answer::Close
                }
            })
        };
        let resolved = Arc::new(Mutex::new(Vec::new()));
        let http = {
            let (resolved, port) = (resolved.clone(), server.port);
            NativeHttp::resolving(move |url| {
                resolved.lock().unwrap().push(url.to_owned());
                format!("http://127.0.0.1:{port}{}", path(url))
            })
        };
        let state = TranslationState::new(http);
        // The native requests the case has sent so far.
        let mut natives = 0;
        let mut drain = |sent: &mut Vec<Sent>| {
            let urls = resolved.lock().unwrap().clone();
            for (index, request) in server.received().into_iter().enumerate().skip(natives) {
                sent.push(Sent::Native { url: urls[index].clone(), received: request });
                natives = index + 1;
            }
        };
        let mut layers: Vec<&Value> = get(entry, "db", &b).into_iter().collect();
        let runs = list(need(entry, "runs", &b));
        let outcomes = list(need(result, "runs", &b));
        assert_eq!(runs.len(), outcomes.len(), "{id}: runs");
        for (run, wanted) in runs.iter().zip(outcomes) {
            if let Some(layer) = get(run, "db", &b) { layers.push(layer); }
            let settings_of = || settings(&fixture, &layers, &b);
            let call = lossy(need(run, "call", &b));
            let live = get(run, "live", &b).is_none_or(flag);
            let reverse = flag(need(run, "reverse", &b));
            let throws = get(run, "errorMode", &b).is_some_and(|mode| lossy(mode) == "throw");
            let call_text = wire(need(run, "text", &b));
            // `translate` passes the user's language and English, or Japanese for a `novellist` model.
            let (from, target) = match call.as_str() {
                "translate" => {
                    let settings = settings_of();
                    let target = if read(&settings.ai_model).starts_with("novellist") { "ja" } else { "en" };
                    (settings.translator, WireText::Text(target.to_owned()))
                }
                "runTranslator" => (wire(need(run, "from", &b)), wire(need(run, "target", &b))),
                other => panic!("{other}"),
            };
            let mut parses = list(need(wanted, "parses", &b)).iter();
            let mut sent = Vec::new();
            let cached = (call == "translate" && live).then(|| cached_in(&state, settings_of(), &call_text, reverse, cache())).flatten();
            let outcome = match cached {
                Some(hit) => WireOutcome::Returned { returned: hit, alert: None },
                None => {
                    let request = TranslationRequest { settings: settings_of(), text: call_text.clone(), reverse, from, target, live, throws, cache: cache() };
                    let mut response = runtime.block_on(state.start(request));
                    loop {
                        drain(&mut sent);
                        let (session, asked) = match response {
                            ServiceResponse::Done { done } => break done,
                            ServiceResponse::Need { session, need } => (session, need),
                            other => panic!("{id}: {other:?}"),
                        };
                        let reply = match asked {
                            WireNeed::Fetch { url, method, headers, body, read_body, .. } => {
                                let body = body.map(|body| match body { WireBody::Text { text } => text, WireBody::Base64 { .. } => panic!("{id}: a byte body") });
                                // Only `translate_a/single` leaves a refused body unread in TS.
                                assert_eq!(read_body == WireReadBody::WhenOk, url.contains("/translate_a/single?"), "{id}: {url}");
                                sent.push(Sent::WebView { url, method, headers, body });
                                match tape.lock().unwrap().pop_front().expect("more requests than replies") {
                                    Taped::Respond(status, body) => {
                                        let read = read_body == WireReadBody::Always || (200..=299).contains(&status);
                                        WireReply::Response { status, headers: Vec::new(), body: STANDARD.encode(if read { body } else { Vec::new() }) }
                                    }
                                    Taped::Throw(message) => WireReply::Failed { error: WireText::Text(format!("TypeError: {message}")) },
                                }
                            }
                            WireNeed::SelectText { html, selector } => {
                                let parse = parses.next().unwrap_or_else(|| panic!("{id}: a page TS did not parse"));
                                assert_eq!(read(&html), lossy(need(parse, "html", &b)), "{id}: parsed page");
                                assert_eq!(selector, lossy(need(parse, "selector", &b)), "{id}: selector");
                                WireReply::SelectedText { text: match need(parse, "value", &b) { Value::Null => None, value => Some(wire(value)) } }
                            }
                        };
                        response = runtime.block_on(state.resume(session, reply));
                    }
                }
            };
            drain(&mut sent);
            assert!(parses.next().is_none(), "{id}: TS parsed a page the route did not ask for");
            check(&id, run, wanted, &sent, outcome, server.port, native_failure.load(Ordering::Relaxed), &b);
        }
        assert!(tape.lock().unwrap().is_empty(), "{id}: replies left over");
    }
}

#[allow(clippy::too_many_arguments)]
fn check(id: &str, run: &Value, wanted: &Value, sent: &[Sent], outcome: WireOutcome, port: u16, native_failure: bool, b: &Budget) {
    let requests = list(need(wanted, "requests", b));
    assert_eq!(sent.len(), requests.len(), "{id}: request count");
    for (index, (actual, expected)) in sent.iter().zip(requests).enumerate() {
        let url = lossy(need(expected, "url", b));
        let method = lossy(need(expected, "method", b));
        let pairs: Vec<(String, String)> = list(need(expected, "headers", b)).iter().map(|pair| (lossy(&list(pair)[0]), lossy(&list(pair)[1]))).collect();
        let body = match need(expected, "body", b) { Value::Null => None, body => Some(lossy(body)) };
        match (actual, lossy(need(expected, "transport", b)).as_str()) {
            (Sent::WebView { url: sent_url, method: sent_method, headers, body: sent_body }, "webview") => {
                assert_eq!((sent_url, *sent_method), (&url, method.as_str()), "{id}: request {index}");
                assert_eq!(headers, &pairs, "{id}: request {index} headers");
                assert_eq!(sent_body, &body, "{id}: request {index} body");
            }
            (Sent::Native { url: sent_url, received }, "native") => {
                assert_eq!((sent_url, received.method.as_str(), received.target.as_str()), (&url, method.as_str(), path(&url)), "{id}: request {index}");
                assert_eq!(received.body, body.clone().unwrap_or_default().into_bytes(), "{id}: request {index} body");
                // The caller's headers with each character as a byte, and what the client adds as the plugin's does.
                let mut want: BTreeMap<String, Vec<u8>> = BTreeMap::new();
                for (name, value) in &pairs {
                    let bytes: Vec<u8> = value.chars().map(|c| u8::try_from(u32::from(c)).unwrap()).collect();
                    want.entry(name.to_ascii_lowercase())
                        .and_modify(|combined| { combined.extend_from_slice(b", "); combined.extend_from_slice(&bytes); })
                        .or_insert(bytes);
                }
                want.entry("user-agent".to_owned()).or_insert_with(|| PLUGIN_USER_AGENT.as_bytes().to_vec());
                want.entry("accept".to_owned()).or_insert_with(|| b"*/*".to_vec());
                want.insert("host".to_owned(), format!("127.0.0.1:{port}").into_bytes());
                if body.is_some() {
                    want.insert("content-length".to_owned(), received.body.len().to_string().into_bytes());
                }
                let mut got: BTreeMap<String, Vec<u8>> = received.headers.iter().cloned().collect();
                assert_eq!(got.len(), received.headers.len(), "{id}: request {index} repeats a header");
                let decoders = got.remove("accept-encoding").expect("the client offers the codings it decodes");
                assert!(String::from_utf8_lossy(&decoders).contains("gzip"), "{id}: {decoders:?}");
                assert_eq!(got, want, "{id}: request {index} headers");
            }
            (_, transport) => panic!("{id}: request {index} was not sent through {transport}"),
        }
    }
    let engine = get(run, "engine", b).map(lossy);
    let throws = get(run, "errorMode", b).is_some_and(|mode| lossy(mode) == "throw");
    let alerts: Vec<String> = list(need(wanted, "alerts", b)).iter().map(lossy).collect();
    let expected = need(wanted, "outcome", b);
    match outcome {
        WireOutcome::Returned { returned, alert } => {
            let resolved = get(expected, "resolved", b).unwrap_or_else(|| panic!("{id}: returned {} where TS threw", read(&returned)));
            assert_eq!(read(&returned), lossy(resolved), "{id}: result");
            assert_eq!(alert.is_some() as usize, alerts.len(), "{id}: alerts");
            if let Some(alert) = alert { same_message(id, &alerts[0], &read(&alert), engine.as_deref(), native_failure); }
        }
        WireOutcome::Threw { threw } => {
            let thrown = get(expected, "thrown", b).unwrap_or_else(|| panic!("{id}: threw {} where TS returned", read(&threw)));
            assert!(alerts.is_empty(), "{id}: alerts");
            let prefix = engine.map(|engine| if engine.is_empty() { engine } else { format!("{}{engine}", if throws { "Error: " } else { "" }) });
            same_message(id, &lossy(thrown), &read(&threw), prefix.as_deref(), native_failure);
        }
    }
}

#[test]
fn oracle_requests_through_the_route() { replay(REQUESTS); }

#[test]
fn oracle_responses_through_the_route() { replay(RESPONSES); }

fn deeplx(url: &str) -> WireSettings {
    WireSettings {
        translator_type: WireText::Text("deeplX".to_owned()),
        translator: WireText::Text("ko".to_owned()),
        input_language: WireText::Text("auto".to_owned()),
        ai_model: WireText::Text("gpt".to_owned()),
        use_plain_fetch: false,
        deepl_key: WireText::Text(String::new()),
        deepl_free_api: false,
        deeplx_url: Some(WireText::Text(url.to_owned())),
        deeplx_token: WireText::Text(String::new()),
        experimental_google: false,
        user_agent: WireText::Text("Synthetic/1.0".to_owned()),
    }
}

fn start(state: &TranslationState, text: &str, generation: u64) -> TranslationResponse {
    let request = TranslationRequest {
        settings: deeplx("http://127.0.0.1:1188"), text: WireText::Text(text.to_owned()), reverse: false,
        from: WireText::Text("ko".to_owned()), target: WireText::Text("en".to_owned()), live: true, throws: false,
        cache: WireCache { generation, bytes: 1 << 20 },
    };
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(state.start(request))
}

fn resume(state: &TranslationState, session: u32, data: &str) -> TranslationResponse {
    let body = STANDARD.encode(serde_json::to_vec(&json!({ "data": data })).unwrap());
    let reply = WireReply::Response { status: 200, headers: Vec::new(), body };
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(state.resume(session, reply))
}

fn cached(state: &TranslationState, text: &str, reverse: bool, generation: u64) -> Option<WireText> {
    cached_in(state, deeplx("http://127.0.0.1:1188"), &WireText::Text(text.to_owned()), reverse, WireCache { generation, bytes: 1 << 20 })
}

fn translated(state: &TranslationState, text: &str, data: &str, generation: u64) {
    let ServiceResponse::Need { session, .. } = start(state, text, generation) else { panic!("no need") };
    let done = resume(state, session, data);
    assert_eq!(done, ServiceResponse::Done { done: WireOutcome::Returned { returned: WireText::Text(data.to_owned()), alert: None } });
}

#[test]
fn the_session_cache_lives_until_the_page_drops_it() {
    let state = TranslationState::default();
    assert_eq!(cached(&state, "", false, 0), Some(WireText::Text(String::new())));
    assert_eq!(cached(&state, "Hello", false, 0), None);
    translated(&state, "Hello", "안녕", 0);
    assert_eq!(cached(&state, "Hello", false, 0), Some(WireText::Text("안녕".to_owned())));
    assert_eq!(cached(&state, "안녕", true, 0), Some(WireText::Text("Hello".to_owned())));
    // A lookup writes nothing: a text whose lines are all kept is not remembered.
    assert_eq!(cached(&state, "\n", false, 0), None);
    assert_eq!(cached(&state, "\n", false, 0), None);
    // A call of an earlier generation keeps the cache; a new generation drops it.
    assert_eq!(cached(&state, "Hello", false, 0), Some(WireText::Text("안녕".to_owned())));
    assert_eq!(cached(&state, "Hello", false, 1), None);
    translated(&state, "Hello", "반가워", 1);
    assert_eq!(cached(&state, "Hello", false, 1), Some(WireText::Text("반가워".to_owned())));
    state.reset();
    assert_eq!(cached(&state, "Hello", false, 0), None);
}

#[test]
fn a_page_start_ends_the_sessions_and_drops_the_cache() {
    let app = crate::test_app::mock_app();
    app.manage(TranslationState::default());
    let state = app.state::<TranslationState>();
    translated(&state, "Hello", "안녕", 0);
    let ServiceResponse::Need { session, .. } = start(&state, "Waiting", 0) else { panic!("no need") };
    let ServiceResponse::Need { session: later, .. } = start(&state, "Waiting too", 0) else { panic!("no need") };
    let stopped_rules = crate::render_display_regex::display_limits();
    crate::reset_renderer_sessions(app.handle());
    assert!(!std::sync::Arc::ptr_eq(&stopped_rules, &crate::render_display_regex::display_limits()));
    assert_eq!(resume(&state, session, "late"), ServiceResponse::Failed { failed: "services-session" });
    assert_eq!(cached(&state, "Hello", false, 0), None);

    // The commands log a failure by its code alone, never the text, the reply or the URL.
    let local = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let logged = |command: &str| crate::native_log::global_state().tail(None).into_iter().rev()
        .find(|entry| entry.message.starts_with(&format!("{command} failed:")))
        .map(|entry| (entry.level, entry.message.split(" at=").next().unwrap().to_owned()));
    let reply = WireReply::Response { status: 200, headers: Vec::new(), body: STANDARD.encode(br#"{"data":"late"}"#) };
    assert_eq!(local.block_on(translation_resume(app.state(), later, reply)), Ok(ServiceResponse::Failed { failed: "services-session" }));
    assert_eq!(logged("translation_resume"), Some(("warn".to_owned(), "translation_resume failed: code=services-session".to_owned())));
    // Every platform's page start resets the per-document sessions.
    let source = include_str!("../lib.rs");
    let handlers: Vec<&str> = source.split(".on_page_load(").skip(1).collect();
    assert!(!handlers.is_empty());
    for handler in handlers {
        let body = &handler[..handler.find("});").unwrap_or(handler.len())];
        assert!(body.contains("reset_renderer_sessions(webview.app_handle());"), "{body}");
    }
    assert!(source.contains(".manage(native_services::translation::TranslationState::default())"));
}

fn google() -> WireSettings {
    WireSettings { translator_type: WireText::Text("google".to_owned()), deeplx_url: None, ..deeplx("") }
}

fn begin(state: &TranslationState, settings: WireSettings, text: &str) -> (u32, String) {
    let request = TranslationRequest {
        settings, text: WireText::Text(text.to_owned()), reverse: false, from: WireText::Text("ko".to_owned()),
        target: WireText::Text("en".to_owned()), live: true, throws: false, cache: WireCache { generation: 0, bytes: 1 << 20 },
    };
    match tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(state.start(request)) {
        ServiceResponse::Need { session, need: WireNeed::Fetch { url, .. } } => (session, url),
        other => panic!("no fetch: {other:?}"),
    }
}

fn reply(state: &TranslationState, session: u32, status: u16, body: &str) -> TranslationResponse {
    let reply = WireReply::Response { status, headers: Vec::new(), body: STANDARD.encode(body) };
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(state.resume(session, reply))
}

fn returned(text: &str) -> TranslationResponse {
    ServiceResponse::Done { done: WireOutcome::Returned { returned: WireText::Text(text.to_owned()), alert: None } }
}

// Sessions that run at once share one context, as the TS module's calls share its variables: the Google client that
// answered last and the session cache.
#[test]
fn interleaved_sessions_share_the_google_client_and_the_cache() {
    let server = Server::start(|_| Answer::Respond { status: 429, body: b"refused".to_vec() });
    let port = server.port;
    let state = TranslationState::new(NativeHttp::resolving(move |url| format!("http://127.0.0.1:{port}{}", path(url))));
    let client = |url: &str| url.split("client=").nth(1).unwrap().split('&').next().unwrap().to_owned();
    let (alpha, first) = begin(&state, google(), "Alpha");
    let (beta, second) = begin(&state, google(), "Beta");
    assert_eq!((client(&first), client(&second)), ("dict-chrome-ex".to_owned(), "dict-chrome-ex".to_owned()));
    // The WebView is refused, then the native leg, so the next client is asked.
    let ServiceResponse::Need { need: WireNeed::Fetch { url, .. }, .. } = reply(&state, alpha, 429, "") else { panic!("no next client") };
    assert_eq!(client(&url), "at");
    assert_eq!(server.received().iter().map(|request| client(&request.target)).collect::<Vec<_>>(), ["dict-chrome-ex"]);
    assert_eq!(reply(&state, alpha, 200, r#"[[["알파","Alpha"]]]"#), returned("알파"));
    let (_, third) = begin(&state, google(), "Gamma");
    assert_eq!(client(&third), "at");
    assert_eq!(reply(&state, beta, 200, r#"[[["베타","Beta"]]]"#), returned("베타"));
    let (_, fourth) = begin(&state, google(), "Delta");
    assert_eq!(client(&fourth), "dict-chrome-ex");
    for (text, translation) in [("Alpha", "알파"), ("Beta", "베타")] {
        let found = cached_in(&state, google(), &WireText::Text(text.to_owned()), false, WireCache { generation: 0, bytes: 1 << 20 });
        assert_eq!(found, Some(WireText::Text(translation.to_owned())));
    }
}

// The shapes `src/ts/translator/nativeTranslation.ts` sends and reads.
#[test]
fn the_wire_matches_the_route() {
    let settings = json!({
        "translatorType": "deeplX", "translator": "ko", "inputLanguage": "auto", "aiModel": "gpt", "usePlainFetch": false,
        "deeplKey": "", "deeplFreeApi": false, "deeplxUrl": null, "deeplxToken": "", "experimentalGoogle": false, "userAgent": "Synthetic/1.0",
    });
    let request: TranslationRequest = serde_json::from_value(json!({
        "settings": settings, "text": { "u": [0xd800, 0x41] }, "reverse": true, "from": "ko", "target": "en", "live": false, "throws": true,
        "cache": { "generation": 3, "bytes": 4194304 },
    })).unwrap();
    assert_eq!((request.text, request.settings.deeplx_url, request.live, request.throws, request.cache.generation), (WireText::Units { u: vec![0xd800, 0x41] }, None, false, true, 3));
    // Every settings string takes UTF-16 units, which is how the page sends one with an isolated surrogate; as a JSON
    // string it would not deserialize.
    let b = budget();
    let fields: [(&str, fn(&Settings) -> Vec<u16>); 8] = [
        ("translatorType", |settings| settings.translator_type.units().collect()),
        ("translator", |settings| settings.translator.units().collect()),
        ("inputLanguage", |settings| settings.input_language.units().collect()),
        ("aiModel", |settings| settings.ai_model.units().collect()),
        ("deeplKey", |settings| settings.deepl_key.units().collect()),
        ("deeplxUrl", |settings| settings.deeplx_url.as_ref().unwrap().units().collect()),
        ("deeplxToken", |settings| settings.deeplx_token.units().collect()),
        ("userAgent", |settings| settings.user_agent.units().collect()),
    ];
    for (key, field) in fields {
        let mut lone = settings.clone();
        lone[key] = json!({ "u": [0x41, 0xdc00] });
        let wire: WireSettings = serde_json::from_value(lone).unwrap_or_else(|error| panic!("{key}: {error}"));
        assert_eq!(field(&wire.settings(&b).unwrap()), [0x41, 0xdc00], "{key}");
        let raw = serde_json::to_string(&settings).unwrap().replacen(&format!("\"{key}\":"), &format!("\"{key}\":\"\\udc00\",\"_\":"), 1);
        assert!(serde_json::from_str::<WireSettings>(&raw).is_err(), "{key}");
    }
    let state = TranslationState::default();
    let response = serde_json::to_value(start(&state, "Hello", 0)).unwrap();
    assert_eq!(response, json!({ "session": 1, "need": {
        "kind": "fetch", "url": "http://127.0.0.1:1188/translate", "method": "POST", "headers": [["Content-Type", "application/json"]],
        "body": { "text": "{\"text\":\"Hello\",\"target_lang\":\"KO\",\"source_lang\":\"EN\"}" }, "maxResponseBytes": CAPS.response_bytes,
        "readBody": "always",
    } }));
    let reply: WireReply = serde_json::from_value(json!({ "kind": "failed", "error": "TypeError: Failed to fetch" })).unwrap();
    let done = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(state.resume(1, reply));
    assert_eq!(serde_json::to_value(done).unwrap(), json!({ "done": { "returned": "Hello", "alert": "ERR::DeepLX API ErrorTypeError: Failed to fetch" } }));
    for reply in [json!({ "kind": "response", "status": 200, "headers": [["content-type", "text/html"]], "body": "" }), json!({ "kind": "selectedText", "text": null })] {
        serde_json::from_value::<WireReply>(reply).unwrap();
    }
    let page = WireNeed::SelectText { html: WireText::Text("<p>".to_owned()), selector: ".result-container" };
    assert_eq!(serde_json::to_value(page).unwrap(), json!({ "kind": "selectText", "html": "<p>", "selector": ".result-container" }));
    assert_eq!(serde_json::to_value(WireReadBody::WhenOk).unwrap(), json!("whenOk"));
    for (response, wire) in [
        (TranslationResponse::Declined { declined: "translation-llm" }, json!({ "declined": "translation-llm" })),
        (TranslationResponse::Failed { failed: "services-cancelled" }, json!({ "failed": "services-cancelled" })),
        (TranslationResponse::Done { done: WireOutcome::Threw { threw: WireText::Text("Error: ERR::x".to_owned()) } }, json!({ "done": { "threw": "Error: ERR::x" } })),
    ] {
        assert_eq!(serde_json::to_value(response).unwrap(), wire);
    }
    // The page runs fewer translations at once than the app core keeps sessions, so the decline stays a last guard.
    let route = include_str!("../../../src/ts/translator/nativeTranslation.ts");
    let at_once: usize = route.split("const NATIVE_TRANSLATIONS_AT_ONCE = ").nth(1)
        .and_then(|rest| rest.split(|character: char| !character.is_ascii_digit()).next()?.parse().ok()).expect("the page's limit");
    assert!(at_once < CAPS.sessions, "{at_once}");
}
