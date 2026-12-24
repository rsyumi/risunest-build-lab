use super::{Entry, Provider};
use risunest_ir::provider::{LlmFlag, LlmFlag::*, LlmFormat};

pub(super) const ENDPOINT: &str = "https://api.deepseek.com/beta/chat/completions";

const V4: &[LlmFlag] = &[HasFirstSystemPrompt, RequiresAlternateRole, MustStartWithUserInput,
    HasPrefill, DeepSeekPrefix, DeepSeekThinkingInput, DeepSeekThinkingOutput, DeepSeekThinkingToggle, HasStreaming];
const REASONER: &[LlmFlag] = &[HasFirstSystemPrompt, RequiresAlternateRole, MustStartWithUserInput,
    HasPrefill, DeepSeekPrefix, DeepSeekThinkingInput, DeepSeekThinkingOutput, HasStreaming];
const CHAT: &[LlmFlag] = &[HasFirstSystemPrompt, RequiresAlternateRole, MustStartWithUserInput,
    HasPrefill, DeepSeekPrefix, HasStreaming];
const SAMPLING: &[&str] = &["frequency_penalty", "presence_penalty", "temperature", "top_p"];

const fn model(id: &'static str, name: &'static str, tokenizer: u8, flags: &'static [LlmFlag],
    parameters: &'static [&'static str]) -> Entry {
    Entry {
        id, name, short_name: None, internal_id: None, tokenizer, provider: Provider::DeepSeek,
        format: LlmFormat::OpenAICompatible, flags, parameters, key_identifier: Some("deepseek"),
    }
}

pub(super) const ENTRIES: &[Entry] = &[
    model("deepseek-v4-pro", "DeepSeek V4 Pro", 14, V4, SAMPLING),
    model("deepseek-v4-flash", "DeepSeek V4 Flash", 14, V4, SAMPLING),
    model("deepseek-reasoner", "Deepseek Reasoner", 13, REASONER, &[]),
    model("deepseek-chat", "Deepseek Chat", 13, CHAT, SAMPLING),
];
