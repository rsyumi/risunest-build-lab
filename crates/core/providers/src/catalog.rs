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

/// The stored database fields a projector reads, by their TS names ([`crate::openai_compatible::project::FIELDS`]).
pub trait Source {
    /// The stored value after the defaults an empty database normalizes to: a field that is absent or null and has
    /// such a default answers the default. `None` is an absent field without one.
    fn get(&self, name: &str) -> Option<&Value>;
    /// The value an empty database normalizes `name` to, which a projector reads in place of a stored value of the
    /// wrong type. `None` when TS sets no default.
    fn default(&self, name: &str) -> Option<&Value>;
}

/// `LLMProvider` (`src/ts/model/types.ts`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Provider { OpenAI = 0, Anthropic = 1, AsIs = 4, Aws = 11, Ollama = 16 }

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

const ENTRIES: &[Entry] = &[Entry {
    id: "reverse_proxy",
    name: "Custom API",
    short_name: None,
    internal_id: None,
    tokenizer: 0,
    provider: Provider::AsIs,
    format: LlmFormat::OpenAICompatible,
    flags: &[LlmFlag::HasFullSystemPrompt, LlmFlag::HasStreaming],
    parameters: &["temperature", "top_p", "frequency_penalty", "presence_penalty", "repetition_penalty", "min_p", "top_a", "top_k", "thinking_tokens"],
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

pub(crate) fn entry(id: &Text) -> Option<&'static Entry> { ENTRIES.iter().chain(anthropic::ENTRIES).find(|entry| id.equals_ascii(entry.id.as_bytes())) }

/// Whether the static catalog entry uses the direct Anthropic Messages API.
pub fn is_direct_anthropic(id: &str) -> bool {
    anthropic::ENTRIES.iter().any(|entry| entry.id == id && entry.provider == Provider::Anthropic && entry.format == LlmFormat::Anthropic)
}

/// The static model's `LLMTokenizer` number.
pub fn model_tokenizer(id: &Text) -> Option<u8> { entry(id).map(|entry| entry.tokenizer) }

/// `getModelInfo(id)`: the catalog entry, with `db.customFlags` as its flags when `db.enableCustomFlags` is set. A
/// stored flag that is not one of the `LLMFlags` numbers matches no flag, as `flags.includes` finds none for it.
pub fn describe(model_id: &Text, source: &dyn Source, budget: &Budget) -> Result<ModelDescriptor, BuildError> {
    let entry = entry(model_id).ok_or(BuildError::Unsupported("model"))?;
    let flags = if stored::truthy(source.get("enableCustomFlags")) {
        stored::items(source.get("customFlags")).iter().filter_map(|item| match item {
            Value::Number(number) if number.fract() == 0.0 && (0.0..FLAGS.len() as f64).contains(number) => Some(FLAGS[*number as usize]),
            _ => None,
        }).collect()
    } else { entry.flags.to_vec() };
    Ok(ModelDescriptor {
        id: Text::from_str(entry.id, budget)?,
        internal_id: Some(Text::from_str(entry.internal_id.unwrap_or(entry.id), budget)?),
        format: entry.format,
        flags,
        parameters: entry.parameters.iter().map(|name| Text::from_str(name, budget)).collect::<Result<_, _>>()?,
        endpoint: None,
    })
}

/// The fields read by the CBS model functions. Custom flags retain the stored array, including values that do
/// not match a request flag. The reverse proxy uses its configured API format.
pub fn model_record(model_id: &Text, source: &dyn Source, budget: &Budget) -> Result<Value, BuildError> {
    let entry = entry(model_id).ok_or(BuildError::Unsupported("model"))?;
    let text = |value| Text::from_str(value, budget).map(Value::Text);
    let format = if model_id.equals_ascii(b"reverse_proxy") {
        let reader = stored::Reader { source, budget };
        Value::Number(reader.number("customAPIFormat", entry.format as u8 as f64)?)
    } else {
        Value::Number(entry.format as u8 as f64)
    };
    let flags = if stored::truthy(source.get("enableCustomFlags")) {
        match source.get("customFlags") {
            Some(value @ Value::Array(_)) => stored::copy(value, 0, budget)?,
            _ => Value::Array(OwnedVec::new(budget)?),
        }
    } else {
        let mut flags = OwnedVec::new(budget)?;
        for flag in entry.flags { flags.push(Value::Number(*flag as u8 as f64))?; }
        Value::Array(flags)
    };
    let mut record = Value::Object(OwnedVec::new(budget)?);
    for (key, value) in [
        ("id", text(entry.id)?),
        ("name", text(entry.name)?),
        ("shortName", text(entry.short_name.unwrap_or(entry.name))?),
        ("internalID", text(entry.internal_id.unwrap_or(entry.id))?),
        ("provider", Value::Number(entry.provider as u8 as f64)),
        ("format", format),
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
    fn reverse_proxy_is_described_and_other_ids_decline() {
        let b = budget();
        let model = describe(&Text::from_str("reverse_proxy", &b).unwrap(), &Fields(Vec::new()), &b).unwrap();
        assert_eq!(model.format, LlmFormat::OpenAICompatible);
        assert_eq!(model.flags, [LlmFlag::HasFullSystemPrompt, LlmFlag::HasStreaming]);
        assert_eq!(model.parameters.len(), 9);
        for id in ["gpt4o", "", "Reverse_proxy", "xcustom:::one"] {
            assert!(matches!(describe(&Text::from_str(id, &b).unwrap(), &Fields(Vec::new()), &b), Err(BuildError::Unsupported("model"))), "{id}");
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
