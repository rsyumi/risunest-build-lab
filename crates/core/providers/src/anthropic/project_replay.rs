//! Replays the stored projection captured by the Anthropic provider oracle.

use super::project::{project, FIELDS};
use super::request::build_request;
use crate::catalog::{describe, model_record, Source};
use crate::common::attempts::Next;
use crate::common::js::tests::budget;
use crate::common::reformat::reformat;
use crate::common::replay_kit::{message, parse, same_hash, t, to_value, Jv};
use risunest_ir::provider::ProviderCall;
use risunest_ir::{json, Budget, Value};

const PROJECT: &[u8] = include_bytes!("../../../../../tests/fixtures/rust-core/providers/anthropic/project.cases.json");
const PROJECT_EXPECTED: &[u8] = include_bytes!("../../../../../tests/fixtures/rust-core/providers/anthropic/project.expected.json");
const CATALOG: &[u8] = include_bytes!("../../../../../tests/fixtures/rust-core/providers/anthropic/catalog.cases.json");
const CATALOG_EXPECTED: &[u8] = include_bytes!("../../../../../tests/fixtures/rust-core/providers/anthropic/catalog.expected.json");

const CLAUDE: &str = "synthetic-an1-claude-key";
const PROXY: &str = "synthetic-an1-proxy-key";

#[derive(Default)]
struct Stored {
    fields: Vec<(String, Value)>,
    defaults: Vec<(String, Value)>,
}

impl Source for Stored {
    fn get(&self, name: &str) -> Option<&Value> { self.fields.iter().find(|(key, _)| key == name).map(|(_, value)| value) }
    fn default(&self, name: &str) -> Option<&Value> { self.defaults.iter().find(|(key, _)| key == name).map(|(_, value)| value) }
}

fn fixture_value(name: &str, entry: &Jv, b: &Budget) -> Value {
    if !matches!(name, "claudeAPIKey" | "proxyKey") { return to_value(entry, b); }
    match entry.string().as_str() {
        "claude" => Value::Text(t(CLAUDE, b)),
        "proxy" => Value::Text(t(PROXY, b)),
        "empty" => Value::Text(t("", b)),
        "primitive" => Value::Number(42.0),
        "null" => Value::Null,
        "container" => to_value(&Jv::Obj(Vec::new()), b),
        other => panic!("unknown credential fixture tag {other}"),
    }
}

fn source(base: &Jv, defaults: &Jv, observation: &Jv, b: &Budget) -> Stored {
    let changes = observation.get("changes");
    let set = changes.map(|changes| changes.need("set"));
    let removed = changes.map(|changes| changes.need("removed").list()).unwrap_or(&[]);
    Stored {
        fields: FIELDS.iter().filter_map(|&name| {
            if removed.iter().any(|field| field.string() == name) { return None; }
            let entry = set.and_then(|set| set.get(name)).or_else(|| base.get(name))?;
            Some((name.to_owned(), fixture_value(name, entry, b)))
        }).collect(),
        defaults: defaults.entries().iter().map(|(name, value)| (name.clone(), fixture_value(name, value, b))).collect(),
    }
}

fn value_json(value: &Value, b: &Budget) -> String {
    json::stringify(value, b).unwrap().unwrap().as_unicode().unwrap().to_owned()
}

fn observations(expected: &Jv) -> &[Jv] { expected.need("cases").list() }

fn observed<'a>(observations: &'a [Jv], id: &str) -> &'a Jv {
    observations.iter().find(|record| record.need("id").string() == id).unwrap().need("result")
}

#[test]
fn static_catalog_matches_typescript_records_and_sampling_parameters() {
    let b = budget();
    let expected = parse(CATALOG_EXPECTED, &b);
    same_hash(CATALOG, &expected);
    let entries = observations(&expected)[0].need("result").need("entries").list();
    assert!(!entries.is_empty());
    for row in entries {
        let record = row.need("record");
        let id = record.need("id").text(&b);
        let normal: Stored = Default::default();
        let custom = Stored {
            fields: vec![("enableCustomFlags".into(), Value::Bool(true)), ("customFlags".into(), to_value(row.need("flags"), &b))],
            ..Default::default()
        };
        let id_label = record.need("id").string();
        let expected_record = value_json(&to_value(record, &b), &b);
        assert_eq!(value_json(&model_record(&id, &normal, &b).unwrap(), &b), expected_record, "{id_label}");
        let actual = model_record(&id, &custom, &b).unwrap();
        let mut expected = to_value(record, &b);
        expected.define(t("flags", &b), to_value(row.need("flags"), &b), &b).unwrap();
        assert_eq!(value_json(&actual, &b), value_json(&expected, &b), "{id_label} custom flags");
        let description = describe(&id, &normal, &b).unwrap();
        let parameters: Vec<_> = description.parameters.iter().map(|p| p.as_unicode().unwrap()).collect();
        assert_eq!(parameters, row.need("parameters").list().iter().map(Jv::string).collect::<Vec<_>>(), "{id_label}");
    }
}

#[test]
fn projected_anthropic_requests_and_retries_match_oracle() {
    let b = budget();
    let fixture = parse(PROJECT, &b);
    let expected = parse(PROJECT_EXPECTED, &b);
    same_hash(PROJECT, &expected);
    assert_eq!(fixture.need("fields").list().iter().map(Jv::string).collect::<Vec<_>>(), FIELDS);
    let cases = observations(&expected);
    assert_eq!(cases.len(), fixture.need("cases").list().len());
    let baseline = observed(cases, "default-sonnet");
    let defaults = baseline.need("defaults");
    let base = baseline.need("stored");

    for (case, row) in fixture.need("cases").list().iter().zip(cases) {
        let id = case.need("id").string();
        assert_eq!(id, row.need("id").string());
        let observation = row.need("result");
        let stored = source(base, defaults, observation, &b);
        let projected = project(&stored, &b).unwrap_or_else(|error| panic!("{id}: {error:?}"));
        if let Some(retry) = case.get("retry") {
            let overload = retry.string() == "overload";
            let expected = if observation.need("capped").flag() {
                assert_eq!(id, "retry-malformed-bound");
                observed(cases, "retry-half-overload")
            } else { observation };
            let mut tries = 0.0;
            let mut waits = Vec::new();
            for _ in 0..8 {
                match projected.attempts.after_failure(&mut tries, overload) {
                    Next::Retry { wait_ms } => waits.push(f64::from(wait_ms)),
                    Next::Stop => break,
                }
            }
            assert_eq!(waits.len() + 1, expected.need("attempts").num() as usize, "{id} attempts");
            assert_eq!(waits, expected.need("waits").list().iter().map(Jv::num).collect::<Vec<_>>(), "{id} waits");
            continue;
        }
        let expected = if id == "malformed-number-container" { observed(cases, "absent-max-response") } else { observation };
        let messages = fixture.need("messages").list().iter().map(|m| message(m, &b)).collect();
        let messages = reformat(messages, &projected.descriptor.flags, &projected.system_replacement(), &b).unwrap();
        let inputs = projected.inputs();
        let actual_key = match inputs.key.and_then(|key| key.as_unicode()) {
            Some(CLAUDE) => "claude",
            Some(PROXY) => "proxy",
            Some("42") => "primitive",
            Some("") => "empty",
            None => "missing",
            _ => panic!("{id}: unexpected credential classification"),
        };
        let expected_key = expected.need("key").string();
        let key = match expected_key.as_str() {
            "null" | "missing" => "missing",
            "container" => "empty",
            other => other,
        };
        assert_eq!(actual_key, key, "{id} key selection");
        assert_eq!(projected.label.as_unicode(), Some(expected.need("label").string().as_str()), "{id} label");
        let call = ProviderCall {
            model: describe_for_call(&projected, &b),
            messages,
            sampling: projected.sampling.iter().map(|(key, value)| (key.copy(&b).unwrap(), crate::stored::copy(value, 0, &b).unwrap())).collect(),
            bias: Vec::new(), tools: Vec::new(), schema: None, stream: false, mode: t("model", &b),
        };
        let request = build_request(&call, &inputs, &mut |_| Ok(None), &b).unwrap_or_else(|error| panic!("{id}: {error:?}"));
        let actual = request.preview(&b).unwrap();
        let actual = parse(actual.as_unicode().unwrap().as_bytes(), &b);
        let preview = expected.need("preview");
        for field in ["url", "body"] {
            assert_eq!(value_json(&to_value(actual.need(field), &b), &b), value_json(&to_value(preview.need(field), &b), &b), "{id} {field}");
        }
        let headers = Jv::Obj(actual.need("headers").entries().iter().filter(|(name, _)| name != "x-api-key").cloned().collect());
        assert_eq!(value_json(&to_value(&headers, &b), &b), value_json(&to_value(preview.need("headers"), &b), &b), "{id} headers");
        let sent_key = actual.need("headers").need("x-api-key").string();
        if let Some(wire_key) = expected.get("wireKey") {
            match wire_key.string().as_str() {
                "claude" => assert!(sent_key == CLAUDE, "{id}: changed a valid wire key"),
                "empty" => assert!(sent_key.is_empty(), "{id}: changed an explicit empty wire key"),
                "literal-undefined" | "literal-null" | "missing" => {
                    assert!(inputs.key.is_none(), "{id}: absent credential became a stored key");
                }
                tag => panic!("{id}: unexpected direct Fetch key tag {tag}"),
            }
        }
        let expected_wire = match key { "claude" => CLAUDE, "proxy" => PROXY, "primitive" => "42", _ => "" };
        assert!(sent_key == expected_wire, "{id}: built request changed the projected key");
    }
}

fn describe_for_call(projected: &super::project::Projected, b: &Budget) -> risunest_ir::provider::ModelDescriptor {
    let model = &projected.descriptor;
    risunest_ir::provider::ModelDescriptor {
        id: model.id.copy(b).unwrap(),
        internal_id: model.internal_id.as_ref().map(|id| id.copy(b).unwrap()),
        format: model.format,
        flags: model.flags.clone(),
        parameters: model.parameters.iter().map(|name| name.copy(b).unwrap()).collect(),
        endpoint: None,
    }
}

#[test]
fn projected_settings_debug_hides_credentials_and_custom_headers() {
    let b = budget();
    let secret_url = "https://example.invalid/claude?k=synthetic-an1-url-token";
    let secret_header = "synthetic-an1-custom-header";
    let value = |text| Value::Text(t(text, &b));
    let stored = Stored {
        fields: vec![
            ("aiModel".into(), value("reverse_proxy")), ("customAPIFormat".into(), Value::Number(2.0)),
            ("proxyKey".into(), value(PROXY)), ("forceReplaceUrl".into(), value(secret_url)),
            ("additionalParams".into(), to_value(&Jv::Arr(vec![Jv::Arr(vec![
                Jv::Str("header::x-extra".encode_utf16().collect()), Jv::Str(secret_header.encode_utf16().collect()),
            ])]), &b)),
        ],
        ..Default::default()
    };
    let projected = project(&stored, &b).unwrap();
    let debug = format!("{projected:?}");
    assert!(debug.contains("<redacted>"));
    for secret in [PROXY, secret_url, secret_header] {
        assert!(!debug.contains(secret), "projected Debug exposed a credential");
    }
}
