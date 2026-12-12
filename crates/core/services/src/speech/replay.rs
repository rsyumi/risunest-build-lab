//! Replays the speech oracle (`benchmarks/rust-core-oracles/services-speech.oracle.test.ts`). Each `sayTTS` case runs
//! from the text [`prepare`] gives, through the recorded preprocessor hook, on a fresh session, answered from the case's
//! tape; it is checked against the requests, waits, asset reads, cache operations, alerts and playback TypeScript
//! recorded, a playback failure being the alert the caller raises with [`Playback::failure_prefix`]. Each voice list
//! is checked against what the function returned or threw. A message the cases mark as ending in engine text matches
//! up to the error name. A row whose native result the stored-value rule changes carries its native expectation in
//! [`STORED_RULE`].
//!
//! [`Playback::failure_prefix`]: super::Playback::failure_prefix

use super::{prepare, Outcome, Session, Settings, Speech, VoiceList, VoiceOutcome, VoiceSettings, Voices, Waiting};
use crate::exchange::{HttpNeed, HttpResponse, Machine, Need, Reply, ServiceError, Step, Transport};
use crate::js::{lossy, units, utf16, Units};
use crate::translation::{self, ByteBudgetCache, TranslationCache};
use risunest_ir::chat::copy_value;
use risunest_ir::provider::HttpMethod;
use risunest_ir::{json, Budget, Limits, Text, Value};
use sha2::{Digest, Sha256};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

const SAY: (&[u8], &[u8]) = (
    include_bytes!("../../../../../tests/fixtures/rust-core/services/speech/say.cases.json"),
    include_bytes!("../../../../../tests/fixtures/rust-core/services/speech/say.expected.json"),
);
const VOICES: (&[u8], &[u8]) = (
    include_bytes!("../../../../../tests/fixtures/rust-core/services/speech/voices.cases.json"),
    include_bytes!("../../../../../tests/fixtures/rust-core/services/speech/voices.expected.json"),
);

/// Requests whose URL differs from the TypeScript observation by the stored-value rule: the case, the request, the
/// recorded text and the native text. A missing `naittsConfig.version` reads as empty text where TypeScript writes
/// `undefined`.
const STORED_RULE: &[(&str, usize, &str, &str)] = &[("novelai-version-missing", 0, "&version=undefined", "&version=")];

fn budget() -> Budget { owned_budget(1 << 30) }

/// A budget whose only tight limit is `max_owned_bytes`.
fn owned_budget(max_owned_bytes: usize) -> Budget {
    Budget::new(Limits { max_owned_bytes, max_json_bytes: 1 << 28, max_text_units: 1 << 28, max_values: 1 << 26, max_depth: 100, max_work: 1 << 40 },
        Arc::new(AtomicBool::new(false))).unwrap()
}

/// The `max_response_bytes` a request of the outstanding need accepts: JSON for the translation, the VOICEVOX query and
/// the GPT-SoVITS path, audio for the rest.
fn bound(waiting: &Waiting) -> u64 {
    match waiting {
        Waiting::Translation(_) | Waiting::VoxQuery | Waiting::GptPath { .. } => 16 << 20,
        Waiting::Eleven | Waiting::VoxSynthesis | Waiting::OpenAi | Waiting::NovelAi | Waiting::HfInference | Waiting::GptSpeech | Waiting::Fish => 256 << 20,
        Waiting::Nothing | Waiting::HfWait | Waiting::GptAsset | Waiting::Finished => panic!("no request is outstanding"),
    }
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
fn number(value: &Value) -> f64 { match value { Value::Number(number) => *number, other => panic!("not a number: {other:?}") } }

fn from_base64(data: &str) -> Vec<u8> {
    let digit = |byte: u8| -> u32 {
        (match byte { b'A'..=b'Z' => byte - b'A', b'a'..=b'z' => byte - b'a' + 26, b'0'..=b'9' => byte - b'0' + 52, b'+' => 62, b'/' => 63, other => panic!("{other}") }).into()
    };
    let mut bytes = Vec::new();
    for chunk in data.as_bytes().chunks(4) {
        let digits: Vec<u32> = chunk.iter().filter(|&&byte| byte != b'=').map(|&byte| digit(byte)).collect();
        let triple = digits.iter().enumerate().fold(0u32, |triple, (index, digit)| triple | digit << (18 - 6 * index));
        bytes.extend(triple.to_be_bytes()[1..digits.len()].iter());
    }
    bytes
}

/// A field of `{ ...base, ...layer }` with the `unset` fields deleted; `Undefined` where it has none.
fn field(base: &Value, layer: Option<&Value>, unset: &[String], name: &str, b: &Budget) -> Value {
    if unset.iter().any(|unset| unset == name) { return Value::Undefined; }
    layer.and_then(|layer| get(layer, name, b)).or_else(|| get(base, name, b)).map_or(Value::Undefined, |value| copy_value(value, 0, b).unwrap())
}

fn translation_settings(fixture: &Value, db: Option<&Value>, b: &Budget) -> translation::Settings {
    let base = need(fixture, "baseDb", b);
    let pick = |name: &str| db.and_then(|db| get(db, name, b)).unwrap_or_else(|| need(base, name, b));
    let deepl = pick("deeplOptions");
    let deeplx = pick("deeplXOptions");
    translation::Settings {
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

fn unset(entry: &Value, b: &Budget) -> Vec<String> {
    get(entry, "unset", b).map(|unset| list(unset).iter().map(|name| lossy(&string(name))).collect()).unwrap_or_default()
}

/// The settings of a `say` case: its character fields over `baseCharacter`, its database fields over `baseDb`.
fn speech_settings(fixture: &Value, entry: &Value, b: &Budget) -> Settings {
    let unset = unset(entry, b);
    let character = |name: &str| field(need(fixture, "baseCharacter", b), get(entry, "character", b), &unset, name, b);
    let db = get(entry, "db", b);
    let database = |name: &str| field(need(fixture, "baseDb", b), db, &[], name, b);
    Settings {
        mode: character("ttsMode"),
        speech: character("ttsSpeech"),
        voicevox: character("voicevoxConfig"),
        openai: character("oaiTTSConfig"),
        openai_voice: character("oaiVoice"),
        novelai: character("naittsConfig"),
        huggingface: character("hfTTS"),
        gpt_sovits: character("gptSoVitsConfig"),
        fish_speech: character("fishSpeechConfig"),
        eleven_labs_key: database("elevenLabKey"),
        voicevox_url: database("voicevoxUrl"),
        openai_key: database("openAIKey"),
        novelai_key: database("NAIApiKey"),
        huggingface_key: database("huggingfaceKey"),
        fish_speech_key: database("fishSpeechKey"),
        http_error: text(need(fixture, "httpError", b), b),
        translation: translation_settings(fixture, db, b),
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
    let status = get(entry, "status", b).map_or(200, |status| number(status) as u16);
    let headers = get(entry, "headers", b).map(|headers| list(headers).iter()
        .map(|pair| (lossy(&string(&list(pair)[0])), lossy(&string(&list(pair)[1])))).collect()).unwrap_or_default();
    let body = if let Some(bytes) = get(entry, "bytes", b) {
        from_base64(&lossy(&string(bytes)))
    } else if let Some(body) = get(entry, "text", b) {
        lossy(&string(body)).into_bytes()
    } else {
        lossy(&units(&json::stringify(get(entry, "json", b).unwrap_or(&Value::Null), b).unwrap().unwrap())).into_bytes()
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

/// Checks the requests, each against the `max_response_bytes` in `bounds`, and returns how many [`STORED_RULE`] entries
/// applied.
fn check_requests(id: &str, requests: &[HttpNeed], bounds: &[u64], expected: &Value, b: &Budget) -> usize {
    let sent = list(need(expected, "requests", b));
    assert_eq!(requests.len(), sent.len(), "{id}: request count");
    let mut applied = 0;
    for (index, (actual, wanted)) in requests.iter().zip(sent).enumerate() {
        assert_eq!(actual.max_response_bytes, bounds[index], "{id}: request {index} max_response_bytes");
        let transport = match lossy(&string(need(wanted, "transport", b))).as_str() { "webview" => Transport::WebView, "native" => Transport::Native, other => panic!("{other}") };
        assert_eq!(actual.transport, transport, "{id}: request {index} transport");
        let method = match lossy(&string(need(wanted, "method", b))).as_str() { "POST" => HttpMethod::Post, "GET" => HttpMethod::Get, other => panic!("{other}") };
        assert_eq!(actual.request.method, method, "{id}: request {index} method");
        let mut url = lossy(&string(need(wanted, "url", b)));
        for (case, request, recorded, native) in STORED_RULE {
            if *case == id && *request == index {
                assert!(url.contains(recorded), "{id}: TypeScript no longer sends {recorded}");
                url = url.replacen(recorded, native, 1);
                applied += 1;
            }
        }
        assert_eq!(actual.request.url, url, "{id}: request {index} url");
        let headers: Vec<(String, String)> = list(need(wanted, "headers", b)).iter()
            .map(|pair| (lossy(&string(&list(pair)[0])), lossy(&string(&list(pair)[1])))).collect();
        assert_eq!(actual.request.headers, headers, "{id}: request {index} headers");
        let body = match need(wanted, "body", b) { Value::Null => Vec::new(), body => lossy(&string(body)).into_bytes() };
        assert_eq!(String::from_utf8_lossy(&actual.request.body), String::from_utf8_lossy(&body), "{id}: request {index} body");
        assert_eq!(actual.request.body, body, "{id}: request {index} body bytes");
    }
    applied
}

fn check_cache(id: &str, ops: Vec<Op>, expected: &Value, b: &Budget) {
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
}

fn check_outcome(id: &str, entry: &Value, expected: &Value, outcome: Outcome, b: &Budget) {
    let mut alerts: Vec<Units> = outcome.alerts.iter().map(units).collect();
    let decode_fails = get(entry, "decode", b).is_some_and(|decode| lossy(&string(decode)) == "fail");
    if let Some(playback) = outcome.playback.as_ref().filter(|_| decode_fails) {
        let mut alert = units(&playback.failure_prefix);
        alert.extend(utf16("EncodingError: Unable to decode audio data"));
        alerts.push(alert);
    }
    let wanted: Vec<Units> = list(need(expected, "alerts", b)).iter().map(string).collect();
    assert_eq!(alerts.len(), wanted.len(), "{id}: alerts {:?}", alerts.iter().map(|alert| lossy(alert)).collect::<Vec<_>>());
    let engine = get(entry, "engine", b).map(string);
    for (index, (actual, wanted)) in alerts.iter().zip(&wanted).enumerate() {
        let engine = if index + 1 == alerts.len() { engine.as_deref() } else { None };
        same_message(id, wanted, actual, engine);
    }
    let played = list(need(expected, "playbacks", b));
    assert_eq!(played.len(), usize::from(outcome.playback.is_some()), "{id}: playbacks");
    if let (Some(playback), Some(wanted)) = (outcome.playback, played.first()) {
        assert_eq!(lossy(&units(&playback.mime)), lossy(&string(need(wanted, "mime", b))), "{id}: mime");
        assert_eq!(playback.audio, from_base64(&lossy(&string(need(wanted, "audio", b)))), "{id}: audio");
        let gain = match need(wanted, "gain", b) { Value::Null => None, gain => Some(number(gain)) };
        assert_eq!(playback.gain, gain, "{id}: gain");
    }
}

fn digest_matches(cases: &[u8], expected: &Value, b: &Budget) {
    let digest: String = Sha256::digest(cases).iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(lossy(&string(need(expected, "fixtureSha256", b))), digest, "the expectations were generated from other fixtures");
}

/// What a `say` run did. `outcome` is `None` where the replies ran out; `translation_requests` counts the requests the
/// embedded translation sent, and `spoken` is the text the machine held at the end.
struct Run {
    requests: Vec<HttpNeed>,
    /// The `max_response_bytes` each request's kind calls for.
    bounds: Vec<u64>,
    translation_requests: usize,
    waits: Vec<f64>,
    reads: Vec<String>,
    ops: Vec<Op>,
    outcome: Option<Outcome>,
    replies_left: usize,
    spoken: Units,
}

/// Runs a `say` case from its prepared and hooked text (`None` where `sayTTS` returns before any mode runs), with the
/// caller's translation when `translated` is given, answering from `replies`.
fn run_say(id: &str, fixture: &Value, entry: &Value, spoken: Option<Text>, translated: Option<&Text>, replies: &[Value], b: &Budget) -> Run {
    let ops = Arc::new(Mutex::new(Vec::new()));
    let mut session = Session::new(Box::new(Recording { inner: ByteBudgetCache::new(16 * 1024 * 1024), ops: ops.clone() }));
    let mut replies = replies.iter();
    let mut run = Run {
        requests: Vec::new(),
        bounds: Vec::new(),
        translation_requests: 0,
        waits: Vec::new(),
        reads: Vec::new(),
        ops: Vec::new(),
        outcome: Some(Outcome { alerts: Vec::new(), playback: None, translations: Vec::new() }),
        replies_left: 0,
        spoken: Vec::new(),
    };
    if let Some(spoken) = spoken {
        let mut machine = Speech::new(speech_settings(fixture, entry, b), &spoken, b).unwrap_or_else(|error| panic!("{id}: {error:?}"))
            .record_translations(1 << 20);
        if let Some(translated) = translated { machine = machine.with_translation(translated, b).unwrap(); }
        let mut step = machine.start(&mut session, b).unwrap_or_else(|error| panic!("{id}: {error:?}"));
        run.outcome = loop {
            let answer = match step {
                Step::Need(Need::Http(need)) => {
                    if matches!(machine.waiting, Waiting::Translation(_)) { run.translation_requests += 1; }
                    run.bounds.push(bound(&machine.waiting));
                    run.requests.push(need);
                    match replies.next() {
                        Some(entry) => reply(entry, b),
                        None => break None,
                    }
                }
                Step::Need(Need::Wait { ms }) => {
                    run.waits.push(ms);
                    Reply::Waited
                }
                Step::Need(Need::ReadAsset(asset)) => {
                    let key = lossy(&units(&asset.0));
                    run.reads.push(key.clone());
                    match get(entry, "assets", b).and_then(|assets| get(assets, &key, b)) {
                        Some(data) => Reply::Asset(from_base64(&lossy(&string(data)))),
                        None => Reply::Failed { error: Text::from_str(&format!("Error: Missing asset: {key}"), b).unwrap() },
                    }
                }
                Step::Need(other) => panic!("{id}: unexpected need {other:?}"),
                Step::Done(outcome) => break Some(outcome),
            };
            step = machine.resume(&mut session, answer, b).unwrap_or_else(|error| panic!("{id}: {error:?}"));
        };
        run.spoken = machine.text.clone();
    }
    run.replies_left = replies.count();
    run.ops = std::mem::take(&mut *ops.lock().unwrap());
    run
}

/// The text `sayTTS` hands to the preprocessor hooks for a case.
fn prepared(fixture: &Value, entry: &Value, b: &Budget) -> Option<Text> {
    let quoted = field(need(fixture, "baseCharacter", b), get(entry, "character", b), &unset(entry, b), "ttsReadOnlyQuoted", b);
    prepare(&text(need(entry, "text", b), b), &quoted, b).unwrap()
}

#[test]
fn oracle_say() {
    let b = budget();
    let fixture = parse(SAY.0, &b);
    let expected = parse(SAY.1, &b);
    digest_matches(SAY.0, &expected, &b);
    let entries = list(need(&fixture, "cases", &b));
    let results = list(need(&expected, "cases", &b));
    assert_eq!((entries.len(), results.len()), (136, 136), "say case count");
    let mut applied = 0;
    for (entry, result) in entries.iter().zip(results) {
        let id = lossy(&string(need(entry, "id", &b)));
        assert_eq!(lossy(&string(need(result, "id", &b))), id);
        let result = need(result, "result", &b);
        let prepared = prepared(&fixture, entry, &b);
        match (need(result, "hookText", &b), &prepared) {
            (Value::Null, None) => {}
            (Value::Text(wanted), Some(prepared)) => assert_eq!(lossy(&units(prepared)), lossy(&units(wanted)), "{id}: prepared text"),
            (wanted, prepared) => panic!("{id}: prepared {prepared:?} where TypeScript gave {wanted:?}"),
        }
        let hook = get(entry, "hook", &b);
        let spoken = match prepared {
            Some(_) if hook.and_then(|hook| get(hook, "skip", &b)).is_some_and(flag) => None,
            Some(prepared) => Some(hook.and_then(|hook| get(hook, "text", &b)).map_or(prepared, |hooked| text(hooked, &b))),
            None => None,
        };
        let run = run_say(&id, &fixture, entry, spoken, None, list(need(entry, "replies", &b)), &b);
        assert_eq!(run.replies_left, 0, "{id}: replies left over");
        applied += check_requests(&id, &run.requests, &run.bounds, result, &b);
        let sleeps: Vec<f64> = list(need(result, "sleeps", &b)).iter().map(number).collect();
        assert_eq!(run.waits, sleeps, "{id}: waits");
        let assets: Vec<String> = list(need(result, "assets", &b)).iter().map(|asset| lossy(&string(asset))).collect();
        assert_eq!(run.reads, assets, "{id}: asset reads");
        check_cache(&id, run.ops, result, &b);
        check_outcome(&id, entry, result, run.outcome.unwrap_or_else(|| panic!("{id}: more requests than replies")), &b);
    }
    assert_eq!(applied, STORED_RULE.len(), "every stored-value row applies");
}

// A caller that translated in the WebView hands the text over: the requests and the outcome are those of the recorded
// case whose embedded translation gave that text, less the translation's own requests.
#[test]
fn supplied_translation_replaces_the_embedded_one() {
    let b = budget();
    let fixture = parse(SAY.0, &b);
    let entries = list(need(&fixture, "cases", &b));
    let sent = |run: &Run, skip: usize| run.requests[skip..].iter()
        .map(|need| (need.transport, need.request.method, need.request.url.clone(), need.request.headers.clone(), need.request.body.clone(), need.max_response_bytes))
        .collect::<Vec<_>>();
    let outcome = |run: &Run| run.outcome.as_ref().map(|outcome| (
        outcome.alerts.iter().map(|alert| lossy(&units(alert))).collect::<Vec<_>>(),
        outcome.playback.as_ref().map(|playback| (playback.audio.clone(), lossy(&units(&playback.mime)), playback.gain, lossy(&units(&playback.failure_prefix)))),
    ));
    for id in ["vox-basic", "hf-translates"] {
        let entry = entries.iter().find(|entry| lossy(&string(need(entry, "id", &b))) == id).unwrap();
        let replies = list(need(entry, "replies", &b));
        let recorded = run_say(id, &fixture, entry, prepared(&fixture, entry, &b), None, replies, &b);
        let skip = recorded.translation_requests;
        assert!(skip > 0 && recorded.outcome.is_some() && recorded.replies_left == 0, "{id}: the recorded case translates");
        let translated = Text::from_units(&recorded.spoken, &b).unwrap();
        let translations = &recorded.outcome.as_ref().unwrap().translations;
        assert_eq!(translations.len(), 1, "{id}");
        assert!(translations[0].0.equals(&prepared(&fixture, entry, &b).unwrap()), "{id}");
        assert!(translations[0].1.equals(&translated), "{id}");
        let supplied = run_say(id, &fixture, entry, prepared(&fixture, entry, &b), Some(&translated), &replies[skip..], &b);
        assert!(supplied.outcome.as_ref().unwrap().translations.is_empty(), "{id}");
        assert_eq!(sent(&supplied, 0), sent(&recorded, skip), "{id}: requests");
        assert!(supplied.ops.is_empty(), "{id}: the translation cache is not read");
        assert_eq!(supplied.replies_left, 0, "{id}: replies left over");
        assert_eq!(outcome(&supplied), outcome(&recorded), "{id}: outcome");
    }
}

/// `actual` against the value TypeScript returned, with `undefined` written as `{ "$undefined": true }`.
fn same_value(id: &str, actual: &Value, expected: &Value, b: &Budget) {
    if get(expected, "$undefined", b).is_some() {
        assert!(matches!(actual, Value::Undefined), "{id}: {actual:?} where TypeScript returned undefined");
        return;
    }
    match (actual, expected) {
        (Value::Null, Value::Null) => {}
        (Value::Bool(actual), Value::Bool(expected)) => assert_eq!(actual, expected, "{id}"),
        (Value::Number(actual), Value::Number(expected)) => assert_eq!(actual, expected, "{id}"),
        (Value::Text(actual), Value::Text(expected)) => assert_eq!(lossy(&units(actual)), lossy(&units(expected)), "{id}"),
        (Value::Array(actual), Value::Array(expected)) => {
            assert_eq!(actual.as_slice().len(), expected.as_slice().len(), "{id}: length");
            for (actual, expected) in actual.as_slice().iter().zip(expected.as_slice()) { same_value(id, actual, expected, b); }
        }
        (Value::Object(actual), Value::Object(expected)) => {
            assert_eq!(actual.as_slice().len(), expected.as_slice().len(), "{id}: members");
            for ((name, actual), (wanted, expected)) in actual.as_slice().iter().zip(expected.as_slice()) {
                assert_eq!(lossy(&units(name)), lossy(&units(wanted)), "{id}: member order");
                same_value(id, actual, expected, b);
            }
        }
        (actual, expected) => panic!("{id}: {actual:?} where TypeScript returned {expected:?}"),
    }
}

fn voice_settings(fixture: &Value, db: Option<&Value>, b: &Budget) -> VoiceSettings {
    let database = |name: &str| field(need(fixture, "baseDb", b), db, &[], name, b);
    VoiceSettings { eleven_labs_key: database("elevenLabKey"), voicevox_url: database("voicevoxUrl"), fish_speech_key: database("fishSpeechKey") }
}

fn run_list(list_kind: Voices, settings: VoiceSettings, replies: &mut dyn Iterator<Item = Reply>, b: &Budget) -> (Vec<HttpNeed>, VoiceOutcome) {
    let mut machine = VoiceList::new(list_kind, settings);
    let mut requests = Vec::new();
    let mut step = machine.start(&mut (), b).unwrap();
    loop {
        match step {
            Step::Need(Need::Http(need)) => {
                requests.push(need);
                step = machine.resume(&mut (), replies.next().expect("a reply"), b).unwrap();
            }
            Step::Need(other) => panic!("unexpected need {other:?}"),
            Step::Done(outcome) => return (requests, outcome),
        }
    }
}

#[test]
fn oracle_voices() {
    let b = budget();
    let fixture = parse(VOICES.0, &b);
    let expected = parse(VOICES.1, &b);
    digest_matches(VOICES.0, &expected, &b);
    let entries = list(need(&fixture, "cases", &b));
    let results = list(need(&expected, "cases", &b));
    assert_eq!((entries.len(), results.len()), (23, 23), "voices case count");
    for (entry, result) in entries.iter().zip(results) {
        let id = lossy(&string(need(entry, "id", &b)));
        assert_eq!(lossy(&string(need(result, "id", &b))), id);
        let result = need(result, "result", &b);
        let kind = match lossy(&string(need(entry, "list", &b))).as_str() {
            "elevenlabs" => Voices::ElevenLabs,
            "voicevox" => Voices::Voicevox,
            "novelai" => Voices::NovelAi,
            "openai" => Voices::OpenAi,
            other => panic!("{other}"),
        };
        let mut replies = list(need(entry, "replies", &b)).iter().map(|entry| reply(entry, &b)).collect::<Vec<_>>().into_iter();
        let (requests, outcome) = run_list(kind, voice_settings(&fixture, get(entry, "db", &b), &b), &mut replies, &b);
        assert!(replies.next().is_none(), "{id}: replies left over");
        // Every list answers with JSON.
        assert_eq!(check_requests(&id, &requests, &vec![16 << 20; requests.len()], result, &b), 0);
        let wanted = need(result, "outcome", &b);
        match outcome {
            VoiceOutcome::Returned(value) => {
                let returned = get(wanted, "returned", &b).unwrap_or_else(|| panic!("{id}: returned where TypeScript threw"));
                same_value(&id, &value, returned, &b);
            }
            VoiceOutcome::Threw(message) => {
                let thrown = get(wanted, "thrown", &b).unwrap_or_else(|| panic!("{id}: threw {} where TypeScript returned", lossy(&units(&message))));
                let engine = get(entry, "engine", &b).map(string);
                same_message(&id, &string(thrown), &units(&message), engine.as_deref());
            }
        }
    }
}

/// The settings of the first `say` case with `layers` (a JSON object with optional `character`, `db` and `unset`)
/// applied.
fn settings_with(layers: &str, b: &Budget) -> Settings {
    let fixture = parse(SAY.0, b);
    speech_settings(&fixture, &json::parse_json(layers, b).unwrap(), b)
}

fn first_step(layers: &str, spoken: &str, b: &Budget) -> Result<Step<Outcome>, ServiceError> {
    let mut session = Session::new(Box::new(ByteBudgetCache::new(1024)));
    Speech::new(settings_with(layers, b), &Text::from_str(spoken, b).unwrap(), b)?.start(&mut session, b)
}

fn first_request(layers: &str, b: &Budget) -> HttpNeed {
    match first_step(layers, "Hello", b) {
        Ok(Step::Need(Need::Http(need))) => need,
        other => panic!("{layers}: {other:?}"),
    }
}

// WebSpeech and VITS run in the WebView, and a decline or a call the machine is not for ends the first step.
#[test]
fn routes_and_declines_end_the_first_step() {
    let b = budget();
    assert_eq!(first_step(r#"{"character":{"ttsMode":"webspeech"}}"#, "Hello", &b).unwrap_err(), ServiceError::Protocol("speech-webspeech"));
    assert_eq!(first_step(r#"{"character":{"ttsMode":"vits"}}"#, "Hello", &b).unwrap_err(), ServiceError::Protocol("speech-vits"));
    let settings = VoiceSettings { eleven_labs_key: Value::Undefined, voicevox_url: Value::Undefined, fish_speech_key: Value::Undefined };
    assert_eq!(VoiceList::new(Voices::WebSpeech, settings).start(&mut (), &b).unwrap_err(), ServiceError::Protocol("speech-webspeech"));
    let declines = [
        (r#"{"character":{"ttsMode":"VOICEVOX","ttsSpeech":"3"},"db":{"translatorType":"llm"}}"#.to_owned(), ServiceError::Unsupported("translation-llm")),
        (r#"{"character":{"ttsMode":"huggingface","hfTTS":{"model":"m","language":"ja"}},"db":{"translatorType":"llm"}}"#.to_owned(), ServiceError::Unsupported("translation-llm")),
        (r#"{"character":{"ttsMode":"VOICEVOX","ttsSpeech":"3"},"db":{"translatorType":"bergamot"}}"#.to_owned(), ServiceError::Protocol("translation-bergamot")),
    ];
    for (layers, error) in declines {
        assert_eq!(first_step(&layers, "Hello", &b).unwrap_err(), error, "{layers}");
    }
    // A GPT-SoVITS URL `new URL` rejects is no decline: the reference voice is read first.
    let invalid = r#"{"character":{"ttsMode":"gptsovits","gptSoVitsConfig":{"url":"","ref_audio_data":{"fileName":"a.wav","assetId":"assets/a.wav"}}}}"#;
    assert!(matches!(first_step(invalid, "Hello", &b), Ok(Step::Need(Need::ReadAsset(_)))));
    // English Hugging Face speech translates nothing, so the LLM translator is never asked.
    let english = r#"{"character":{"ttsMode":"huggingface","hfTTS":{"model":"m","language":"en"}},"db":{"translatorType":"llm"}}"#;
    assert!(first_request(english, &b).request.url.ends_with("/models/m"));
}

// A stored setting read as text: a number in its `String` form, an object as empty text, and a missing value as empty
// text where TypeScript writes `undefined`.
#[test]
fn stored_settings_read_as_text() {
    let b = budget();
    let url = |layers: &str| first_request(layers, &b).request.url;
    assert!(url(r#"{"character":{"ttsMode":"elevenlab","ttsSpeech":7}}"#).ends_with("/text-to-speech/7"));
    assert!(url(r#"{"character":{"ttsMode":"elevenlab","ttsSpeech":{"id":"v"}}}"#).ends_with("/text-to-speech/"));
    assert!(url(r#"{"character":{"ttsMode":"elevenlab"},"unset":["ttsSpeech"]}"#).ends_with("/text-to-speech/"));
    let novelai = first_request(r#"{"character":{"ttsMode":"novelai","naittsConfig":{"voice":["a"]}},"db":{"NAIApiKey":null}}"#, &b);
    assert!(novelai.request.url.ends_with("&seed=&opus=false&version="), "{}", novelai.request.url);
    assert_eq!(novelai.request.headers, vec![("Content-Type".to_owned(), "application/json".to_owned()), ("Authorization".to_owned(), "Bearer".to_owned())]);
    assert!(url(r#"{"character":{"ttsMode":"huggingface","hfTTS":{"language":"en"}}}"#).ends_with("/models/"));
}

// `getFishSpeechModels` runs in a Svelte component the oracle cannot load, so its contract is written out here: every
// failure, a list that is not an array included, gives an empty list.
#[test]
fn fish_speech_models_follow_the_settings_screen() {
    let b = budget();
    let settings = |key: &str| VoiceSettings {
        eleven_labs_key: Value::Undefined,
        voicevox_url: Value::Undefined,
        fish_speech_key: json::parse_json(key, &b).unwrap(),
    };
    let respond = |body: &str| Reply::Http(HttpResponse { status: 200, headers: Vec::new(), body: body.as_bytes().to_vec() });
    let returned = |outcome: VoiceOutcome| match outcome {
        VoiceOutcome::Returned(value) => lossy(&units(&json::stringify(&value, &b).unwrap().unwrap())),
        VoiceOutcome::Threw(error) => panic!("threw {}", lossy(&units(&error))),
    };
    let (requests, outcome) = run_list(Voices::FishSpeech, settings(r#""synthetic-fish-key""#),
        &mut [respond(r#"{"items":[{"_id":"m1","title":"T 한","description":"D","extra":1},{"_id":"","title":null},{"_id":5,"title":[],"description":{}}]}"#)].into_iter(), &b);
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].transport, Transport::WebView);
    assert_eq!(requests[0].request.method, HttpMethod::Get);
    assert_eq!(requests[0].request.url, "https://api.fish.audio/model?self=true");
    assert_eq!(requests[0].request.headers, vec![("Authorization".to_owned(), "Bearer synthetic-fish-key".to_owned())]);
    assert_eq!(returned(outcome),
        r#"[{"_id":"m1","title":"T 한","description":"D"},{"_id":"","title":"","description":""},{"_id":5,"title":[],"description":{}}]"#);
    let failures = [
        respond(r#"{"items":{"_id":"m1"}}"#),
        respond(r#"{"total":0}"#),
        respond("null"),
        respond("<html>"),
        respond(r#"{"items":[{"_id":"m1"},null]}"#),
        Reply::Failed { error: Text::from_str("TypeError: fetch failed", &b).unwrap() },
    ];
    for failure in failures {
        let (_, outcome) = run_list(Voices::FishSpeech, settings(r#""synthetic-fish-key""#), &mut [failure].into_iter(), &b);
        assert_eq!(returned(outcome), "[]");
    }
    // A key `fetch` refuses fails before any request; a missing key is sent as empty text.
    let (requests, outcome) = run_list(Voices::FishSpeech, settings(r#""키""#), &mut std::iter::empty::<Reply>(), &b);
    assert!(requests.is_empty());
    assert_eq!(returned(outcome), "[]");
    let (requests, _) = run_list(Voices::FishSpeech, settings("null"), &mut [respond(r#"{"items":[]}"#)].into_iter(), &b);
    assert_eq!(requests[0].request.headers, vec![("Authorization".to_owned(), "Bearer".to_owned())]);
}

// A reply that does not answer the outstanding need, or a call out of order, is a protocol error.
#[test]
fn replies_follow_the_outstanding_need() {
    let b = budget();
    let layers = r#"{"character":{"ttsMode":"elevenlab"}}"#;
    let mut session = Session::new(Box::new(ByteBudgetCache::new(1024)));
    let mut machine = Speech::new(settings_with(layers, &b), &Text::from_str("Hello", &b).unwrap(), &b).unwrap();
    assert_eq!(machine.resume(&mut session, Reply::Waited, &b).unwrap_err(), ServiceError::Protocol("speech-step-order"));
    let mut machine = Speech::new(settings_with(layers, &b), &Text::from_str("Hello", &b).unwrap(), &b).unwrap();
    assert!(matches!(machine.start(&mut session, &b), Ok(Step::Need(Need::Http(_)))));
    assert_eq!(machine.start(&mut session, &b).unwrap_err(), ServiceError::Protocol("speech-step-order"));
    assert_eq!(machine.resume(&mut session, Reply::Waited, &b).unwrap_err(), ServiceError::Protocol("speech-reply"));
    let mut machine = Speech::new(settings_with(layers, &b), &Text::from_str("Hello", &b).unwrap(), &b).unwrap();
    let _ = machine.start(&mut session, &b).unwrap();
    assert_eq!(machine.resume(&mut session, Reply::Cancelled, &b).unwrap_err(), ServiceError::Cancelled);
}

fn respond(status: u16, mime: &str, body: &[u8]) -> Reply {
    Reply::Http(HttpResponse { status, headers: vec![("content-type".to_owned(), mime.to_owned())], body: body.to_vec() })
}

// An error body an alert quotes is charged, two bytes a code unit, before it is decoded: a 4 MiB body ends the call at a
// 6 MiB owned-byte limit that the finished alert, kept as UTF-8 text, would fit.
#[test]
fn error_bodies_are_charged_before_they_are_decoded() {
    let b = budget();
    let small = owned_budget(6 << 20);
    let body = vec![b'x'; 4 << 20];
    for layers in [
        r#"{"character":{"ttsMode":"elevenlab"}}"#,
        r#"{"character":{"ttsMode":"openai"}}"#,
        r#"{"character":{"ttsMode":"huggingface","hfTTS":{"model":"m","language":"en"}}}"#,
        r#"{"character":{"ttsMode":"fishspeech","fishSpeechConfig":{"model":{"_id":"m"}}}}"#,
    ] {
        let mut session = Session::new(Box::new(ByteBudgetCache::new(1024)));
        let mut machine = Speech::new(settings_with(layers, &b), &Text::from_str("Hello", &small).unwrap(), &small).unwrap();
        assert!(matches!(machine.start(&mut session, &small), Ok(Step::Need(Need::Http(_)))), "{layers}");
        let ended = machine.resume(&mut session, respond(500, "text/plain", &body), &small);
        assert!(matches!(ended, Err(ServiceError::Limit(_))), "{layers}: {:?}", ended.map(|_| ()));
    }
}

// A Hugging Face 503 loop keeps one text and releases each round's response, through the embedded translation and with
// the caller's: many rounds run within an owned-byte limit that a few dozen texts would fill.
#[test]
fn a_long_hugging_face_wait_keeps_one_text() {
    const ROUNDS: usize = 200;
    let b = budget();
    let long = "a".repeat(2000);
    let google = format!(r#"[[["{long}","source",null,null,10]],null,"en"]"#);
    let layers = r#"{"character":{"ttsMode":"huggingface","hfTTS":{"model":"m","language":"ko"}}}"#;
    for supplied in [false, true] {
        let small = owned_budget(128 << 10);
        let mut session = Session::new(Box::new(ByteBudgetCache::new(1 << 20)));
        let mut machine = Speech::new(settings_with(layers, &b), &Text::from_str("Hello", &small).unwrap(), &small).unwrap().record_translations(1 << 20);
        if supplied { machine = machine.with_translation(&Text::from_str(&long, &small).unwrap(), &small).unwrap(); }
        let mut rounds = 0;
        let mut step = machine.start(&mut session, &small);
        let ended = loop {
            let reply = match step {
                Err(error) => break Err(error),
                Ok(Step::Done(outcome)) => break Ok(outcome),
                Ok(Step::Need(Need::Wait { .. })) => Reply::Waited,
                Ok(Step::Need(Need::Http(_))) if matches!(machine.waiting, Waiting::Translation(_)) => respond(200, "application/json", google.as_bytes()),
                Ok(Step::Need(Need::Http(_))) if rounds < ROUNDS => {
                    rounds += 1;
                    respond(503, "application/json", br#"{"estimated_time":1}"#)
                }
                Ok(Step::Need(Need::Http(_))) => respond(200, "audio/wav", b"RIFF"),
                Ok(Step::Need(other)) => panic!("unexpected need {other:?}"),
            };
            step = machine.resume(&mut session, reply, &small);
        };
        assert!(ended.as_ref().is_ok_and(|outcome| outcome.playback.is_some() && outcome.alerts.is_empty()),
            "supplied {supplied}: {:?} after {rounds} rounds", ended.map(|outcome| outcome.alerts.len()));
        assert_eq!(rounds, ROUNDS);
        assert_eq!(ended.unwrap().translations.len(), if supplied { 0 } else { 2 });
    }
}
