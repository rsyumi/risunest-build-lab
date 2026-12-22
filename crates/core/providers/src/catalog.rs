//! `getModelInfo(id)` (`src/ts/model/modellist.ts`) for the model ids the native route serves, and the settings
//! [`Source`] the catalog and the projectors read.
//!
//! An id the catalog does not hold is [`BuildError::Unsupported`] `model`, where TS would
//! return a generic fallback descriptor. Ids that depend on stored settings (`xcustom:::` from `customModels`) resolve
//! before the static table, so adding them, `openrouter` or a generated table does not change callers.

use crate::common::BuildError;
use crate::stored;
use risunest_ir::provider::{LlmFlag, LlmFormat, ModelDescriptor};
use risunest_ir::{Budget, OwnedVec, Text, Value};

mod anthropic;
mod cohere;
mod deepinfra;
mod deepseek;
mod google;
mod mistral;
mod openai;
mod text_template;
mod novelai;
mod novellist;
mod echo;

/// The stored database fields a projector reads, by their TS names ([`crate::openai_compatible::project::FIELDS`]).
pub trait Source {
    /// The stored value after the defaults an empty database normalizes to: a field that is absent or null and has
    /// such a default answers the default. `None` is an absent field without one.
    fn get(&self, name: &str) -> Option<&Value>;
    /// The value an empty database normalizes `name` to, which a projector reads in place of a stored value of the
    /// wrong type. `None` when TS sets no default.
    fn default(&self, name: &str) -> Option<&Value>;
    /// Flags from the registered V3 provider for the stored `aiModel`, when it is a plugin model.
    fn main_plugin_flags(&self) -> Option<&[LlmFlag]> { None }
}

/// `LLMProvider` (`src/ts/model/types.ts`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Provider { OpenAI = 0, Anthropic = 1, GoogleCloud = 2, VertexAI = 3, AsIs = 4, Mistral = 5, Cohere = 7, Aws = 11, DeepSeek = 12, DeepInfra = 13, NanoGPT = 15, Ollama = 16,
    NovelList = 6, NovelAI = 8, Horde = 10, Echo = 14 }

/// One `LLMModels` entry with the fields [`ModelDescriptor`] does not carry.
pub(crate) struct Entry {
    pub(crate) id: &'static str,
    pub(crate) name: &'static str,
    pub(crate) short_name: Option<&'static str>,
    pub(crate) internal_id: Option<&'static str>,
    pub(crate) tokenizer: u8,
    pub(crate) provider: Provider,
    pub(crate) format: LlmFormat,
    pub(crate) flags: &'static [LlmFlag],
    pub(crate) parameters: &'static [&'static str],
    pub(crate) key_identifier: Option<&'static str>,
}

const CUSTOM_PARAMETERS: &[&str] = &["temperature", "top_p", "frequency_penalty", "presence_penalty", "repetition_penalty",
    "min_p", "top_a", "top_k", "thinking_tokens"];

const ENTRIES: &[Entry] = &[Entry {
    id: "custom",
    name: "Plugin Legacy",
    short_name: None,
    internal_id: None,
    tokenizer: 0,
    provider: Provider::AsIs,
    format: LlmFormat::Plugin,
    flags: &[LlmFlag::HasFullSystemPrompt],
    parameters: CUSTOM_PARAMETERS,
    key_identifier: None,
}, Entry {
    id: "reverse_proxy",
    name: "Custom API",
    short_name: None,
    internal_id: None,
    tokenizer: 0,
    provider: Provider::AsIs,
    format: LlmFormat::OpenAICompatible,
    flags: &[LlmFlag::HasFullSystemPrompt, LlmFlag::HasStreaming],
    parameters: CUSTOM_PARAMETERS,
    key_identifier: None,
}, Entry {
    id: "openrouter",
    name: "OpenRouter",
    short_name: None,
    internal_id: None,
    tokenizer: 0,
    provider: Provider::AsIs,
    format: LlmFormat::OpenAICompatible,
    flags: &[LlmFlag::HasFullSystemPrompt, LlmFlag::HasImageInput, LlmFlag::HasStreaming],
    parameters: &["temperature", "top_p", "frequency_penalty", "presence_penalty", "repetition_penalty", "min_p", "top_a", "top_k"],
    key_identifier: None,
}, Entry {
    id: "nanogpt",
    name: "NanoGPT",
    short_name: None,
    internal_id: None,
    tokenizer: 0,
    provider: Provider::NanoGPT,
    format: LlmFormat::NanoGPT,
    flags: &[LlmFlag::HasFullSystemPrompt, LlmFlag::HasImageInput, LlmFlag::HasStreaming, LlmFlag::OAICompletionTokens],
    parameters: &["temperature", "top_p", "frequency_penalty", "presence_penalty"],
    key_identifier: None,
}, Entry {
    id: "ollama-hosted",
    name: "Local",
    short_name: None,
    internal_id: None,
    tokenizer: 0,
    provider: Provider::Ollama,
    format: LlmFormat::Ollama,
    flags: &[LlmFlag::HasFullSystemPrompt, LlmFlag::HasStreaming],
    parameters: &["temperature", "top_p", "frequency_penalty", "presence_penalty"],
    key_identifier: None,
}, Entry {
    id: "ollama-cloud",
    name: "Cloud",
    short_name: None,
    internal_id: None,
    tokenizer: 0,
    provider: Provider::Ollama,
    format: LlmFormat::Ollama,
    flags: &[LlmFlag::HasFullSystemPrompt, LlmFlag::HasStreaming],
    parameters: &["temperature", "top_p", "frequency_penalty", "presence_penalty"],
    key_identifier: None,
}];

/// `LLMFlags` in TS number order.
const FLAGS: [LlmFlag; 28] = [
    LlmFlag::HasImageInput, LlmFlag::HasImageOutput, LlmFlag::HasAudioInput, LlmFlag::HasAudioOutput, LlmFlag::HasPrefill,
    LlmFlag::HasCache, LlmFlag::HasFullSystemPrompt, LlmFlag::HasFirstSystemPrompt, LlmFlag::HasStreaming,
    LlmFlag::RequiresAlternateRole, LlmFlag::MustStartWithUserInput, LlmFlag::PoolSupported, LlmFlag::HasVideoInput,
    LlmFlag::OAICompletionTokens, LlmFlag::DeveloperRole, LlmFlag::GeminiThinking, LlmFlag::GeminiBlockOff,
    LlmFlag::DeepSeekPrefix, LlmFlag::DeepSeekThinkingInput, LlmFlag::DeepSeekThinkingOutput, LlmFlag::NoCivilIntegrity,
    LlmFlag::ClaudeThinking, LlmFlag::ClaudeAdaptiveThinking, LlmFlag::ClaudeXHighEffort, LlmFlag::DeepSeekThinkingToggle,
    LlmFlag::NoStructuredOutput, LlmFlag::GeminiThinkingNoMinimal, LlmFlag::ClaudeThinkingOnByDefault,
];

/// A numeric flag from a stored override or a registered plugin model.
pub fn flag_of(number: f64) -> Option<LlmFlag> {
    (number.fract() == 0.0 && (0.0..FLAGS.len() as f64).contains(&number)).then(|| FLAGS[number as usize])
}

/// `LLMFormat` in TS number order.
const FORMATS: [LlmFormat; 24] = [
    LlmFormat::OpenAICompatible, LlmFormat::OpenAILegacyInstruct, LlmFormat::Anthropic, LlmFormat::AnthropicLegacy,
    LlmFormat::Mistral, LlmFormat::GoogleCloud, LlmFormat::VertexAIGemini, LlmFormat::NovelList, LlmFormat::Cohere,
    LlmFormat::NovelAI, LlmFormat::WebLLM, LlmFormat::OobaLegacy, LlmFormat::Plugin, LlmFormat::Ooba, LlmFormat::Kobold,
    LlmFormat::Ollama, LlmFormat::Horde, LlmFormat::AWSBedrockClaude, LlmFormat::OpenAIResponseAPI, LlmFormat::Echo,
    LlmFormat::NanoGPT, LlmFormat::NanoGPTResponses, LlmFormat::NanoGPTMessages, LlmFormat::NanoGPTLegacy,
];

/// The `LLMFormat` with this TS number, compared as the `switch` in `requestChatDataMain` compares it.
pub(crate) fn format_of(number: f64) -> Option<LlmFormat> {
    (number.fract() == 0.0 && (0.0..FORMATS.len() as f64).contains(&number)).then(|| FORMATS[number as usize])
}

fn direct_responses_entry(id: &str) -> Option<&'static Entry> {
    let base = id.strip_suffix("-response-api")?;
    openai::CHAT.iter().find(|entry| entry.id == base)
}

fn direct_vertex_entry(id: &str) -> Option<&'static Entry> {
    let base = id.strip_suffix("-vertex")?;
    google::ENTRIES.iter().find(|entry| entry.id == base)
}

pub(crate) fn entry(id: &Text) -> Option<&'static Entry> {
    ENTRIES.iter().chain(anthropic::ENTRIES).chain(deepseek::ENTRIES).chain(deepinfra::ENTRIES).chain(google::ENTRIES)
        .chain(openai::CHAT).chain(mistral::ENTRIES).chain(text_template::ENTRIES).chain(novelai::ENTRIES).chain(novellist::ENTRIES)
        .chain(openai::LEGACY_INSTRUCT).chain(echo::ENTRIES).chain(cohere::ENTRIES).find(|entry| id.equals_ascii(entry.id.as_bytes()))
        .or_else(|| id.as_unicode().and_then(direct_responses_entry))
        .or_else(|| id.as_unicode().and_then(direct_vertex_entry))
}

/// Whether the static catalog entry uses the direct OpenAI Chat Completions API.
pub fn is_direct_openai_chat(id: &str) -> bool { openai::CHAT.iter().any(|entry| entry.id == id) }

/// Stock DeepSeek Beta Chat Completions models.
pub fn is_direct_deepseek(id: &str) -> bool { deepseek::ENTRIES.iter().any(|entry| entry.id == id) }

/// Stock DeepInfra OpenAI-compatible Chat Completions models.
pub fn is_direct_deepinfra(id: &str) -> bool { deepinfra::ENTRIES.iter().any(|entry| entry.id == id) }

/// Stock Responses twins generated from the static OpenAI Chat Completions catalog.
pub fn is_direct_openai_responses(id: &str) -> bool { direct_responses_entry(id).is_some() }

/// Whether the static catalog entry uses the direct Anthropic Messages API, which TS also sends the legacy models through.
pub fn is_direct_anthropic(id: &str) -> bool {
    anthropic::ENTRIES.iter().any(|entry| entry.id == id && entry.provider == Provider::Anthropic
        && matches!(entry.format, LlmFormat::Anthropic | LlmFormat::AnthropicLegacy))
}

/// Stock AWS Bedrock Claude models, signed and sent to the regional Bedrock endpoint.
pub fn is_bedrock_claude(id: &str) -> bool {
    anthropic::ENTRIES.iter().any(|entry| entry.id == id && entry.provider == Provider::Aws
        && entry.format == LlmFormat::AWSBedrockClaude)
}

fn direct_gemini_entry(id: &str) -> Option<&'static Entry> {
    google::ENTRIES.iter().find(|entry| entry.id == id).or_else(|| direct_vertex_entry(id))
}

/// Stock Google AI Studio models and their Vertex AI twins.
pub fn is_direct_gemini(id: &str) -> bool {
    direct_gemini_entry(id).is_some()
}

pub fn is_gemini_image_model(id: &str) -> bool {
    direct_gemini_entry(id).is_some_and(|entry| entry.flags.contains(&LlmFlag::HasImageOutput))
}

/// Stock models of the Mistral API.
pub fn is_direct_mistral(id: &str) -> bool { mistral::ENTRIES.iter().any(|entry| entry.id == id) }

/// The stock Kobold, Ooba and Mancer models, which send the rendered chat template.
pub fn is_text_template(id: &str) -> bool { text_template::ENTRIES.iter().any(|entry| entry.id == id) }

/// Stock models of the NovelList text API.
pub fn is_direct_novellist(id: &str) -> bool { novellist::ENTRIES.iter().any(|entry| entry.id == id) }

/// Stock models of the NovelAI text API.
pub fn is_direct_novelai(id: &str) -> bool { novelai::ENTRIES.iter().any(|entry| entry.id == id) }

/// The stock OpenAI model of the legacy Completions API.
pub fn is_direct_legacy_instruct(id: &str) -> bool { openai::LEGACY_INSTRUCT.iter().any(|entry| entry.id == id) }

/// The developer Echo model.
pub fn is_echo(id: &str) -> bool { echo::ENTRIES.iter().any(|entry| entry.id == id) }

/// Stock models of the Cohere `v1/chat` API.
pub fn is_direct_cohere(id: &str) -> bool { cohere::ENTRIES.iter().any(|entry| entry.id == id) }

/// Horde model ids come from the worker list, outside the static catalog.
const HORDE_PREFIX: &str = "horde:::";

pub fn is_horde(id: &str) -> bool { id.starts_with(HORDE_PREFIX) }

fn horde_id(id: &Text) -> bool { id.units().take(HORDE_PREFIX.len()).eq(HORDE_PREFIX.encode_utf16()) }

pub fn model_tokenizer(id: &Text) -> Option<u8> {
    if horde_id(id) { return Some(0); }
    entry(id).map(|entry| entry.tokenizer)
}

pub(crate) fn custom_model<'a>(id: &Text, source: &'a dyn Source) -> Option<&'a Value> {
    if !crate::common::js::starts_with(id, "xcustom:::") { return None; }
    stored::items(source.get("customModels")).iter().find(|record|
        matches!(stored::named(Some(record), "id"), Some(Value::Text(key)) if key.equals(id)))
}

fn flags(items: Option<&Value>) -> Vec<LlmFlag> {
    stored::items(items).iter().filter_map(|item| match item {
        Value::Number(number) => flag_of(*number),
        _ => None,
    }).collect()
}

// The generated model IDs keep the base entry's internal ID, short name and sampling parameters.
fn model_format(model_id: &Text, entry: &Entry) -> LlmFormat {
    if model_id.as_unicode().is_some_and(is_direct_openai_responses) { LlmFormat::OpenAIResponseAPI }
    else if model_id.as_unicode().and_then(direct_vertex_entry).is_some() { LlmFormat::VertexAIGemini }
    else { entry.format }
}

/// `getModelInfo(id)`: the catalog entry, with `db.customFlags` as its flags when `db.enableCustomFlags` is set. A
/// stored flag that is not one of the `LLMFlags` numbers matches no flag, as `flags.includes` finds none for it.
pub fn describe(model_id: &Text, source: &dyn Source, budget: &Budget) -> Result<ModelDescriptor, BuildError> {
    // Dynamic models bypass the custom flags override in getModelInfo.
    if horde_id(model_id) {
        return Ok(ModelDescriptor {
            id: model_id.copy(budget)?, internal_id: Some(model_id.slice(HORDE_PREFIX.len(), model_id.len_units(), budget)?),
            format: LlmFormat::Horde, flags: Vec::new(), endpoint: None,
            parameters: ["temperature", "top_p", "frequency_penalty", "presence_penalty"].into_iter()
                .map(|key| Text::from_str(key, budget)).collect::<Result<_, _>>()?,
        });
    }
    if let Some(record) = custom_model(model_id, source) {
        let field = |key| stored::named(Some(record), key);
        let format = match field("format") {
            Some(Value::Number(number)) => format_of(*number),
            _ => None,
        }.ok_or(BuildError::Unsupported("model"))?;
        return Ok(ModelDescriptor {
            id: model_id.copy(budget)?,
            internal_id: stored::text(field("internalId"), budget)?,
            format, flags: flags(field("flags")),
            parameters: CUSTOM_PARAMETERS.iter().map(|name| Text::from_str(name, budget)).collect::<Result<_, _>>()?,
            endpoint: None,
        });
    }
    let entry = entry(model_id).ok_or(BuildError::Unsupported("model"))?;
    let format = model_format(model_id, entry);
    let flags = if stored::truthy(source.get("enableCustomFlags")) {
        flags(source.get("customFlags"))
    } else {
        let mut flags = entry.flags.to_vec();
        if format == LlmFormat::OpenAIResponseAPI { flags.push(LlmFlag::HasPrefill); }
        flags
    };
    Ok(ModelDescriptor {
        id: model_id.copy(budget)?,
        internal_id: Some(Text::from_str(entry.internal_id.unwrap_or(entry.id), budget)?),
        format,
        flags,
        parameters: entry.parameters.iter().map(|name| Text::from_str(name, budget)).collect::<Result<_, _>>()?,
        endpoint: match entry.provider {
            Provider::DeepSeek => Some(Text::from_str(deepseek::ENDPOINT, budget)?),
            Provider::DeepInfra => Some(Text::from_str(deepinfra::ENDPOINT, budget)?),
            _ => None,
        },
    })
}

/// The fields read by the CBS model functions. Custom flags retain the stored array, including values that do
/// not match a request flag. The reverse proxy's format changes only when the request is built.
pub fn model_record(model_id: &Text, source: &dyn Source, budget: &Budget) -> Result<Value, BuildError> {
    if let Some(custom) = custom_model(model_id, source) {
        let mut record = Value::Object(OwnedVec::new(budget)?);
        for (key, field) in [("id", "id"), ("name", "name"), ("shortName", "name"), ("internalID", "internalId"),
            ("format", "format"), ("flags", "flags"), ("tokenizer", "tokenizer")] {
            if let Some(value) = stored::named(Some(custom), field) {
                record.define(Text::from_str(key, budget)?, stored::copy(value, 0, budget)?, budget)?;
            }
        }
        record.define(Text::from_str("provider", budget)?, Value::Number(Provider::AsIs as u8 as f64), budget)?;
        return Ok(record);
    }
    let text = |value| Text::from_str(value, budget).map(Value::Text);
    if horde_id(model_id) {
        let name = model_id.slice(HORDE_PREFIX.len(), model_id.len_units(), budget)?;
        let mut record = Value::Object(OwnedVec::new(budget)?);
        for (key, value) in [
            ("id", Value::Text(model_id.copy(budget)?)), ("name", Value::Text(name.copy(budget)?)),
            ("shortName", Value::Text(name.copy(budget)?)), ("internalID", Value::Text(name)), ("provider", Value::Number(Provider::Horde as u8 as f64)),
            ("format", Value::Number(LlmFormat::Horde as u8 as f64)), ("flags", Value::Array(OwnedVec::new(budget)?)),
            ("tokenizer", Value::Number(0.0)),
        ] {
            record.define(Text::from_str(key, budget)?, value, budget)?;
        }
        return Ok(record);
    }
    let entry = entry(model_id).ok_or(BuildError::Unsupported("model"))?;
    let format = model_format(model_id, entry);
    let responses = format == LlmFormat::OpenAIResponseAPI;
    let vertex = format == LlmFormat::VertexAIGemini;
    let flags = if stored::truthy(source.get("enableCustomFlags")) {
        match source.get("customFlags") {
            Some(value @ Value::Array(_)) => stored::copy(value, 0, budget)?,
            _ => Value::Array(OwnedVec::new(budget)?),
        }
    } else {
        let mut flags = OwnedVec::new(budget)?;
        for flag in entry.flags { flags.push(Value::Number(*flag as u8 as f64))?; }
        if responses { flags.push(Value::Number(LlmFlag::HasPrefill as u8 as f64))?; }
        Value::Array(flags)
    };
    let twin_name;
    let name = if responses {
        twin_name = format!("{} (Response API)", entry.name);
        twin_name.as_str()
    } else if vertex {
        twin_name = format!("{} Vertex", entry.name);
        twin_name.as_str()
    } else { entry.name };
    let provider = if vertex { Provider::VertexAI } else { entry.provider };
    let mut record = Value::Object(OwnedVec::new(budget)?);
    for (key, value) in [
        ("id", Value::Text(model_id.copy(budget)?)),
        ("name", text(name)?),
        ("shortName", text(entry.short_name.unwrap_or(entry.name))?),
        ("internalID", text(entry.internal_id.unwrap_or(entry.id))?),
        ("provider", Value::Number(provider as u8 as f64)),
        ("format", Value::Number(format as u8 as f64)),
        ("flags", flags),
        ("tokenizer", Value::Number(f64::from(entry.tokenizer))),
    ] {
        record.define(Text::from_str(key, budget)?, value, budget)?;
    }
    Ok(record)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::js::tests::budget;

    struct Fields(Vec<(&'static str, Value)>);
    impl Source for Fields {
        fn get(&self, name: &str) -> Option<&Value> { self.0.iter().find(|(key, _)| *key == name).map(|(_, value)| value) }
        fn default(&self, _: &str) -> Option<&Value> { None }
    }

    #[test]
    fn novellist_models_keep_their_cbs_metadata_and_tokenizer() {
        let b = budget();
        for (id, name) in [("novellist", "SuperTrin"), ("novellist_damsel", "Damsel")] {
            let model = Text::from_str(id, &b).unwrap();
            assert_eq!(model_tokenizer(&model), Some(7));
            let record = model_record(&model, &Fields(Vec::new()), &b).unwrap();
            let expected = format!(r#"{{"id":"{id}","name":"{name}","shortName":"{name}","internalID":"{id}","provider":6,"format":7,"flags":[],"tokenizer":7}}"#);
            assert!(risunest_ir::json::stringify(&record, &b).unwrap().unwrap().equals_ascii(expected.as_bytes()));
        }
    }

    #[test]
    fn stock_responses_twin_keeps_its_wire_model_and_cbs_metadata() {
        let b = budget();
        let source = Fields(Vec::new());
        let id = Text::from_str("gpt41-mini-response-api", &b).unwrap();
        assert!(is_direct_openai_responses("gpt41-mini-response-api"));
        assert!(!is_direct_openai_chat("gpt41-mini-response-api"));
        assert!(!is_direct_openai_responses("gpt-unregistered-response-api"));
        assert!(!is_direct_openai_responses("instructgpt35-response-api"));
        let model = describe(&id, &source, &b).unwrap();
        assert_eq!(model.id.as_unicode(), id.as_unicode());
        assert_eq!(model.internal_id.as_ref().and_then(Text::as_unicode), Some("gpt-4.1-mini"));
        assert_eq!(model.format, LlmFormat::OpenAIResponseAPI);
        assert_eq!(model_tokenizer(&id), Some(2));
        assert_eq!(model.flags.last(), Some(&LlmFlag::HasPrefill));
        let record = model_record(&id, &source, &b).unwrap();
        let expected = risunest_ir::parse_json(r#"{"id":"gpt41-mini-response-api","name":"GPT 4.1 Mini (Response API)","shortName":"GPT 4.1 Mini","internalID":"gpt-4.1-mini","provider":0,"format":18,"flags":[0,6,8,4],"tokenizer":2}"#, &b).unwrap();
        let actual_json = risunest_ir::json::stringify(&record, &b).unwrap().unwrap();
        let expected_json = risunest_ir::json::stringify(&expected, &b).unwrap().unwrap();
        assert!(actual_json.equals(&expected_json));
    }

    #[test]
    fn reverse_proxy_is_described_and_other_ids_decline() {
        let b = budget();
        let model = describe(&Text::from_str("reverse_proxy", &b).unwrap(), &Fields(Vec::new()), &b).unwrap();
        assert_eq!(model.format, LlmFormat::OpenAICompatible);
        assert_eq!(model.flags, [LlmFlag::HasFullSystemPrompt, LlmFlag::HasStreaming]);
        assert_eq!(model.parameters.len(), 9);
        for id in ["gpt-unregistered-response-api", "instructgpt35-response-api", "", "Reverse_proxy", "xcustom:::one"] {
            assert!(matches!(describe(&Text::from_str(id, &b).unwrap(), &Fields(Vec::new()), &b), Err(BuildError::Unsupported("model"))), "{id}");
        }
    }

    #[test]
    fn stock_openai_chat_catalog_preserves_aliases_and_native_capabilities() {
        let b = budget();
        let source = Fields(Vec::new());
        for (id, wire, tokenizer, developer, high) in [
            ("gpt-5.5", "gpt-5.5", 2, true, true),
            ("gpt-5-mini", "gpt-5-mini", 2, true, false),
            ("gpt-5", "gpt-5", 2, true, false),
            ("gpt41-mini", "gpt-4.1-mini", 2, false, false),
            ("gpt35_16k_0613", "gpt-3.5-turbo-16k-0613", 1, false, false),
        ] {
            assert!(is_direct_openai_chat(id));
            let model_id = Text::from_str(id, &b).unwrap();
            let model = describe(&model_id, &source, &b).unwrap();
            assert_eq!(model.id.as_unicode(), Some(id));
            assert_eq!(model.internal_id.as_ref().and_then(Text::as_unicode), Some(wire));
            assert_eq!(model_tokenizer(&model_id), Some(tokenizer));
            assert!(model.flags.contains(&LlmFlag::HasStreaming));
            assert_eq!(model.flags.contains(&LlmFlag::DeveloperRole), developer);
            assert_eq!(model.parameters.iter().any(|parameter| parameter.equals_ascii(b"reasoning_effort_xhigh")), high);
        }
        for id in ["gpt-5-2025-08-07", "gpt-5.5-response-api", "gpt-4.1-mini", "instructgpt35", "reverse_proxy"] {
            assert!(!is_direct_openai_chat(id), "{id}");
        }
    }

    // The DeepInfra entries are the ids `makeDeepInfraModels` lists in `src/ts/model/modellist.ts`, with its descriptor.
    #[test]
    fn deepinfra_catalog_is_the_typescript_model_list() {
        let source = include_str!("../../../../src/ts/model/modellist.ts");
        let list = source.split_once("...makeDeepInfraModels([").unwrap().1.split_once("])").unwrap().0;
        let names: Vec<&str> = list.split(',').map(str::trim).filter(|item| !item.is_empty())
            .map(|item| item.strip_prefix('\'').and_then(|item| item.strip_suffix('\'')).unwrap()).collect();
        assert_eq!(names.len(), 27);
        let ids: Vec<String> = names.iter().map(|name| format!("deepinfra_{name}")).collect();
        assert_eq!(ids, deepinfra::ENTRIES.iter().map(|entry| entry.id).collect::<Vec<_>>());
        let b = budget();
        let source = Fields(Vec::new());
        for (id, name) in ids.iter().zip(names) {
            assert!(is_direct_deepinfra(id) && !is_direct_deepseek(id), "{id}");
            let model_id = Text::from_str(id, &b).unwrap();
            let model = describe(&model_id, &source, &b).unwrap();
            assert_eq!(model.internal_id.as_ref().and_then(Text::as_unicode), Some(name));
            assert_eq!(model.endpoint.as_ref().and_then(Text::as_unicode), Some("https://api.deepinfra.com/v1/openai/chat/completions"));
            assert_eq!(model.format, LlmFormat::OpenAICompatible);
            assert_eq!(model.flags, [LlmFlag::HasFirstSystemPrompt, LlmFlag::RequiresAlternateRole, LlmFlag::MustStartWithUserInput,
                LlmFlag::HasPrefill, LlmFlag::DeepSeekThinkingOutput, LlmFlag::HasStreaming]);
            assert_eq!(model_tokenizer(&model_id), Some(13));
            let record = risunest_ir::json::stringify(&model_record(&model_id, &source, &b).unwrap(), &b).unwrap().unwrap();
            let expected = format!(r#"{{"id":"{id}","name":"{name}","shortName":"{name}","internalID":"{name}","provider":13,"format":0,"flags":[7,9,10,4,19,8],"tokenizer":13}}"#);
            assert!(record.equals(&Text::from_str(&expected, &b).unwrap()), "{id}");
        }
        for id in ["deepinfra_", "deepinfra_unlisted/model", "deepseek-ai/DeepSeek-V3"] {
            assert!(!is_direct_deepinfra(id), "{id}");
            assert!(matches!(describe(&Text::from_str(id, &b).unwrap(), &source, &b), Err(BuildError::Unsupported("model"))), "{id}");
        }
    }

    #[test]
    fn ollama_custom_flags_apply_the_configured_system_replacement_before_merging_roles() {
        use crate::common::reformat::MessageFormat;
        use risunest_ir::chat::{PromptMessage, Role};

        let b = budget();
        let text = |s| Text::from_str(s, &b).unwrap();
        let source = Fields(vec![
            ("enableCustomFlags", Value::Bool(true)),
            ("customFlags", risunest_ir::parse_json("[7,9,10]", &b).unwrap()),
            ("systemContentReplacement", Value::Text(text("[{{slot}}]"))),
            ("systemRoleReplacement", Value::Text(text("assistant"))),
        ]);
        for id in ["ollama-hosted", "ollama-cloud"] {
            let format = MessageFormat::project(&text(id), &source, &b).unwrap();
            let messages = [(Role::System, "first"), (Role::Assistant, "answer"), (Role::System, "note")]
                .into_iter().map(|(role, content)| PromptMessage::new(role, text(content))).collect();
            let result = format.apply(messages, &b).unwrap();
            let wire = result.iter().map(|message| (message.role, message.content.as_unicode().unwrap())).collect::<Vec<_>>();
            assert_eq!(wire, [(Role::System, "first"), (Role::User, " "), (Role::Assistant, "answer\n[note]")], "{id}");
        }
    }

    #[test]
    fn custom_flags_keep_only_flag_numbers() {
        let b = budget();
        let mut list = risunest_ir::OwnedVec::new(&b).unwrap();
        for item in [Value::Number(7.0), Value::Number(0.5), Value::Number(28.0), Value::Text(Text::from_str("8", &b).unwrap()), Value::Number(0.0)] { list.push(item).unwrap(); }
        let source = Fields(vec![("enableCustomFlags", Value::Number(1.0)), ("customFlags", Value::Array(list))]);
        let model = describe(&Text::from_str("reverse_proxy", &b).unwrap(), &source, &b).unwrap();
        assert_eq!(model.flags, [LlmFlag::HasFirstSystemPrompt, LlmFlag::HasImageInput]);
        assert_eq!(format_of(20.0), Some(LlmFormat::NanoGPT));
        assert_eq!(format_of(24.0), None);
        assert_eq!(format_of(-0.0), Some(LlmFormat::OpenAICompatible));
        assert_eq!(format_of(f64::NAN), None);
    }
}
