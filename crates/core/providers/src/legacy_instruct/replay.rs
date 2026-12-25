//! Replays the committed TypeScript observations (`tests/fixtures/rust-core/providers/legacy-instruct`) through the
//! native builder, reader and projection. The fixtures are produced by
//! `benchmarks/rust-core-oracles/providers-legacy-instruct.oracle.test.ts` from the real `requestChatDataMain`.

use super::project::{project, FIELDS};
use super::{build_request, read_buffered, LegacyInstructInputs, LegacyInstructOutcome, PREVIEW_RESULT};
use crate::catalog::{self, Source};
use crate::common::js::tests::budget;
use crate::common::owner::{settle, Progress, Settled};
use crate::common::reformat::reformat;
use crate::common::replay_kit::{finish_reasons, message, parse, same_hash, t, to_value, Db, Jv};
use crate::common::BuildError;
use crate::text_completion::testkit::{assert_request, common, ids_of, messages, reply, s};
use risunest_ir::provider::{FailureStage, ProviderCall, ResponseKind};
use risunest_ir::{json, Value};

const CASES: [&[u8]; 3] = [
    include_bytes!("../../../../../tests/fixtures/rust-core/providers/legacy-instruct/requests.cases.json"),
    include_bytes!("../../../../../tests/fixtures/rust-core/providers/legacy-instruct/responses.cases.json"),
    include_bytes!("../../../../../tests/fixtures/rust-core/providers/legacy-instruct/catalog.cases.json"),
];
const EXPECTED: [&[u8]; 3] = [
    include_bytes!("../../../../../tests/fixtures/rust-core/providers/legacy-instruct/requests.expected.json"),
    include_bytes!("../../../../../tests/fixtures/rust-core/providers/legacy-instruct/responses.expected.json"),
    include_bytes!("../../../../../tests/fixtures/rust-core/providers/legacy-instruct/catalog.expected.json"),
];

fn replay(set: usize, check_reply: bool) -> (usize, usize, usize) {
    let b = budget();
    let fixture = parse(CASES[set], &b);
    let expected = parse(EXPECTED[set], &b);
    same_hash(CASES[set], &expected);
    let cases = fixture.need("cases").list();
    let records = expected.need("cases").list();
    assert_eq!(cases.len(), records.len());
    let (mut sent, mut declined, mut replies) = (0, 0, 0);
    for (entry, record) in cases.iter().zip(records) {
        let id = entry.need("id").string();
        assert_eq!(record.need("id").string(), id);
        let result = record.need("result");
        let common = common(&fixture, entry, result.need("model"), &b);
        let formated = messages(entry, &common, &b).expect("reformat");
        let db = &common.db;
        let key = common.ai_model.equals_ascii(b"reverse_proxy").then(|| db.text("proxyKey", &b));
        let openai_key = db.text("openAIKey", &b);
        let call = ProviderCall {
            model: common.descriptor, messages: formated, sampling: Vec::new(), bias: Vec::new(), tools: Vec::new(), schema: None, stream: false, mode: common.mode,
        };
        let inputs = LegacyInstructInputs {
            key: key.as_ref(), openai_key: &openai_key, custom_url: common.custom_url.as_ref(),
            max_tokens: entry.get("maxTokens").map(Jv::num).unwrap_or_else(|| db.num("maxResponse")),
            temperature: db.num("temperature") / 100.0, presence_penalty: db.num("PresensePenalty") / 100.0,
            frequency_penalty: db.num("frequencyPenalty") / 100.0, additional_params: &common.additional_params,
        };
        let preview = result.need("preview");
        // The preview comes after the prompt was written.
        if preview.need("type").string() != "thrown" { assert_eq!(PREVIEW_RESULT, preview.need("result").string(), "{id}: preview"); }
        let decline = entry.get("declines").map(Jv::string);
        let request = match build_request(&call, &inputs, &b) {
            Err(BuildError::Thrown(text)) => {
                assert!(result.need("requests").list().is_empty(), "{id}");
                assert_eq!(result.need("outcome").need("type").string(), "thrown", "{id}");
                // V8 adds the text the write was aimed at.
                assert!(result.need("outcome").need("error").string().starts_with(&format!("TypeError: {}", s(&text))), "{id}: {}", s(&text));
                declined += 1;
                continue;
            }
            Err(other) => panic!("{id}: {other:?}"),
            Ok(request) => request,
        };
        let requests = result.need("requests").list();
        assert_eq!(requests.len(), 1, "{id}");
        assert_request(&id, &request.spec, &requests[0]);
        assert_eq!(request.spec.response, ResponseKind::Buffered, "{id}");
        sent += 1;
        if !check_reply { assert!(decline.is_none(), "{id}: expected the decline"); continue; }
        let scripted = reply(&entry.need("replies").list()[0], &b);
        let http_error = result.need("httpError").text(&b);
        let read = read_buffered(&scripted.borrow(), &http_error, &b);
        let outcome = result.need("outcome");
        if let Some(name) = decline {
            let error = read.expect_err(&format!("{id}: expected the decline `{name}`"));
            assert!(matches!(&error, BuildError::Unsupported(found) if *found == name), "{id}: {error:?}");
            assert!(matches!(settle(error, Progress::default(), FailureStage::BufferedJson), Settled::FallBack(found) if found == name), "{id}");
            assert_eq!(outcome.need("type").string(), "thrown", "{id}");
            declined += 1;
            continue;
        }
        let read = read.unwrap_or_else(|error| panic!("{id}: {error:?}"));
        match (&read.result, outcome.need("type").string().as_str()) {
            (LegacyInstructOutcome::Success(text), "success") => assert!(read.failure.is_none(), "{id}: {}", s(text)),
            (LegacyInstructOutcome::Fail(_), "fail") => assert!(read.failure.is_some(), "{id}"),
            (found, kind) => panic!("{id}: native {found:?}, TypeScript {kind}"),
        }
        let (LegacyInstructOutcome::Success(text) | LegacyInstructOutcome::Fail(text)) = &read.result;
        assert_eq!(s(text), outcome.need("result").string(), "{id}: result");
        assert_eq!([read.finish.as_ref().map(s)], *finish_reasons(outcome), "{id}: finish reason");
        assert!(!outcome.has("noRetry"), "{id}: noRetry");
        replies += 1;
    }
    (sent, declined, replies)
}

#[test]
fn request_bytes_match_the_typescript_requests() {
    assert_eq!(replay(0, false), (25, 4, 0));
}

#[test]
fn buffered_replies_match_the_typescript_outcomes() {
    let b = budget();
    assert_eq!(ids_of(parse(CASES[1], &b).need("cases").list(), "declines"),
        ["missing-choices-throws", "empty-choices-throws", "text-number-declines", "text-missing-declines", "json-null-throws"]);
    assert_eq!(replay(1, true), (18, 5, 13));
}

struct Stored(Vec<(&'static str, Value)>);

impl Source for Stored {
    fn get(&self, name: &str) -> Option<&Value> { self.0.iter().find(|(key, _)| *key == name).map(|(_, value)| value) }
    fn default(&self, _: &str) -> Option<&Value> { None }
}

// The projection reads the stored settings of each main-model case and builds the request TS sent.
#[test]
fn projected_stored_settings_build_the_typescript_requests() {
    let b = budget();
    let fixture = parse(CASES[0], &b);
    let expected = parse(EXPECTED[0], &b);
    let (mut sent, mut threw) = (0, 0);
    for (entry, record) in fixture.need("cases").list().iter().zip(expected.need("cases").list()) {
        let id = entry.need("id").string();
        // A request argument and the reverse proxy are not stored settings of the stock model.
        if entry.has("maxTokens") || entry.need("model").string() != "instructgpt35" { continue; }
        let db = Db::new(&fixture, entry);
        let mut fields: Vec<(&'static str, Value)> = FIELDS.iter().filter(|name| **name != "aiModel")
            .filter_map(|&name| db.get(name).map(|value| (name, to_value(value, &b)))).collect();
        fields.push(("aiModel", to_value(entry.need("model"), &b)));
        let projected = project(&Stored(fields), &b).unwrap();
        assert_eq!(s(&projected.label), "instructgpt35", "{id}");
        let formated = entry.need("messages").list().iter().map(|item| message(item, &b)).collect();
        let formated = reformat(formated, &projected.descriptor.flags, &projected.system_replacement(), &b).unwrap();
        let call = ProviderCall { model: projected.model_copy(&b).unwrap(), messages: formated, sampling: Vec::new(), bias: Vec::new(), tools: Vec::new(), schema: None, stream: false, mode: t("model", &b) };
        match build_request(&call, &projected.inputs(), &b) {
            Err(BuildError::Thrown(_)) => {
                assert_eq!(record.need("result").need("outcome").need("type").string(), "thrown", "{id}");
                threw += 1;
            }
            Ok(built) => {
                let requests = record.need("result").need("requests").list();
                assert_eq!(requests.len(), 1, "{id}: sent requests");
                assert_request(&id, &built.spec, &requests[0]);
                sent += 1;
            }
            Err(other) => panic!("{id}: {other:?}"),
        }
    }
    assert_eq!((sent, threw), (23, 4));
}

#[test]
fn projection_reads_only_the_stock_model_and_redacts_the_key() {
    let b = budget();
    let stored = |model: &str, key: Option<Value>| Stored(std::iter::once(("aiModel", Value::Text(t(model, &b)))).chain(key.map(|key| ("openAIKey", key))).collect());
    for model in ["reverse_proxy", "gpt35", "instructgpt35-response-api", "xcustom:::legacy", ""] {
        assert!(matches!(project(&stored(model, None), &b), Err(BuildError::Unsupported("format"))), "{model}");
    }
    let projected = project(&stored("instructgpt35", Some(Value::Text(t("synthetic-openai-key", &b)))), &b).unwrap();
    assert_eq!(projected.credential().map(s).as_deref(), Some("synthetic-openai-key"));
    assert!(!format!("{projected:?}").contains("synthetic-openai-key"));
    // A key the load leaves empty is no credential.
    assert!(project(&stored("instructgpt35", None), &b).unwrap().credential().is_none());
}

#[test]
fn stock_records_match_the_typescript_catalog() {
    let b = budget();
    let expected = parse(EXPECTED[2], &b);
    same_hash(CASES[2], &expected);
    let records = expected.need("cases").list();
    assert_eq!(records.len(), 4);
    for record in records {
        let id = record.need("id").string();
        let native = catalog::model_record(&t(&id, &b), &Stored(Vec::new()), &b).unwrap();
        let recorded = to_value(record.need("result").need("record"), &b);
        let (native, recorded) = (json::stringify(&native, &b).unwrap().unwrap(), json::stringify(&recorded, &b).unwrap().unwrap());
        assert!(native.equals(&recorded), "{id}: {} != {}", s(&native), s(&recorded));
        let tokenizer = record.need("result").need("record").need("tokenizer").num();
        assert_eq!(catalog::model_tokenizer(&t(&id, &b)).map(f64::from), Some(tokenizer), "{id}");
    }
    assert!(catalog::is_direct_legacy_instruct("instructgpt35") && !catalog::is_direct_legacy_instruct("gpt35"));
    assert!(catalog::is_direct_novelai("novelai") && catalog::is_direct_novelai("novelai_kayra") && !catalog::is_direct_novelai("novelai_clio"));
    assert!(catalog::is_echo("echo_model") && !catalog::is_echo("echo"));
}
