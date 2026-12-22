//! Replays the settings projection set (`projection.cases.json`) recorded by
//! `benchmarks/rust-core-oracles/providers-openai-compatible.oracle.test.ts`. Each case is a stored root; TypeScript
//! loads it with `normalizeDatabaseDefaults` and sends, and the native path reads it through a [`Source`], then runs
//! `describe`, `project`, `reformat` and `build_request`. A case with a `twin` names the stored value the native path
//! reads a wrong-type value as, and is compared with the TypeScript send of the twin root.

use super::js::tests::budget;
use super::project::{project, Projected, FIELDS};
use super::reformat::reformat;
use super::request::{build_request, BuiltRequest, DecodedToolCall};
use super::BuildError;
use crate::catalog::{describe, Source};
use crate::common::replay_kit::{lossy, message, model_descriptor, parse, same_hash, t, to_value, Jv};
use crate::stored;
use risunest_ir::provider::{HttpMethod, ProviderCall, ResponseKind};
use risunest_ir::{Budget, Error, Text, Value};

const CASES: &[u8] = include_bytes!("../../../../../tests/fixtures/rust-core/providers/openai-compatible/projection.cases.json");
const EXPECTED: &[u8] = include_bytes!("../../../../../tests/fixtures/rust-core/providers/openai-compatible/projection.expected.json");

const DECLINED: [(&str, &str); 4] = [
    ("aiModel-absent", "format"), ("aiModel-null", "format"),
    ("customAPIFormat-mistral-declines", "format"), ("customAPIFormat-unknown-declines", "format"),
];
const DIFFERENCES: [&str; 5] = ["malformed-container", "malformed-number", "malformed-sampling", "malformed-text", "unknown-role"];

/// The settings as the app keeps them after a load, restricted to [`FIELDS`]: the projector sees nothing else.
struct Stored {
    fields: Vec<(String, Value)>,
    defaults: Vec<(String, Value)>,
}

impl Source for Stored {
    fn get(&self, name: &str) -> Option<&Value> { self.fields.iter().find(|(key, _)| key == name).map(|(_, value)| value) }
    fn default(&self, name: &str) -> Option<&Value> { self.defaults.iter().find(|(key, _)| key == name).map(|(_, value)| value) }
}

/// `{ ...baseRoot, ...change.set }` without the `change.omit` names.
fn root_of(base: &Jv, change: &Jv) -> Vec<(String, Jv)> {
    let mut root = base.entries().to_vec();
    for (key, value) in change.get("set").map(Jv::entries).unwrap_or(&[]) {
        match root.iter_mut().find(|(name, _)| name == key) {
            Some(slot) => slot.1 = value.clone(),
            None => root.push((key.clone(), value.clone())),
        }
    }
    for name in change.get("omit").map(Jv::list).unwrap_or(&[]) { root.retain(|(key, _)| *key != name.string()); }
    root
}

/// What the load leaves of [`FIELDS`]: a field that is absent or null takes the empty-database value when there is
/// one, a `top_p` that is not a number becomes 1, and `deleteAfterLoad` removes fields afterwards.
fn load(root: &[(String, Jv)], defaults: &Jv, entry: &Jv) -> Vec<(String, Jv)> {
    let deleted: Vec<String> = entry.get("deleteAfterLoad").map(|names| names.list().iter().map(Jv::string).collect()).unwrap_or_default();
    FIELDS.iter().filter(|name| !deleted.iter().any(|gone| gone == *name)).filter_map(|name| {
        let stored = root.iter().find(|(key, _)| key == name).map(|(_, value)| value.clone());
        let mut value = match stored {
            None | Some(Jv::Null) => defaults.get(name).cloned().or(stored),
            some => some,
        };
        if *name == "top_p" && !matches!(value, Some(Jv::Num(_))) { value = Some(Jv::Num(1.0)); }
        value.map(|value| (name.to_string(), value))
    }).collect()
}

fn truthy(value: Option<&Jv>) -> bool {
    match value {
        None | Some(Jv::Null) => false,
        Some(Jv::Bool(flag)) => *flag,
        Some(Jv::Num(number)) => *number != 0.0 && !number.is_nan(),
        Some(Jv::Str(units)) => !units.is_empty(),
        Some(Jv::Arr(_) | Jv::Obj(_)) => true,
    }
}

struct Fixture {
    file: Jv,
    expected: Jv,
}

impl Fixture {
    fn load(b: &Budget) -> Self {
        let file = parse(CASES, b);
        let expected = parse(EXPECTED, b);
        same_hash(CASES, &expected);
        Self { file, expected }
    }
    fn cases(&self) -> impl Iterator<Item = (&Jv, &Jv)> {
        let cases = self.file.need("cases").list();
        let expected = self.expected.need("cases").list();
        assert_eq!(cases.len(), expected.len(), "one observation per projection case");
        cases.iter().zip(expected).map(|(entry, record)| {
            assert_eq!(entry.need("id").string(), record.need("id").string());
            (entry, record.need("result"))
        })
    }
    fn defaults(&self) -> &Jv {
        let (_, result) = self.cases().find(|(entry, _)| entry.has("emptyDatabase")).expect("the empty-database case");
        result.need("stored")
    }
    fn baseline(&self) -> &Jv {
        let (_, result) = self.cases().find(|(entry, _)| entry.need("id").string() == "base").expect("the baseline case");
        result
    }
    fn source(&self, root: &[(String, Jv)], entry: &Jv, b: &Budget) -> Stored {
        let defaults = self.defaults();
        Stored {
            fields: load(root, defaults, entry).iter().map(|(name, value)| (name.clone(), to_value(value, b))).collect(),
            defaults: defaults.entries().iter().map(|(name, value)| (name.clone(), to_value(value, b))).collect(),
        }
    }
}

fn observed_fields(baseline: &Jv, row: &Jv) -> Vec<(String, Jv)> {
    if let Some(stored) = row.get("stored") { return stored.entries().to_vec(); }
    let changes = row.need("storedChanges");
    let set = changes.need("set");
    let removed = changes.need("removed").list();
    FIELDS.iter().filter_map(|name| {
        if removed.iter().any(|key| key.string() == *name) { return None; }
        let value = set.get(name).or_else(|| baseline.get(name))?;
        Some((name.to_string(), value.clone()))
    }).collect()
}

fn s(text: &Text) -> String { lossy(&text.units().collect::<Vec<_>>()) }

/// The caller's part of `requestChatDataMain`: the mode `model` sends with `aiModel`, every other mode with `subModel`.
fn target_of(root: &[(String, Jv)], source: &Stored, mode: &str, b: &Budget) -> Result<Text, BuildError> {
    let target = if mode == "model" {
        stored::text(source.get("aiModel"), b)?
    } else {
        root.iter().find(|(key, _)| key == "subModel").map(|(_, value)| t(&value.string(), b))
    };
    Ok(target.map_or_else(|| Text::from_str("", b), Ok)?)
}

fn send(source: &Stored, root: &[(String, Jv)], target: &Text, mode: &str, messages: &[Jv], stream: bool, b: &Budget) -> Result<(Projected, BuiltRequest), BuildError> {
    let projected = project(source, describe(target, source, b)?, &t(mode, b), b)?;
    let messages = reformat(messages.iter().map(|item| message(item, b)).collect(), &projected.model.flags, &projected.settings, b)?;
    // The owner supplies the parsed schema separately from the projected settings.
    let schema = if projected.settings.json_schema_enabled && !projected.model.flags.contains(&risunest_ir::provider::LlmFlag::NoStructuredOutput) {
        let (_, value) = root.iter().find(|(key, _)| key == "jsonSchema").expect("stored JSON schema");
        Some(risunest_ir::json::parse_json(&value.string(), b)?)
    } else { None };
    let call = ProviderCall {
        model: projected.model_copy(b)?, messages, sampling: projected.sampling_copy(b)?, bias: Vec::new(), tools: Vec::new(), schema,
        stream, mode: t(mode, b),
    };
    let mut decode = |_: &Text| -> Result<Option<DecodedToolCall>, Error> { Ok(None) };
    let multi_gen = projected.multi_gen(false, false);
    let built = build_request(&call, &projected.inputs(&[], multi_gen), &mut decode, b)?;
    Ok((projected, built))
}

/// The observation without the stored record, for comparing a case with its twin.
fn sent_part(result: &Jv) -> String {
    format!("{:?}", result.entries().iter().filter(|(key, _)| key != "storedChanges" && key != "twin").collect::<Vec<_>>())
}

#[test]
fn the_fixture_covers_every_projected_field() {
    let b = budget();
    let fixture = Fixture::load(&b);
    let fields: Vec<String> = fixture.file.need("fields").list().iter().map(Jv::string).collect();
    assert_eq!(fields, FIELDS, "the oracle records the fields the projector reads");
    let ids: Vec<String> = fixture.cases().map(|(entry, _)| entry.need("id").string()).collect();
    for name in FIELDS {
        for kind in ["absent", "null"] { assert!(ids.contains(&format!("{name}-{kind}")), "no `{name}-{kind}` case"); }
    }
}

#[test]
fn the_source_matches_the_loaded_database() {
    let b = budget();
    let fixture = Fixture::load(&b);
    let base = fixture.file.need("baseRoot");
    let baseline = fixture.baseline().need("stored");
    for (entry, result) in fixture.cases().filter(|(entry, _)| !entry.has("emptyDatabase")) {
        let id = entry.need("id").string();
        for (change, observed) in [(Some(entry), Some(result)), (entry.get("twin"), result.get("twin"))] {
            let (Some(change), Some(observed)) = (change, observed) else { continue };
            let loaded = load(&root_of(base, change), fixture.defaults(), entry);
            assert_eq!(format!("{loaded:?}"), format!("{:?}", observed_fields(baseline, observed)), "{id}: the stored fields after the load");
        }
    }
}

#[test]
fn projected_requests_match_the_typescript_sends() {
    let b = budget();
    let fixture = Fixture::load(&b);
    let base = fixture.file.need("baseRoot");
    let messages = fixture.file.need("messages").list();
    let baseline = fixture.baseline();
    let (mut thrown, mut declined, mut classes, mut refused) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for (entry, result) in fixture.cases().filter(|(entry, _)| !entry.has("emptyDatabase")) {
        let id = entry.need("id").string();
        let root = root_of(base, entry);
        let source = fixture.source(&root, entry, &b);
        let mode = entry.get("mode").map(Jv::string).unwrap_or_else(|| "model".to_owned());
        let stream = truthy(root.iter().find(|(key, _)| key == "useStreaming").map(|(_, value)| value));
        let outcome = target_of(&root, &source, &mode, &b).and_then(|target| send(&source, &root, &target, &mode, messages, stream, &b));

        // A wrong-type value differs from its twin in the TypeScript send exactly when the case names a difference.
        if let Some(twin) = result.get("twin") {
            assert_eq!(entry.has("difference"), sent_part(result) != sent_part(twin), "{id}: the difference marker disagrees with the TypeScript sends");
        }
        if let Some(class) = entry.get("difference") { classes.push(class.string()); }
        if entry.has("declines") {
            let name = match id.as_str() {
                // The database defaults both cases to a known Gemini model. Only the OpenAI wire format is unavailable.
                "aiModel-absent" | "aiModel-null" => "format".to_owned(),
                _ => entry.need("declines").string(),
            };
            assert!(matches!(&outcome, Err(BuildError::Unsupported(found)) if *found == name), "{id}: expected the decline `{name}`, got {outcome:?}");
            declined.push((id, name));
            continue;
        }
        let row = result.get("twin").unwrap_or(result);
        let observed = |name| row.get(name).unwrap_or_else(|| baseline.need(name));
        if observed("outcome").has("thrown") {
            assert!(matches!(outcome, Err(BuildError::Thrown(_))), "{id}: TypeScript threw, native gave {outcome:?}");
            thrown.push(id);
            continue;
        }
        let requests = observed("requests").list();
        let (projected, built) = outcome.unwrap_or_else(|error| panic!("{id}: {error:?}"));
        if built.fetch_error.is_some() {
            // `fetch` throws before any request, so `globalFetch` fails.
            assert!(requests.is_empty(), "{id}");
            assert_eq!(observed("outcome").need("type").string(), "fail", "{id}");
            assert_eq!(s(&built.preview(&b).unwrap()), observed("preview").need("result").string(), "{id}: preview");
            refused.push(id);
            continue;
        }
        assert_eq!(requests.len(), 1, "{id}");
        let request = &requests[0];
        assert_eq!(built.spec.method, HttpMethod::Post, "{id}");
        assert_eq!(String::from_utf8(built.spec.body.clone()).unwrap(), request.need("body").string(), "{id}: body");
        let headers: Vec<(String, String)> = request.need("headers").list().iter().map(|pair| (pair.list()[0].string(), pair.list()[1].string())).collect();
        assert_eq!(built.spec.headers, headers, "{id}: headers");
        assert_eq!(built.spec.url, request.need("url").string(), "{id}: the URL handed to fetch");
        assert_eq!(s(&built.preview(&b).unwrap()), observed("preview").need("result").string(), "{id}: preview");
        assert_eq!(built.spec.response == ResponseKind::Sse, observed("outcome").need("type").string() == "streaming", "{id}: response kind");
        let model = observed("model");
        assert_eq!(projected.model, model_descriptor(model, &b), "{id}: model");
        assert_eq!(projected.main_model_has_image_input, model.need("mainImageInput").flag(), "{id}: main model image input");
        assert_eq!(projected.provider_is_openai, model.need("provider").num() == 0.0, "{id}");
        assert_eq!(projected.key_identifier.is_some(), model.has("keyIdentifier"), "{id}");
        assert_eq!(s(&projected.label), observed("label").string(), "{id}: generation label");
    }
    let declined_expected: Vec<(String, String)> = DECLINED.iter().map(|(id, name)| (id.to_string(), name.to_string())).collect();
    assert_eq!(declined, declined_expected, "the declined projection cases changed");
    classes.sort();
    assert_eq!(classes, DIFFERENCES);
    assert_eq!(thrown, ["separate-by-model-missing-throws"], "cases where TypeScript and native both throw");
    assert_eq!(refused, ["forceReplaceUrl-absent", "forceReplaceUrl-null"], "cases whose URL `fetch` refuses");
}

#[test]
fn projected_debug_hides_keys_and_urls() {
    let b = budget();
    let fixture = Fixture::load(&b);
    let (entry, _) = fixture.cases().find(|(entry, _)| entry.need("id").string() == "base").expect("base");
    let source = fixture.source(&root_of(fixture.file.need("baseRoot"), entry), entry, &b);
    let projected = project(&source, describe(&t("reverse_proxy", &b), &source, &b).unwrap(), &t("model", &b), &b).unwrap();
    let shown = format!("{projected:?}");
    for secret in ["sk-synthetic", "proxy.example.test"] { assert!(!shown.contains(secret), "{shown}"); }
    assert!(projected.extract_json(None, true, &b).unwrap().is_none(), "an empty stored extractJson is no extraction");
    let argument = t("answer", &b);
    assert!(projected.extract_json(Some(&argument), false, &b).unwrap().is_none(), "extraction needs a schema");
    assert_eq!(s(&projected.extract_json(Some(&argument), true, &b).unwrap().unwrap()), "answer");
}
