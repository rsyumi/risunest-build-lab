//! Replays the committed TypeScript observations (`tests/fixtures/rust-core/providers/mistral`) through the native
//! builders. The fixtures are produced by `benchmarks/rust-core-oracles/providers-mistral.oracle.test.ts` from the real
//! `requestChatDataMain`; nothing in this file knows what a request should look like.

use super::project::{project, Projected, FIELDS};
use super::request::{build_request, MistralInputs, MistralSettings};
use super::response::{read_buffered, MistralOutcome};
use super::BuildError;
use crate::catalog::Source;
use crate::common::built::BuiltRequest;
use crate::common::js::tests::budget;
use crate::common::owner::{self, resolve_target, settle, BufferedReply, CustomModelRef, Progress, Settled, TargetSource};
use crate::common::reformat::{reformat, SystemReplacement};
use crate::common::replay_kit::{finish_reasons, lossy, message, model_descriptor, parse, same_hash, sampling_settings, t, to_value, Db, Jv};
use crate::common::settings::SamplingSettings;
use crate::openai_compatible::request::DecodedToolCall;
use risunest_ir::chat::Role;
use risunest_ir::provider::{FailureStage, HttpRequestSpec, ProviderCall, ResponseKind};
use risunest_ir::{json, Budget, Error, Text, Value};

const CASES: [&[u8]; 2] = [
    include_bytes!("../../../../../tests/fixtures/rust-core/providers/mistral/requests.cases.json"),
    include_bytes!("../../../../../tests/fixtures/rust-core/providers/mistral/responses.cases.json"),
];
const EXPECTED: [&[u8]; 2] = [
    include_bytes!("../../../../../tests/fixtures/rust-core/providers/mistral/requests.expected.json"),
    include_bytes!("../../../../../tests/fixtures/rust-core/providers/mistral/responses.expected.json"),
];

fn s(text: &Text) -> String { lossy(&text.units().collect::<Vec<_>>()) }

fn ids_of(cases: &[Jv], field: &str) -> Vec<String> {
    cases.iter().filter(|entry| entry.has(field)).map(|entry| entry.need("id").string()).collect()
}

struct Prepared {
    ai_model: Text,
    call: ProviderCall,
    key: Option<Text>,
    custom_url: Option<Text>,
    settings: MistralSettings,
    max_tokens: f64,
    sampling: SamplingSettings,
    decodings: Vec<(String, Jv)>,
}

fn prepare(fixture: &Jv, entry: &Jv, model: &Jv, b: &Budget) -> Result<Prepared, BuildError> {
    let db = Db::new(fixture, entry);
    let ai_model = entry.need("model").text(b);
    let custom_models: Vec<Jv> = entry.get("customModels").map(|items| items.list().to_vec()).unwrap_or_default();
    let settings = MistralSettings {
        mistral_key: db.text("mistralKey", b), new_oai_handle: db.flag("newOAIHandle"), reverse_proxy_ooba_mode: db.flag("reverseProxyOobaMode"),
        gpt_vision_quality: db.get("gptVisionQuality").map_or_else(|| t("low", b), |value| value.text(b)),
    };
    let mode = entry.get("mode").map(Jv::string).unwrap_or_else(|| "model".to_owned());
    let mut descriptor = model_descriptor(model, b);

    let owned: Vec<(Text, Option<Text>, Option<Text>)> = custom_models.iter()
        .map(|found| (found.need("id").text(b), found.get("url").map(|value| value.text(b)), found.get("key").map(|value| value.text(b)))).collect();
    let references: Vec<CustomModelRef> = owned.iter().map(|(id, url, key)| CustomModelRef { id, url: url.as_ref(), key: key.as_ref() }).collect();
    let (proxy_key, force_replace_url, custom_proxy_request_model) = (db.text("proxyKey", b), db.text("forceReplaceUrl", b), db.text("customProxyRequestModel", b));
    let target = resolve_target(&TargetSource {
        ai_model: &ai_model, proxy_key: &proxy_key, force_replace_url: &force_replace_url, custom_proxy_request_model: &custom_proxy_request_model, custom_models: &references,
    }, b).unwrap();
    target.apply(&mut descriptor, b).unwrap();

    let max_tokens = entry.get("maxTokens").map(Jv::num).unwrap_or_else(|| db.num("maxResponse"));
    let messages = entry.need("messages").list().iter().map(|item| message(item, b)).collect();
    let replacement = Some(db.text("systemContentReplacement", b)).filter(|value| value.len_units() != 0);
    let role = match db.need("systemRoleReplacement").string().as_str() {
        "" => None, "system" => Some(Role::System), "user" => Some(Role::User), "assistant" => Some(Role::Assistant), other => panic!("role {other}"),
    };
    let messages = reformat(messages, &descriptor.flags, &SystemReplacement { content: replacement.as_ref(), role }, b)?;
    let call = ProviderCall { model: descriptor, messages, sampling: Vec::new(), bias: Vec::new(), tools: Vec::new(), schema: None, stream: false, mode: t(&mode, b) };
    let decodings = entry.get("decodings").map(|table| table.entries().to_vec()).unwrap_or_default();
    Ok(Prepared { ai_model, call, key: target.key, custom_url: target.custom_url, settings, max_tokens, sampling: sampling_settings(&db, b), decodings })
}

/// `decodeToolCall` answered from the case's recorded `decodings`.
fn decoded(decodings: &[(String, Jv)], marker: &Text, b: &Budget) -> Result<Option<DecodedToolCall>, Error> {
    let key = lossy(&marker.trim(b)?.units().collect::<Vec<_>>());
    let Some((_, entry)) = decodings.iter().find(|(name, _)| *name == key) else { return Ok(None) };
    let call = entry.need("call");
    Ok(Some(DecodedToolCall {
        id: call.need("id").text(b),
        name: call.need("name").text(b),
        arguments: to_value(call.need("arg"), b),
        response_texts: entry.need("response").list().iter().filter(|item| item.need("type").string() == "text").map(|item| item.need("text").text(b)).collect(),
    }))
}

fn build(prepared: &Prepared, b: &Budget) -> Result<BuiltRequest, BuildError> {
    let inputs = MistralInputs {
        ai_model: &prepared.ai_model, key: prepared.key.as_ref(), custom_url: prepared.custom_url.as_ref(), max_tokens: prepared.max_tokens, sampling: &prepared.sampling,
        settings: &prepared.settings,
    };
    build_request(&prepared.call, &inputs, &mut |marker| decoded(&prepared.decodings, marker, b), b)
}

fn assert_request(id: &str, spec: &HttpRequestSpec, want: &Jv) {
    let headers: Vec<(String, String)> = want.need("headers").list().iter().map(|pair| (pair.list()[0].string(), pair.list()[1].string())).collect();
    assert_eq!(want.need("method").string(), "POST", "{id}");
    assert_eq!(spec.url, want.need("url").string(), "{id}: url");
    assert_eq!(spec.headers, headers, "{id}: headers");
    assert_eq!(String::from_utf8(spec.body.clone()).expect("utf-8"), want.need("body").string(), "{id}: body");
}

const REQUEST_CASES: usize = 86;
const REQUEST_DECLINED: [&str; 1] = ["other-format-declines"];

#[test]
fn request_bytes_match_the_typescript_requests() {
    let b = budget();
    let fixture = parse(CASES[0], &b);
    let expected = parse(EXPECTED[0], &b);
    same_hash(CASES[0], &expected);
    let cases = fixture.need("cases").list();
    let observed = expected.need("cases").list();
    assert_eq!(cases.len(), REQUEST_CASES);
    assert_eq!(observed.len(), REQUEST_CASES);
    assert_eq!(ids_of(cases, "declines"), REQUEST_DECLINED);
    let (mut sent, mut thrown, mut declined, mut failed, mut refused) = (0, 0, 0, 0, 0);
    for (entry, record) in cases.iter().zip(observed) {
        let id = entry.need("id").string();
        assert_eq!(record.need("id").string(), id);
        let result = record.need("result");
        let outcome = prepare(&fixture, entry, result.need("model"), &b).and_then(|prepared| build(&prepared, &b));
        if let Some(name) = entry.get("declines").map(Jv::string) {
            assert!(matches!(&outcome, Err(BuildError::Unsupported(found)) if *found == name), "{id}: expected the decline `{name}`, got {outcome:?}");
            declined += 1;
            continue;
        }
        let preview = result.need("preview");
        let requests = result.need("requests").list();
        match (preview.need("type").string().as_str(), outcome) {
            ("thrown", Err(BuildError::Thrown(text))) => {
                assert!(requests.is_empty(), "{id}");
                assert!(preview.need("error").string().ends_with(&format!(": {}", s(&text))), "{id}: threw `{}`, TypeScript `{}`", s(&text), preview.need("error").string());
                thrown += 1;
            }
            ("fail", Err(BuildError::Fail(text))) => { assert_eq!(s(&text), preview.need("result").string(), "{id}"); failed += 1; }
            ("success", Ok(built)) if built.fetch_error.is_some() => {
                // `fetch` throws before any request, so `globalFetch` fails.
                assert!(requests.is_empty(), "{id}");
                assert_eq!(s(&built.preview(&b).unwrap()), preview.need("result").string(), "{id}: preview");
                assert_eq!(result.need("outcome").need("type").string(), "fail", "{id}");
                let error = t(built.fetch_error.unwrap().error_text(), &b);
                let read = read_buffered(&BufferedReply::Transport { error: &error }, &t("", &b), &b).unwrap();
                assert!(matches!(read.result, MistralOutcome::Fail(_)) && read.failure.is_some(), "{id}");
                refused += 1;
            }
            ("success", Ok(built)) => {
                assert_eq!(requests.len(), 1, "{id}");
                assert_request(&id, &built.spec, &requests[0]);
                assert_eq!(built.spec.response, ResponseKind::Buffered, "{id}");
                assert_eq!(s(&built.preview(&b).unwrap()), preview.need("result").string(), "{id}: preview");
                sent += 1;
            }
            (kind, other) => panic!("{id}: TypeScript ended with {kind}, native with {other:?}"),
        }
    }
    assert_eq!((sent, thrown, failed, declined, refused), (80, 3, 0, 1, 2));
}

fn json_text(value: &Jv) -> String {
    match value {
        Jv::Null => "null".into(),
        Jv::Bool(flag) => flag.to_string(),
        Jv::Num(number) => number.to_string(),
        other => {
            let b = budget();
            s(&json::stringify(&to_value(other, &b), &b).unwrap().expect("a value"))
        }
    }
}

const RESPONSE_CASES: usize = 50;
const RESPONSE_DECLINED: [&str; 5] = ["content-number-declines", "content-array-declines", "content-object-declines", "content-false-declines", "error-message-with-to-string-declines"];

#[test]
fn buffered_replies_match_the_typescript_outcomes() {
    let b = budget();
    let fixture = parse(CASES[1], &b);
    let expected = parse(EXPECTED[1], &b);
    same_hash(CASES[1], &expected);
    let cases = fixture.need("cases").list();
    let observed = expected.need("cases").list();
    assert_eq!(cases.len(), RESPONSE_CASES);
    assert_eq!(observed.len(), RESPONSE_CASES);
    assert_eq!(ids_of(cases, "declines"), RESPONSE_DECLINED);
    let mut compared = 0;
    for (entry, record) in cases.iter().zip(observed) {
        let id = entry.need("id").string();
        assert_eq!(record.need("id").string(), id);
        let result = record.need("result");
        let prepared = prepare(&fixture, entry, result.need("model"), &b).unwrap_or_else(|error| panic!("{id}: {error:?}"));
        let built = build(&prepared, &b).unwrap_or_else(|error| panic!("{id}: {error:?}"));
        let wire_requests = result.need("requests").list();
        assert_eq!(wire_requests.len(), 1, "{id}");
        assert_request(&id, &built.spec, &wire_requests[0]);
        let reply = &entry.need("replies").list()[0];
        let status = reply.get("status").map(Jv::num).unwrap_or(200.0) as u16;
        let error;
        let body;
        let data;
        let borrowed = if let Some(message) = reply.get("throws") {
            error = t(&format!("TypeError: {}", message.string()), &b);
            BufferedReply::Transport { error: &error }
        } else {
            let bytes = match reply.get("text") { Some(text) => text.string().into_bytes(), None => json_text(reply.need("json")).into_bytes() };
            body = owner::response_text(&bytes, &b).unwrap();
            match json::parse_json(&s(&body), &b) {
                Ok(value) => { data = value; BufferedReply::Json { status, data: &data } }
                Err(_) => BufferedReply::NotJson { status, body: &body },
            }
        };
        let prefix = result.need("httpError").text(&b);
        let ended = read_buffered(&borrowed, &prefix, &b);
        let outcome = result.need("outcome");
        if let Some(name) = entry.get("declines").map(Jv::string) {
            let error = ended.expect_err(&format!("{id}: expected the decline `{name}`"));
            assert!(matches!(&error, BuildError::Unsupported(found) if *found == name), "{id}: expected the decline `{name}`, got {error:?}");
            assert!(matches!(settle(error, Progress::default(), FailureStage::BufferedJson), Settled::FallBack(found) if found == name), "{id}");
            continue;
        }
        let ended = match ended {
            Ok(ended) => ended,
            Err(BuildError::Thrown(text)) => {
                assert_eq!(outcome.need("type").string(), "thrown", "{id}");
                assert!(outcome.need("error").string().ends_with(&format!(": {}", s(&text))), "{id}: threw `{}`, TypeScript `{}`", s(&text), outcome.need("error").string());
                compared += 1;
                continue;
            }
            Err(error) => panic!("{id}: {error:?}"),
        };
        match (&ended.result, outcome.need("type").string().as_str()) {
            (MistralOutcome::Success(text), "success") => {
                assert_eq!(s(text), outcome.need("result").string(), "{id}: result");
                assert_eq!([ended.finish.as_ref().map(s)], *finish_reasons(outcome), "{id}: finish reason");
                assert!(ended.failure.is_none(), "{id}");
            }
            (MistralOutcome::Fail(text), "fail") => {
                assert_eq!(s(text), outcome.need("result").string(), "{id}: result");
                let failure = ended.failure.as_ref().unwrap_or_else(|| panic!("{id}: a failure"));
                if reply.has("json") && !(200..300).contains(&status) { assert_eq!(failure.http_status, Some(status), "{id}: failure status"); }
            }
            (found, kind) => panic!("{id}: native {found:?}, TypeScript {kind}"),
        }
        compared += 1;
    }
    assert_eq!(compared, RESPONSE_CASES - RESPONSE_DECLINED.len());
}

struct Stored(Vec<(&'static str, Value)>);

impl Source for Stored {
    fn get(&self, name: &str) -> Option<&Value> { self.0.iter().find(|(key, _)| *key == name).map(|(_, value)| value) }
    fn default(&self, _: &str) -> Option<&Value> { None }
}

fn project_and_build(stored: &Stored, entry: &Jv, b: &Budget) -> Result<(Projected, BuiltRequest), BuildError> {
    let projected = project(stored, b)?;
    let messages = entry.need("messages").list().iter().map(|item| message(item, b)).collect();
    let messages = reformat(messages, &projected.descriptor.flags, &projected.system_replacement(), b)?;
    let call = ProviderCall { model: projected.model_copy(b)?, messages, sampling: Vec::new(), bias: Vec::new(), tools: Vec::new(), schema: None, stream: false, mode: t("model", b) };
    let decodings = entry.get("decodings").map(|table| table.entries().to_vec()).unwrap_or_default();
    let built = build_request(&call, &projected.inputs(), &mut |marker| decoded(&decodings, marker, b), b)?;
    Ok((projected, built))
}

#[test]
fn projected_stored_settings_build_the_typescript_requests() {
    let b = budget();
    let fixture = parse(CASES[0], &b);
    let expected = parse(EXPECTED[0], &b);
    let (mut sent, mut thrown, mut declined, mut refused) = (0, 0, 0, 0);
    for (entry, record) in fixture.need("cases").list().iter().zip(expected.need("cases").list()) {
        let id = entry.need("id").string();
        // Custom models and request arguments are not stored settings of the main model.
        if ["customModels", "maxTokens", "mode"].iter().any(|field| entry.has(field)) { continue; }
        let db = Db::new(&fixture, entry);
        let mut fields: Vec<(&'static str, Value)> = FIELDS.iter().filter(|name| **name != "aiModel")
            .filter_map(|&name| db.get(name).map(|value| (name, to_value(value, &b)))).collect();
        fields.push(("aiModel", to_value(entry.need("model"), &b)));
        let result = record.need("result");
        let preview = result.need("preview");
        match (preview.need("type").string().as_str(), project_and_build(&Stored(fields), entry, &b)) {
            (_, Err(BuildError::Unsupported(_))) if entry.has("declines") => declined += 1,
            ("thrown", Err(BuildError::Thrown(text))) => {
                assert!(preview.need("error").string().ends_with(&format!(": {}", s(&text))), "{id}: threw `{}`", s(&text));
                thrown += 1;
            }
            ("success", Ok((_, built))) if built.fetch_error.is_some() => {
                assert!(result.need("requests").list().is_empty(), "{id}");
                refused += 1;
            }
            ("success", Ok((projected, built))) => {
                let requests = result.need("requests").list();
                assert_eq!(requests.len(), 1, "{id}: sent requests");
                assert_request(&id, &built.spec, &requests[0]);
                let model = prepare(&fixture, entry, result.need("model"), &b).unwrap().call.model;
                assert_eq!(projected.descriptor.format, model.format, "{id}");
                assert_eq!(projected.descriptor.flags, model.flags, "{id}");
                assert_eq!(projected.descriptor.parameters.iter().map(s).collect::<Vec<_>>(), model.parameters.iter().map(s).collect::<Vec<_>>(), "{id}");
                assert_eq!(projected.descriptor.internal_id.as_ref().map(s), model.internal_id.as_ref().map(s), "{id}");
                sent += 1;
            }
            (kind, other) => panic!("{id}: TypeScript ended with {kind}, the projection with {other:?}"),
        }
    }
    assert_eq!((sent, thrown, declined, refused), (53, 3, 1, 2));
}

#[test]
fn stock_mistral_records_match_the_typescript_catalog() {
    let b = budget();
    let expected = parse(EXPECTED[0], &b);
    let models: Vec<&Jv> = expected.need("cases").list().iter().map(|record| record.need("result").need("model")).collect();
    for (id, name, short_name) in [("mistral-small-latest", "Mistral Small Latest", "Mistral S"), ("mistral-medium-latest", "Mistral Medium Latest", "Mistral M"),
        ("mistral-large-2411", "Mistral Large 2411", "Mistral L 2411"), ("open-mistral-nemo", "Mistral Nemo", "Mistral Nemo"),
        ("mistral-large-latest", "Mistral Large Latest", "Mistral L")] {
        assert!(crate::catalog::is_direct_mistral(id));
        let model = models.iter().find(|model| model.need("id").string() == id).unwrap();
        let record = crate::catalog::model_record(&t(id, &b), &Stored(Vec::new()), &b).unwrap();
        assert_eq!(s(&json::stringify(&record, &b).unwrap().unwrap()), format!(
            r#"{{"id":"{id}","name":"{name}","shortName":"{short_name}","internalID":"{}","provider":{},"format":{},"flags":[7,10,9],"tokenizer":3}}"#,
            model.need("internalID").string(), model.need("provider").num(), model.need("format").num()));
    }
    assert!(!crate::catalog::is_direct_mistral("reverse_proxy") && !crate::catalog::is_direct_mistral("mistral-tiny"));
}

#[test]
fn an_absent_mistral_key_is_spelled_in_the_header_and_never_a_credential() {
    let b = budget();
    let model = || ("aiModel", Value::Text(t("mistral-small-latest", &b)));
    for (key, header, credential) in [
        (None, "Bearer undefined", None),
        (Some(Value::Null), "Bearer null", None),
        (Some(Value::Text(t("synthetic-mistral-key", &b))), "Bearer synthetic-mistral-key", Some("synthetic-mistral-key")),
    ] {
        let stored = Stored(std::iter::once(model()).chain(key.map(|key| ("mistralKey", key))).collect());
        let projected = project(&stored, &b).unwrap();
        assert_eq!(projected.credential().map(s).as_deref(), credential, "{header}");
        let call = ProviderCall { model: projected.model_copy(&b).unwrap(), messages: Vec::new(), sampling: Vec::new(), bias: Vec::new(), tools: Vec::new(), schema: None, stream: false, mode: t("model", &b) };
        let built = build_request(&call, &projected.inputs(), &mut |_| Ok(None), &b).unwrap();
        assert_eq!(built.spec.headers, [("Content-Type".to_owned(), "application/json".to_owned()), ("Authorization".to_owned(), header.to_owned())]);
        assert!(!format!("{projected:?}").contains("synthetic-mistral-key"));
    }
    let proxy = Stored(vec![("aiModel", Value::Text(t("reverse_proxy", &b))), ("customAPIFormat", Value::Number(4.0)),
        ("proxyKey", Value::Text(t("synthetic-proxy-key", &b))), ("forceReplaceUrl", Value::Text(t("https://proxy.invalid/v1?k=synthetic-url", &b))),
        ("customProxyRequestModel", Value::Text(t("synthetic-proxy-model", &b)))]);
    let projected = project(&proxy, &b).unwrap();
    assert_eq!(projected.credential().map(s).as_deref(), Some("synthetic-proxy-key"));
    assert_eq!(s(&projected.label), "custom-synthetic-proxy-model");
    let debug = format!("{projected:?}");
    assert!(!debug.contains("synthetic-proxy-key") && !debug.contains("synthetic-url"), "{debug}");
    for (model, format) in [("reverse_proxy", 0.0), ("reverse_proxy", 2.0), ("gpt4o", 4.0), ("mistral-tiny", 4.0)] {
        let stored = Stored(vec![("aiModel", Value::Text(t(model, &b))), ("customAPIFormat", Value::Number(format))]);
        assert!(matches!(project(&stored, &b), Err(BuildError::Unsupported("format"))), "{model} {format}");
    }
}
