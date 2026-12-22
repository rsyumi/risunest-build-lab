//! Replays the committed TypeScript observations (`tests/fixtures/rust-core/providers/cohere`) through the native
//! builders. The fixtures are produced by `benchmarks/rust-core-oracles/providers-cohere.oracle.test.ts` from the real
//! `requestChatDataMain`; nothing in this file knows what a request should look like.

use super::project::{project, Projected, FIELDS};
use super::request::{build_request, CohereInputs, CohereSettings};
use super::response::{read_buffered, CohereOutcome};
use super::BuildError;
use crate::catalog::Source;
use crate::common::built::BuiltRequest;
use crate::common::js::tests::budget;
use crate::common::owner::{self, resolve_target, settle, BufferedReply, CustomModelRef, Progress, Settled, TargetSource};
use crate::common::params;
use crate::common::reformat::{reformat, SystemReplacement};
use crate::common::replay_kit::{lossy, message, model_descriptor, pair_list, parse, same_hash, sampling_settings, t, to_value, Db, Jv};
use crate::common::settings::SamplingSettings;
use risunest_ir::chat::Role;
use risunest_ir::provider::{FailureStage, HttpRequestSpec, ProviderCall, ResponseKind};
use risunest_ir::{json, Budget, Text, Value};

const CASES: [&[u8]; 2] = [
    include_bytes!("../../../../../tests/fixtures/rust-core/providers/cohere/requests.cases.json"),
    include_bytes!("../../../../../tests/fixtures/rust-core/providers/cohere/responses.cases.json"),
];
const EXPECTED: [&[u8]; 2] = [
    include_bytes!("../../../../../tests/fixtures/rust-core/providers/cohere/requests.expected.json"),
    include_bytes!("../../../../../tests/fixtures/rust-core/providers/cohere/responses.expected.json"),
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
    settings: CohereSettings,
    sampling: SamplingSettings,
}

fn prepare(fixture: &Jv, entry: &Jv, model: &Jv, b: &Budget) -> Result<Prepared, BuildError> {
    let db = Db::new(fixture, entry);
    let ai_model = entry.need("model").text(b);
    let custom_models: Vec<Jv> = entry.get("customModels").map(|items| items.list().to_vec()).unwrap_or_default();
    let custom_params = custom_models.iter().find(|found| found.need("id").text(b).equals(&ai_model)).and_then(|found| found.get("params")).map(|value| value.text(b));
    let additional_params = params::additional_parameters(
        &ai_model, &pair_list(db.need("additionalParams"), b), db.flag("applyAdditionalParamsToAll"), custom_params.as_ref(), b,
    ).unwrap();
    let settings = CohereSettings { cohere_key: db.text("cohereAPIKey", b), additional_params };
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

    let messages = entry.need("messages").list().iter().map(|item| message(item, b)).collect();
    let replacement = Some(db.text("systemContentReplacement", b)).filter(|value| value.len_units() != 0);
    let role = match db.need("systemRoleReplacement").string().as_str() {
        "" => None, "system" => Some(Role::System), "user" => Some(Role::User), "assistant" => Some(Role::Assistant), other => panic!("role {other}"),
    };
    let messages = reformat(messages, &descriptor.flags, &SystemReplacement { content: replacement.as_ref(), role }, b)?;
    let call = ProviderCall { model: descriptor, messages, sampling: Vec::new(), bias: Vec::new(), tools: Vec::new(), schema: None, stream: false, mode: t(&mode, b) };
    Ok(Prepared { ai_model, call, key: target.key, custom_url: target.custom_url, settings, sampling: sampling_settings(&db, b) })
}

fn build(prepared: &Prepared, b: &Budget) -> Result<BuiltRequest, BuildError> {
    let inputs = CohereInputs {
        ai_model: &prepared.ai_model, key: prepared.key.as_ref(), custom_url: prepared.custom_url.as_ref(), sampling: &prepared.sampling, settings: &prepared.settings,
    };
    build_request(&prepared.call, &inputs, b)
}

fn assert_request(id: &str, spec: &HttpRequestSpec, want: &Jv) {
    let headers: Vec<(String, String)> = want.need("headers").list().iter().map(|pair| (pair.list()[0].string(), pair.list()[1].string())).collect();
    assert_eq!(want.need("method").string(), "POST", "{id}");
    assert_eq!(spec.url, want.need("url").string(), "{id}: url");
    assert_eq!(spec.headers, headers, "{id}: headers");
    assert_eq!(String::from_utf8(spec.body.clone()).expect("utf-8"), want.need("body").string(), "{id}: body");
}

const REQUEST_CASES: usize = 71;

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
    assert_eq!(ids_of(cases, "declines"), ["other-format-declines"]);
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
                let read = read_buffered(&BufferedReply::Transport { error: &error }, &b).unwrap();
                assert!(matches!(read.result, CohereOutcome::Fail(_)) && read.failure.is_some(), "{id}");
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
    assert_eq!((sent, thrown, failed, declined, refused), (61, 4, 3, 1, 2));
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

const RESPONSE_CASES: usize = 31;
const RESPONSE_DECLINED: [&str; 4] = ["text-number-declines", "text-true-declines", "text-object-declines", "text-array-declines"];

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
        let ended = read_buffered(&borrowed, &b);
        let outcome = result.need("outcome");
        if let Some(name) = entry.get("declines").map(Jv::string) {
            let error = ended.expect_err(&format!("{id}: expected the decline `{name}`"));
            assert!(matches!(&error, BuildError::Unsupported(found) if *found == name), "{id}: expected the decline `{name}`, got {error:?}");
            assert!(matches!(settle(error, Progress::default(), FailureStage::BufferedJson), Settled::FallBack(found) if found == name), "{id}");
            continue;
        }
        let ended = ended.unwrap_or_else(|error| panic!("{id}: {error:?}"));
        match (&ended.result, outcome.need("type").string().as_str()) {
            (CohereOutcome::Success(text), "success") => {
                assert_eq!(s(text), outcome.need("result").string(), "{id}: result");
                assert!(ended.failure.is_none(), "{id}");
            }
            (CohereOutcome::Fail(text), "fail") => {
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
    let mode = entry.get("mode").map(Jv::string).unwrap_or_else(|| "model".to_owned());
    let projected = project(stored, &t(&mode, b), b)?;
    let messages = entry.need("messages").list().iter().map(|item| message(item, b)).collect();
    let messages = reformat(messages, &projected.descriptor.flags, &projected.system_replacement(), b)?;
    let call = ProviderCall { model: projected.model_copy(b)?, messages, sampling: Vec::new(), bias: Vec::new(), tools: Vec::new(), schema: None, stream: false, mode: projected.mode.copy(b)? };
    let built = build_request(&call, &projected.inputs(), b)?;
    Ok((projected, built))
}

#[test]
fn projected_stored_settings_build_the_typescript_requests() {
    let b = budget();
    let fixture = parse(CASES[0], &b);
    let expected = parse(EXPECTED[0], &b);
    let (mut sent, mut thrown, mut declined, mut skipped, mut refused) = (0, 0, 0, 0, 0);
    for (entry, record) in fixture.need("cases").list().iter().zip(expected.need("cases").list()) {
        let id = entry.need("id").string();
        // Custom models are not stored settings of the main model.
        if entry.has("customModels") { skipped += 1; continue; }
        let db = Db::new(&fixture, entry);
        let mut fields: Vec<(&'static str, Value)> = FIELDS.iter().filter(|name| **name != "aiModel")
            .filter_map(|&name| db.get(name).map(|value| (name, to_value(value, &b)))).collect();
        let model = entry.need("model").string();
        fields.push(("aiModel", to_value(entry.need("model"), &b)));
        let result = record.need("result");
        let preview = result.need("preview");
        match (preview.need("type").string().as_str(), project_and_build(&Stored(fields), entry, &b)) {
            (_, Err(BuildError::Unsupported(found))) if entry.has("declines") => {
                // A model the Cohere projection does not serve declines before its format is read.
                let name = if model == "reverse_proxy" || crate::catalog::is_direct_cohere(&model) { entry.need("declines").string() } else { "model".to_owned() };
                assert_eq!(found, name, "{id}");
                declined += 1;
            }
            ("thrown", Err(BuildError::Thrown(text))) => {
                assert!(preview.need("error").string().ends_with(&format!(": {}", s(&text))), "{id}: threw `{}`", s(&text));
                thrown += 1;
            }
            ("success", Ok((_, built))) if built.fetch_error.is_some() => {
                // `fetch` throws before any request, so `globalFetch` fails.
                assert!(result.need("requests").list().is_empty(), "{id}");
                assert_eq!(s(&built.preview(&b).unwrap()), preview.need("result").string(), "{id}: preview");
                refused += 1;
            }
            ("success", Ok((projected, built))) => {
                let requests = result.need("requests").list();
                assert_eq!(requests.len(), 1, "{id}: sent requests");
                assert_request(&id, &built.spec, &requests[0]);
                assert_eq!(s(&built.preview(&b).unwrap()), preview.need("result").string(), "{id}: preview");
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
    assert_eq!((sent, thrown, declined, skipped, refused), (48, 4, 1, 16, 2));
}

#[test]
fn stock_cohere_records_match_the_typescript_catalog() {
    let b = budget();
    let expected = parse(EXPECTED[0], &b);
    let models: Vec<&Jv> = expected.need("cases").list().iter().map(|record| record.need("result").need("model")).collect();
    for (id, name) in [("cohere-command-r", "Command R"), ("cohere-command-r-plus", "Command R Plus"),
        ("cohere-command-r-08-2024", "Command R 08-2024"), ("cohere-command-r-03-2024", "Command R 03-2024"),
        ("cohere-command-r-plus-08-2024", "Command R Plus 08-2024"), ("cohere-command-r-plus-04-2024", "Command R Plus 04-2024")] {
        assert!(crate::catalog::is_direct_cohere(id));
        assert_eq!(crate::catalog::model_tokenizer(&t(id, &b)), Some(11), "{id}");
        let model = models.iter().find(|model| model.need("id").string() == id).unwrap();
        let record = crate::catalog::model_record(&t(id, &b), &Stored(Vec::new()), &b).unwrap();
        assert_eq!(s(&json::stringify(&record, &b).unwrap().unwrap()), format!(
            r#"{{"id":"{id}","name":"{name}","shortName":"{name}","internalID":"{}","provider":{},"format":{},"flags":[7,9,10],"tokenizer":11}}"#,
            model.need("internalID").string(), model.need("provider").num(), model.need("format").num()));
    }
    for id in ["reverse_proxy", "command-r", "cohere-command", "cohere-command-a"] {
        assert!(!crate::catalog::is_direct_cohere(id), "{id}");
    }
}

#[test]
fn an_absent_cohere_key_is_spelled_in_the_header_and_never_a_credential() {
    let b = budget();
    let model = || ("aiModel", Value::Text(t("cohere-command-r", &b)));
    let messages = || vec![risunest_ir::chat::PromptMessage::new(Role::System, t("S", &b)), risunest_ir::chat::PromptMessage::new(Role::User, t("Hi", &b))];
    let mode = t("model", &b);
    for (key, header, credential) in [
        (None, "Bearer undefined", None),
        (Some(Value::Null), "Bearer null", None),
        (Some(Value::Text(t("synthetic-cohere-key", &b))), "Bearer synthetic-cohere-key", Some("synthetic-cohere-key")),
    ] {
        let stored = Stored(std::iter::once(model()).chain(key.map(|key| ("cohereAPIKey", key))).collect());
        let projected = project(&stored, &mode, &b).unwrap();
        assert_eq!(projected.credential().map(s).as_deref(), credential, "{header}");
        assert_eq!(s(&projected.label), "cohere-command-r");
        let call = ProviderCall { model: projected.model_copy(&b).unwrap(), messages: messages(), sampling: Vec::new(), bias: Vec::new(), tools: Vec::new(), schema: None, stream: false, mode: t("model", &b) };
        let built = build_request(&call, &projected.inputs(), &b).unwrap();
        assert_eq!(built.spec.headers, [("Content-Type".to_owned(), "application/json".to_owned()), ("Authorization".to_owned(), header.to_owned())]);
        assert!(!format!("{projected:?}").contains("synthetic-cohere-key"));
    }
    let proxy = |ooba: bool| Stored(vec![("aiModel", Value::Text(t("reverse_proxy", &b))), ("customAPIFormat", Value::Number(8.0)),
        ("proxyKey", Value::Text(t("synthetic-proxy-key", &b))), ("forceReplaceUrl", Value::Text(t("https://proxy.invalid/v1/chat?k=synthetic-url", &b))),
        ("customProxyRequestModel", Value::Text(t("synthetic-proxy-model", &b))), ("cohereAPIKey", Value::Text(t("synthetic-cohere-key", &b))),
        ("reverseProxyOobaMode", Value::Bool(ooba))]);
    let projected = project(&proxy(false), &mode, &b).unwrap();
    assert_eq!(projected.credential().map(s).as_deref(), Some("synthetic-proxy-key"));
    assert_eq!(s(&projected.label), "custom-synthetic-proxy-model");
    let debug = format!("{projected:?}");
    assert!(!debug.contains("synthetic-proxy-key") && !debug.contains("synthetic-url") && !debug.contains("synthetic-cohere-key"), "{debug}");
    assert_eq!(s(&project(&proxy(true), &mode, &b).unwrap().label), "custom-ooba");
    for (model, format, name) in [("reverse_proxy", 0.0, "format"), ("reverse_proxy", 4.0, "format"), ("gpt4o", 8.0, "model"),
        ("mistral-small-latest", 8.0, "model"), ("command-r", 8.0, "model")] {
        let stored = Stored(vec![("aiModel", Value::Text(t(model, &b))), ("customAPIFormat", Value::Number(format))]);
        assert!(matches!(project(&stored, &mode, &b), Err(BuildError::Unsupported(found)) if found == name), "{model} {format}");
    }
}
