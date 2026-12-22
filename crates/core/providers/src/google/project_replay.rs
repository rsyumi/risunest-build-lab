//! Replays the Google provider oracle through the stored projection: the static catalog, and each request case of a
//! stock Gemini model or the Custom API that reads only stored settings.

use super::project::{project, FIELDS};
use super::request::build_request;
use super::token::{self, TokenPlan};
use super::BuildError;
use crate::catalog::{describe, is_direct_gemini, model_record, Source};
use crate::common::js::tests::budget;
use crate::common::reformat::reformat;
use crate::common::replay_kit::{clock_ms, lossy, message, model_descriptor, parse, same_hash, t, to_value, Db, Jv};
use risunest_ir::chat::{PromptMessage, Role};
use risunest_ir::provider::{LlmFlag, ProviderCall, ResponseKind};
use risunest_ir::{json, Budget, Text, Value};

const CATALOG: &[u8] = include_bytes!("../../../../../tests/fixtures/rust-core/providers/google/catalog.cases.json");
const CATALOG_EXPECTED: &[u8] = include_bytes!("../../../../../tests/fixtures/rust-core/providers/google/catalog.expected.json");
const REQUESTS: &[u8] = include_bytes!("../../../../../tests/fixtures/rust-core/providers/google/requests.cases.json");
const REQUESTS_EXPECTED: &[u8] = include_bytes!("../../../../../tests/fixtures/rust-core/providers/google/requests.expected.json");

/// Case fields that the request runner takes from outside the stored settings.
const RUN_ARGUMENTS: [&str; 8] = ["customModels", "mode", "maxTokens", "tools", "schema", "imageResponse", "decodings", "mint"];

/// The selected cases the projection refuses by name before any request is built.
const REFUSED: [(&str, &str); 2] = [
    ("reverse-proxy-vertex", "model"),
    ("reverse-proxy-output-modality-flags", "model"),
];

#[derive(Default)]
struct Stored {
    fields: Vec<(String, Value)>,
}

impl Source for Stored {
    fn get(&self, name: &str) -> Option<&Value> { self.fields.iter().find(|(key, _)| key == name).map(|(_, value)| value) }
    fn default(&self, _: &str) -> Option<&Value> { None }
}

fn value_json(value: &Value, b: &Budget) -> String {
    json::stringify(value, b).unwrap().unwrap().as_unicode().unwrap().to_owned()
}

fn s(text: &Text) -> String { lossy(&text.units().collect::<Vec<_>>()) }

fn observations(expected: &Jv) -> &[Jv] { expected.need("cases").list() }

#[test]
fn static_catalog_matches_typescript_records_and_sampling_parameters() {
    let b = budget();
    let expected = parse(CATALOG_EXPECTED, &b);
    same_hash(CATALOG, &expected);
    let result = observations(&expected)[0].need("result");
    let entries = result.need("entries").list();
    assert_eq!(entries.len(), 49);
    for row in entries {
        let record = row.need("record");
        let id = record.need("id").text(&b);
        let id_label = record.need("id").string();
        assert!(is_direct_gemini(&id_label), "{id_label} is a direct Gemini model");
        let normal: Stored = Default::default();
        let custom = Stored {
            fields: vec![("enableCustomFlags".into(), Value::Bool(true)), ("customFlags".into(), to_value(row.need("flags"), &b))],
        };
        let expected_record = value_json(&to_value(record, &b), &b);
        assert_eq!(value_json(&model_record(&id, &normal, &b).unwrap(), &b), expected_record, "{id_label}");
        let actual = model_record(&id, &custom, &b).unwrap();
        let mut expected = to_value(record, &b);
        expected.define(t("flags", &b), to_value(row.need("flags"), &b), &b).unwrap();
        assert_eq!(value_json(&actual, &b), value_json(&expected, &b), "{id_label} custom flags");
        let description = describe(&id, &normal, &b).unwrap();
        let vertex = format!("{id_label}-vertex");
        assert_eq!(crate::catalog::is_gemini_image_model(&vertex), description.flags.contains(&LlmFlag::HasImageOutput), "{vertex}");
        let parameters: Vec<_> = description.parameters.iter().map(|p| p.as_unicode().unwrap()).collect();
        assert_eq!(parameters, row.need("parameters").list().iter().map(Jv::string).collect::<Vec<_>>(), "{id_label}");
    }
    for id in result.need("refused").list().iter().map(Jv::string) {
        assert!(!is_direct_gemini(&id), "{id} must keep the static refusal");
    }
}

#[test]
fn direct_gemini_declines_only_effective_client_declarations() {
    let b = budget();
    let project_params = |params: &str| {
        let stored = Stored { fields: vec![
            ("aiModel".into(), Value::Text(t("gemini-2.5-pro", &b))),
            ("applyAdditionalParamsToAll".into(), Value::Bool(true)),
            ("additionalParams".into(), json::parse_json(params, &b).unwrap()),
        ] };
        project(&stored, &b)
    };
    for params in [
        r#"[["tools","json::[{\"codeExecution\":{}},{\"functionDeclarations\":[{\"name\":\"lookup\"}]}]"]]"#,
        r#"[["tools.functionDeclarations","json::[{\"name\":\"lookup\"}]"]]"#,
        r#"[["tools","json::{\"function_declarations\":[{\"name\":\"lookup\"}]}"]]"#,
    ] {
        assert!(matches!(project_params(params), Err(BuildError::Unsupported("tools"))), "{params}");
    }
    for params in [
        r#"[["tools.functionDeclarations","json::[{\"name\":\"lookup\"}]"],["tools","{{none}}"]]"#,
        r#"[["tools","json::[{\"googleMaps\":{}},{\"functionDeclarations\":[]}]"]]"#,
        r#"[["header::tools","json::{\"functionDeclarations\":[{}]}"],["other.functionDeclarations","json::[{}]"]]"#,
    ] {
        project_params(params).unwrap();
    }
}

#[test]
fn projected_google_requests_match_oracle() {
    let b = budget();
    let fixture = parse(REQUESTS, &b);
    let expected = parse(REQUESTS_EXPECTED, &b);
    same_hash(REQUESTS, &expected);
    let (mut refused, mut built, mut thrown, mut declined, mut missing, mut invalid_url) = (Vec::new(), 0, 0, 0, 0, 0);
    for (case, record) in fixture.need("cases").list().iter().zip(observations(&expected)) {
        let id = case.need("id").string();
        assert_eq!(record.need("id").string(), id);
        let model = case.need("model").string();
        if (model != "reverse_proxy" && !is_direct_gemini(&model)) || RUN_ARGUMENTS.iter().any(|field| case.has(field)) { continue; }
        let result = record.need("result");
        let want = result.need("preview");
        let db = Db::new(&fixture, case);
        let stored = Stored {
            fields: FIELDS.iter().filter_map(|&name| {
                let value = if name == "aiModel" { case.need("model") } else { db.get(name)? };
                Some((name.to_owned(), to_value(value, &b)))
            }).collect(),
        };
        let thrown_matches = |text: &Text| {
            assert_eq!(want.need("type").string(), "thrown", "{id}: threw `{}`", s(text));
            let shown = want.need("error").string();
            if id == "stored-signature-throws" {
                assert!(shown.starts_with("SyntaxError:"), "{id}: {shown}");
                assert_eq!(s(text), "Invalid Gemini signature JSON after base64 decoding");
                return;
            }
            assert!(shown.ends_with(&format!(": {}", s(text))), "{id}: threw `{}`, TypeScript `{shown}`", s(text));
        };
        let projected = match project(&stored, &b) {
            Ok(projected) => projected,
            Err(BuildError::Unsupported(name)) => {
                assert!(REFUSED.contains(&(id.as_str(), name)), "{id}: unexpected refusal `{name}`");
                refused.push(id.clone());
                continue;
            }
            Err(BuildError::Thrown(text)) => { thrown_matches(&text); thrown += 1; continue; }
            Err(other) => panic!("{id}: {other:?}"),
        };
        assert!(!REFUSED.iter().any(|(name, _)| *name == id), "{id}: expected a refusal");
        let label = result.get("label").map(Jv::string).unwrap_or_else(|| model.clone());
        assert_eq!(s(&projected.label), label, "{id}: model label");
        let descriptor = projected.model_copy(&b).unwrap();
        assert_eq!(descriptor, model_descriptor(result.need("model"), &b), "{id}: model");
        let messages = case.need("messages").list().iter().map(|item| message(item, &b)).collect();
        let messages = match reformat(messages, &descriptor.flags, &projected.system_replacement(), &b) {
            Ok(messages) => messages,
            Err(BuildError::Thrown(text)) => { thrown_matches(&text); thrown += 1; continue; }
            Err(other) => panic!("{id}: {other:?}"),
        };
        let stream = case.get("stream").is_some_and(Jv::flag);
        let schema = projected.settings.json_schema_enabled.then(|| {
            let raw = db.need("jsonSchema");
            json::parse_json_text(&raw.text(&b), &b).unwrap()
        });
        let call = ProviderCall { model: descriptor, messages, sampling: Vec::new(), bias: Vec::new(), tools: Vec::new(), schema, stream, mode: t("model", &b) };
        let mut inputs = projected.inputs();
        let cached;
        if let Some(vertex) = &projected.vertex {
            assert_eq!(projected.wire_key().len_units(), 0, "{id}: no AI Studio key");
            let now = clock_ms(&case.need("clock").string());
            // Replay the TS fixture's cache as a separate owner input, outside the settings projection.
            match token::plan(db.num("vertexAccessTokenExpires"), now, &vertex.client_email, &vertex.private_key) {
                TokenPlan::Cached => {
                    cached = db.text("vertexAccessToken", &b);
                    inputs.bearer = Some(&cached);
                }
                TokenPlan::Missing => {
                    assert_eq!(want.need("type").string(), "fail", "{id}");
                    assert_eq!(want.need("result").string(), token::MISSING_CREDENTIALS, "{id}");
                    missing += 1;
                    continue;
                }
                TokenPlan::Mint => {
                    // Cases with a token exchange have a mint tape and run in the token replay.
                    let Err(BuildError::Thrown(text)) = token::token_request(&vertex.client_email, &vertex.private_key, now, &b)
                        else { panic!("{id}: expected invalid Vertex credentials") };
                    thrown_matches(&text);
                    thrown += 1;
                    continue;
                }
            }
        }
        let request = match build_request(&call, &inputs, &mut |_| Ok(None), &b) {
            Ok(request) => request,
            Err(BuildError::Thrown(text)) => { thrown_matches(&text); thrown += 1; continue; }
            Err(BuildError::Unsupported(name)) => {
                assert_eq!(case.get("declines").map(Jv::string).as_deref(), Some(name), "{id}: unexpected decline");
                declined += 1;
                continue;
            }
            Err(other) => panic!("{id}: {other:?}"),
        };
        assert!(!case.has("declines"), "{id}: expected a decline");
        assert_eq!(want.need("type").string(), "success", "{id}");
        if request.fetch_error.is_some() {
            assert_eq!(id, "region-with-space-throws");
            assert!(result.need("requests").list().is_empty());
            assert_eq!(result.need("outcome").need("type").string(), "thrown");
            assert_eq!(s(&request.preview(&b).unwrap()), want.need("result").string(), "{id}: preview");
            invalid_url += 1;
            continue;
        }
        let sent = result.need("requests").list().last().expect("the request");
        assert_eq!(request.spec.url, sent.need("url").string(), "{id}: url");
        let headers: Vec<(String, String)> = sent.need("headers").list().iter().map(|pair| (pair.list()[0].string(), pair.list()[1].string())).collect();
        assert_eq!(request.spec.headers, headers, "{id}: headers");
        assert_eq!(String::from_utf8(request.spec.body.clone()).unwrap(), sent.need("body").string(), "{id}: body");
        let kind = if result.need("outcome").need("type").string() == "streaming" { ResponseKind::Sse } else { ResponseKind::Buffered };
        assert_eq!(request.spec.response, kind, "{id}: response kind");
        assert_eq!(s(&request.preview(&b).unwrap()), want.need("result").string(), "{id}: preview");
        // An AI Studio URL carries the key as it is, so `a&b` reads back as two parameters.
        if model == "reverse_proxy" && id != "reverse-proxy-no-url-key-with-ampersand" {
            assert_eq!(s(projected.wire_key()), wire_key(sent), "{id}: wire key");
        }
        built += 1;
    }
    refused.sort();
    let mut table: Vec<_> = REFUSED.iter().map(|(id, _)| id.to_string()).collect();
    table.sort();
    assert_eq!(refused, table, "every refusal in the table is reached");
    assert_eq!((built, thrown, declined, missing, invalid_url), (112, 7, 0, 2, 1), "the replayed cases changed");
}

#[test]
fn vertex_region_cannot_redirect_a_bearer() {
    let b = budget();
    let stored = Stored { fields: vec![
        ("aiModel".into(), Value::Text(t("gemini-2.5-pro-vertex", &b))),
        ("vertexRegion".into(), Value::Text(t("other.invalid/path", &b))),
    ] };
    let projected = project(&stored, &b).unwrap();
    let call = ProviderCall {
        model: projected.model_copy(&b).unwrap(), messages: vec![PromptMessage::new(Role::User, t("hello", &b))],
        sampling: Vec::new(), bias: Vec::new(), tools: Vec::new(), schema: None, stream: false, mode: t("submodel", &b),
    };
    let mut inputs = projected.inputs();
    let bearer = t("synthetic", &b);
    inputs.bearer = Some(&bearer);
    let request = build_request(&call, &inputs, &mut |_| Ok(None), &b).unwrap();
    assert!(request.fetch_error.is_some(), "the stored region changed the Vertex host");
}

/// The `key` query value of a sent AI Studio URL, decoded.
fn wire_key(sent: &Jv) -> String {
    let url = sent.need("url").string();
    let query = url.split_once('?').expect("a query").1;
    let value = query.split('&').find_map(|pair| pair.strip_prefix("key=")).expect("a key");
    let bytes: Vec<u8> = value.replace('+', " ").into_bytes();
    let mut decoded = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%' {
            decoded.push(u8::from_str_radix(std::str::from_utf8(&bytes[at + 1..at + 3]).unwrap(), 16).unwrap());
            at += 3;
        } else {
            decoded.push(bytes[at]);
            at += 1;
        }
    }
    String::from_utf8(decoded).unwrap()
}
