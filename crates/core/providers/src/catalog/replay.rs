//! Replays the model lookup sets recorded by `benchmarks/rust-core-oracles/providers-models.oracle.test.ts`: the record
//! of every id kind, then the request it sends, with the page's report as [`Source::reported_model`] answers it.

use super::{describe, flag_of, format_of, model_record, model_tokenizer, LiveModel, Reported, Source};
use crate::common::js::tests::budget;
use crate::common::replay_kit::{message, parse, same_hash, t, to_value, Db, Jv};
use crate::{anthropic, google, openai_compatible};
use risunest_ir::provider::{LlmFormat, ProviderCall};
use risunest_ir::{json, Budget, Text, Value};

const RECORDS: &[u8] = include_bytes!("../../../../../tests/fixtures/rust-core/providers/models/records.cases.json");
const RECORDS_EXPECTED: &[u8] = include_bytes!("../../../../../tests/fixtures/rust-core/providers/models/records.expected.json");
const REQUESTS: &[u8] = include_bytes!("../../../../../tests/fixtures/rust-core/providers/models/requests.cases.json");
const REQUESTS_EXPECTED: &[u8] = include_bytes!("../../../../../tests/fixtures/rust-core/providers/models/requests.expected.json");

struct Stored {
    fields: Vec<(String, Value)>,
    models: Vec<(Text, Option<LiveModel>)>,
}

impl Source for Stored {
    fn get(&self, name: &str) -> Option<&Value> { self.fields.iter().rev().find(|(key, _)| key == name).map(|(_, value)| value) }
    fn default(&self, _: &str) -> Option<&Value> { None }
    fn reported_model(&self, id: &Text) -> Option<Reported<'_>> {
        self.models.iter().find(|(name, _)| name.equals(id)).map(|(_, live)| live.as_ref().map_or(Reported::Unlisted, Reported::Live))
    }
}

fn live(model: &Jv) -> LiveModel {
    let text = |key: &str| model.need(key).string();
    let numbers = |key: &str| model.need(key).list().iter().map(Jv::num);
    LiveModel {
        name: text("name"), short_name: text("shortName"), internal_id: text("internalID"), provider: model.need("provider").num() as u8,
        format: format_of(model.need("format").num()).unwrap(), flags: numbers("flags").map(|flag| flag_of(flag).unwrap()).collect(),
        parameters: model.need("parameters").list().iter().map(Jv::string).collect(), tokenizer: model.need("tokenizer").num() as u8,
    }
}

fn stored(fixture: &Jv, entry: &Jv, models: &str, b: &Budget) -> Stored {
    let db = Db::new(fixture, entry);
    let fields = [Some(db.base), db.over].into_iter().flatten().flat_map(Jv::entries).map(|(key, value)| (key.clone(), to_value(value, b))).collect();
    let models = parse(models.as_bytes(), b).list().iter().map(|model| (model.need("id").text(b), model.get("live").map(live))).collect();
    Stored { fields, models }
}

fn cases<'a>(fixture: &'a Jv, expected: &'a Jv) -> impl Iterator<Item = (String, &'a Jv, &'a Jv)> {
    let (cases, expected) = (fixture.need("cases").list(), expected.need("cases").list());
    assert_eq!(cases.len(), expected.len());
    cases.iter().zip(expected).map(|(entry, row)| {
        assert_eq!(entry.need("id").string(), row.need("id").string());
        (entry.need("id").string(), entry, row.need("result"))
    })
}

fn stringify(value: &Value, b: &Budget) -> String { json::stringify(value, b).unwrap().unwrap().as_unicode().unwrap().to_owned() }

#[test]
fn every_kind_of_model_id_has_the_typescript_record() {
    let b = budget();
    let (fixture, expected) = (parse(RECORDS, &b), parse(RECORDS_EXPECTED, &b));
    same_hash(RECORDS, &expected);
    for (case, entry, result) in cases(&fixture, &expected) {
        let source = stored(&fixture, entry, &result.need("host").string(), &b);
        let models = result.need("models").list();
        assert!(!models.is_empty(), "{case}");
        for line in models {
            let line = parse(line.string().as_bytes(), &b);
            let record = line.need("record");
            let id = record.need("id").text(&b);
            let label = format!("{case} {:?}", record.need("id").string());
            let actual = model_record(&id, &source, &b).unwrap_or_else(|error| panic!("{label}: {error:?}"));
            assert_eq!(stringify(&actual, &b), stringify(&to_value(record, &b), &b), "{label}");
            let described = describe(&id, &source, &b).unwrap();
            let parameters: Vec<_> = described.parameters.iter().map(|name| name.as_unicode().unwrap().to_owned()).collect();
            assert_eq!(parameters, line.need("parameters").list().iter().map(Jv::string).collect::<Vec<_>>(), "{label}");
            assert_eq!(described.internal_id.unwrap().as_unicode().unwrap(), record.need("internalID").string(), "{label}");
            assert_eq!(described.format as u8 as f64, record.need("format").num(), "{label}");
            assert_eq!(described.flags.iter().map(|flag| f64::from(*flag as u8)).collect::<Vec<_>>(),
                record.need("flags").list().iter().map(Jv::num).collect::<Vec<_>>(), "{label}");
            assert_eq!(described.endpoint.map(|text| text.as_unicode().unwrap().to_owned()), line.get("endpoint").map(Jv::string), "{label}");
            if entry.has("starting") { assert_eq!(model_tokenizer(&id).map(f64::from), Some(record.need("tokenizer").num()), "{label}"); }
        }
    }
}

#[test]
fn every_kind_of_model_sends_the_typescript_request() {
    let b = budget();
    let (fixture, expected) = (parse(REQUESTS, &b), parse(REQUESTS_EXPECTED, &b));
    same_hash(REQUESTS, &expected);
    for (case, entry, result) in cases(&fixture, &expected) {
        let mut source = stored(&fixture, entry, &result.need("host").string(), &b);
        let id = entry.need("model").text(&b);
        let mode = t("model", &b);
        source.fields.push(("aiModel".into(), Value::Text(entry.get("mainModel").unwrap_or(entry.need("model")).text(&b))));
        let descriptor = describe(&id, &source, &b).unwrap_or_else(|error| panic!("{case}: {error:?}"));
        let messages = || fixture.need("messages").list().iter().map(|item| message(item, &b)).collect::<Vec<_>>();
        let call = |model, messages, sampling| ProviderCall { model, messages, sampling, bias: Vec::new(), tools: Vec::new(), schema: None,
            stream: entry.get("stream").is_some_and(Jv::flag), mode: t("model", &b) };
        let request = match descriptor.format {
            LlmFormat::Anthropic => {
                let projected = anthropic::project::project(&source, &b).unwrap();
                assert_eq!(projected.label.as_unicode().unwrap(), result.need("label").string(), "{case}");
                let messages = crate::common::reformat::reformat(messages(), &projected.descriptor.flags, &projected.system_replacement(), &b).unwrap();
                let call = call(projected.model_copy(&b).unwrap(), messages, projected.sampling_copy(&b).unwrap());
                anthropic::request::build_request(&call, &projected.inputs(), &mut |_| Ok(None), &b)
            }
            LlmFormat::GoogleCloud => {
                let projected = google::project::project(&source, &b).unwrap();
                assert_eq!(projected.label.as_unicode().unwrap(), result.need("label").string(), "{case}");
                let messages = crate::common::reformat::reformat(messages(), &projected.descriptor.flags, &projected.system_replacement(), &b).unwrap();
                let call = call(projected.model_copy(&b).unwrap(), messages, Vec::new());
                google::request::build_request(&call, &projected.inputs(), &mut |_| Ok(None), &b)
            }
            _ => {
                let projected = openai_compatible::project::project(&source, descriptor, &mode, &b).unwrap_or_else(|error| panic!("{case}: {error:?}"));
                assert_eq!(projected.label.as_unicode().unwrap(), result.need("label").string(), "{case}");
                let messages = openai_compatible::reformat::reformat(messages(), &projected.model.flags, &projected.settings, &b).unwrap();
                let call = call(projected.model_copy(&b).unwrap(), messages, projected.sampling_copy(&b).unwrap());
                if projected.model.format == LlmFormat::OpenAIResponseAPI {
                    projected.build_responses_request(&call, &mut |_| Ok(None), &b)
                } else {
                    let multi_gen = projected.multi_gen(false, false);
                    openai_compatible::request::build_request(&call, projected.inputs(&[], multi_gen), &mut |_| Ok(None), &b)
                }
            }
        }.unwrap_or_else(|error| panic!("{case}: {error:?}"));
        assert_eq!(request.preview(&b).unwrap().as_unicode().unwrap(), result.need("preview").string(), "{case}");
    }
}
