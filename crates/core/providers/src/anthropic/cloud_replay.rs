//! Replays the Ollama Cloud observations of the Anthropic provider oracle (`cloud` in
//! `tests/fixtures/rust-core/providers/anthropic`): `requestOllama` hands `ollamaRequestFormat` 2 to `requestClaude` and 0 to
//! `requestOpenAI`. The native side starts from the stored settings the oracle recorded and runs the Cloud projections.
//! Every case also offers the projections the Claude and OpenAI keys, which no Cloud request carries. The one difference
//! from TypeScript, `cloud-anthropic-key`, is the Messages format with an empty Ollama key: TypeScript sends the Claude
//! key there, and native sends what TypeScript sends when both keys are empty.

use super::project::{project_ollama_cloud, OLLAMA_CLOUD_FIELDS};
use super::request::build_request;
use crate::catalog::{describe, Source};
use crate::common::js::tests::budget;
use crate::common::reformat::reformat;
use crate::common::replay_kit::{lossy, message, parse, same_hash, t, to_value, Jv};
use crate::openai_compatible::project as openai;
use crate::openai_compatible::reformat::reformat as openai_reformat;
use crate::openai_compatible::request::{build_request as openai_build_request, DecodedToolCall};
use risunest_ir::provider::{HttpMethod, ModelDescriptor, ProviderCall, ResponseKind};
use risunest_ir::{Budget, Error, Text, Value};

const CASES: &[u8] = include_bytes!("../../../../../tests/fixtures/rust-core/providers/anthropic/cloud.cases.json");
const EXPECTED: &[u8] = include_bytes!("../../../../../tests/fixtures/rust-core/providers/anthropic/cloud.expected.json");
const CASE_COUNT: usize = 22;
const DIFFERENCES: [(&str, &str); 1] = [("messages-empty-key-sends-the-claude-key", "cloud-anthropic-key")];

struct Stored {
    fields: Vec<(String, Value)>,
    defaults: Vec<(String, Value)>,
}

impl Source for Stored {
    fn get(&self, name: &str) -> Option<&Value> { self.fields.iter().find(|(key, _)| key == name).map(|(_, value)| value) }
    fn default(&self, name: &str) -> Option<&Value> { self.defaults.iter().find(|(key, _)| key == name).map(|(_, value)| value) }
}

/// The recorded settings: the fields the format's projection reads, which is all the app captures, and the offered keys.
fn stored(fields: &[String], offered: &[String], stored: &Jv, defaults: &Jv, b: &Budget) -> Stored {
    let names = fields.iter().chain(offered.iter().filter(|name| !fields.contains(name)));
    Stored {
        fields: names.filter_map(|name| stored.get(name).map(|value| (name.clone(), to_value(value, b)))).collect(),
        defaults: defaults.entries().iter().map(|(name, value)| (name.clone(), to_value(value, b))).collect(),
    }
}

fn s(text: &Text) -> String { lossy(&text.units().collect::<Vec<_>>()) }

struct Sent {
    method: HttpMethod,
    url: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    response: ResponseKind,
    preview: String,
    label: String,
    model: ModelDescriptor,
}

fn send_messages(source: &Stored, messages: &[Jv], stream: bool, b: &Budget) -> Result<Sent, super::BuildError> {
    let projected = project_ollama_cloud(source, b)?;
    let messages = reformat(messages.iter().map(|item| message(item, b)).collect(), &projected.descriptor.flags, &projected.system_replacement(), b)?;
    let call = ProviderCall {
        model: projected.model_copy(b)?, messages, sampling: projected.sampling_copy(b)?, bias: Vec::new(), tools: Vec::new(), schema: None,
        stream, mode: t("model", b),
    };
    let built = build_request(&call, &projected.inputs(), &mut |_| Ok(None), b)?;
    let preview = s(&built.preview(b)?);
    let spec = built.spec;
    Ok(Sent {
        method: spec.method, url: spec.url, headers: spec.headers, body: spec.body, response: spec.response, preview,
        label: s(&projected.label), model: projected.model_copy(b)?,
    })
}

fn send_chat(source: &Stored, messages: &[Jv], stream: bool, b: &Budget) -> Result<Sent, super::BuildError> {
    let mode = t("model", b);
    let projected = openai::project_ollama_cloud(source, describe(&t("ollama-cloud", b), source, b)?, &mode, false, b)?;
    let messages = openai_reformat(messages.iter().map(|item| message(item, b)).collect(), &projected.model.flags, &projected.settings, b)?;
    let call = ProviderCall {
        model: projected.model_copy(b)?, messages, sampling: projected.sampling_copy(b)?, bias: Vec::new(), tools: Vec::new(), schema: None,
        stream, mode,
    };
    let mut decode = |_: &Text| -> Result<Option<DecodedToolCall>, Error> { Ok(None) };
    let multi_gen = projected.multi_gen(false, false);
    let built = openai_build_request(&call, &projected.inputs(&[], multi_gen), &mut decode, b)?;
    let preview = s(&built.preview(b)?);
    let spec = built.spec;
    Ok(Sent {
        method: spec.method, url: spec.url, headers: spec.headers, body: spec.body, response: spec.response, preview,
        label: s(&projected.label), model: projected.model_copy(b)?,
    })
}

#[test]
fn ollama_cloud_requests_match_the_typescript_sends() {
    let b = budget();
    let file = parse(CASES, &b);
    let expected = parse(EXPECTED, &b);
    same_hash(CASES, &expected);
    let names = |key: &str| file.need("fields").need(key).list().iter().map(Jv::string).collect::<Vec<_>>();
    let (messages_fields, chat_fields, offered) = (names("messages"), names("chat"), names("offered"));
    assert_eq!(messages_fields, OLLAMA_CLOUD_FIELDS, "the oracle records the fields the Messages projection reads");
    assert_eq!(chat_fields, [openai::FIELDS, openai::OLLAMA_CLOUD_FIELDS].concat(), "the oracle records the fields the chat projection reads");

    let cases = file.need("cases").list();
    let observed = expected.need("cases").list();
    assert_eq!(cases.len(), observed.len());
    assert_eq!(cases.len(), CASE_COUNT, "the number of Cloud cases changed");
    let defaults = observed[0].need("result").need("defaults");
    let (mut sent, mut differences) = (0, Vec::new());
    for (entry, record) in cases.iter().zip(observed) {
        let id = entry.need("id").string();
        assert_eq!(record.need("id").string(), id);
        let mut result = record.need("result");
        let format = entry.need("format").num();
        let stream = entry.get("stream").is_some_and(Jv::flag);
        let messages = entry.need("messages").list();
        let recorded = result.need("stored");
        let outcome = match format {
            2.0 => send_messages(&stored(&messages_fields, &offered, recorded, defaults, &b), messages, stream, &b),
            0.0 => send_chat(&stored(&chat_fields, &offered, recorded, defaults, &b), messages, stream, &b),
            other => panic!("{id}: format {other}"),
        };
        let built = outcome.unwrap_or_else(|error| panic!("{id}: {error:?}"));
        let sent_text = format!("{} {:?} {} {}", built.url, built.headers, String::from_utf8_lossy(&built.body), built.preview);
        for name in &offered {
            let key = recorded.need(name).string();
            assert!(key.is_empty() || !sent_text.contains(&key), "{id}: the request carries `{name}`");
        }
        if let Some(difference) = entry.get("difference") {
            // TypeScript sends the Claude key here; native sends the request of the twin with both keys empty.
            let claude = format!("Bearer {}", recorded.need("claudeAPIKey").string());
            assert!(result.need("requests").list()[0].need("headers").list().iter().any(|pair| pair.list()[1].string() == claude), "{id}");
            let twin = entry.need("twin").string();
            let (twin_entry, twin_record) = cases.iter().zip(observed).find(|(other, _)| other.need("id").string() == twin).expect("twin case");
            assert_eq!(format!("{:?}", twin_entry.need("messages")), format!("{:?}", entry.need("messages")), "{id}: twin messages");
            assert!(twin_record.need("result").need("stored").need("claudeAPIKey").string().is_empty(), "{id}: twin Claude key");
            result = twin_record.need("result");
            differences.push((id.clone(), difference.string()));
        }
        let requests = result.need("requests").list();
        assert_eq!(requests.len(), 1, "{id}");
        let request = &requests[0];
        assert_eq!(built.method, HttpMethod::Post, "{id}");
        assert_eq!(request.need("method").string(), "POST", "{id}");
        assert_eq!(String::from_utf8(built.body).unwrap(), request.need("body").string(), "{id}: body");
        let headers: Vec<(String, String)> = request.need("headers").list().iter().map(|pair| (pair.list()[0].string(), pair.list()[1].string())).collect();
        assert_eq!(built.headers, headers, "{id}: headers");
        assert_eq!(built.url, request.need("url").string(), "{id}: the URL handed to fetch");
        assert_eq!(built.preview, result.need("preview").need("result").string(), "{id}: preview");
        assert_eq!(built.response == ResponseKind::Sse, result.need("outcome").need("type").string() == "streaming", "{id}: response kind");
        assert_eq!(built.label, result.need("label").string(), "{id}: generation label");
        let model = result.need("model");
        assert_eq!(built.model.internal_id.as_ref().map(s), Some(model.need("internalID").string()), "{id}: internal id");
        let parameters: Vec<String> = built.model.parameters.iter().map(s).collect();
        assert_eq!(parameters, model.need("parameters").list().iter().map(Jv::string).collect::<Vec<_>>(), "{id}: parameters");
        sent += 1;
    }
    let named: Vec<(String, String)> = DIFFERENCES.iter().map(|(id, name)| (id.to_string(), name.to_string())).collect();
    assert_eq!(differences, named, "the named differences from TypeScript changed");
    assert_eq!(sent, CASE_COUNT);
}
