use super::{Entry, Provider};
use risunest_ir::provider::{LlmFlag, LlmFlag::*, LlmFormat};

const OPENAI: &[&str] = &["temperature", "top_p", "frequency_penalty", "presence_penalty"];
const GPT5: &[&str] = &["temperature", "top_p", "frequency_penalty", "presence_penalty", "reasoning_effort", "verbosity"];
const GPT5_NONE: &[&str] = &["temperature", "top_p", "frequency_penalty", "presence_penalty", "reasoning_effort", "verbosity", "reasoning_effort_none"];
const GPT5_XHIGH: &[&str] = &["temperature", "top_p", "frequency_penalty", "presence_penalty", "reasoning_effort", "verbosity",
    "reasoning_effort_none", "reasoning_effort_xhigh"];
const GPT5_MAX: &[&str] = &["temperature", "top_p", "frequency_penalty", "presence_penalty", "reasoning_effort", "verbosity",
    "reasoning_effort_none", "reasoning_effort_xhigh", "reasoning_effort_max"];
const GPT5_PRO: &[&str] = &["temperature", "top_p", "frequency_penalty", "presence_penalty", "reasoning_effort", "verbosity",
    "reasoning_effort_min_medium", "reasoning_effort_xhigh"];

const REASONING: &[LlmFlag] = &[HasStreaming, OAICompletionTokens, HasFullSystemPrompt, HasImageInput, DeveloperRole];
const REASONING_PRO: &[LlmFlag] = &[HasStreaming, OAICompletionTokens, HasFullSystemPrompt, HasImageInput, DeveloperRole, NoStructuredOutput];
const IMAGE_CHAT: &[LlmFlag] = &[HasImageInput, HasFullSystemPrompt, HasStreaming];

#[derive(Clone, Copy)]
struct ChatModel { tokenizer: u8, flags: &'static [LlmFlag], parameters: &'static [&'static str] }

impl ChatModel {
    const fn entry(self, id: &'static str, name: &'static str, internal_id: Option<&'static str>) -> Entry {
        Entry { id, name, internal_id, short_name: None, tokenizer: self.tokenizer, provider: Provider::OpenAI,
            format: LlmFormat::OpenAICompatible, flags: self.flags, parameters: self.parameters, key_identifier: None }
    }

    const fn same_id(self, id: &'static str, name: &'static str) -> Entry { self.entry(id, name, None) }
}

const MODERN_CHAT: ChatModel = ChatModel { tokenizer: 2, flags: IMAGE_CHAT, parameters: OPENAI };
const REASONING_CHAT: ChatModel = ChatModel { flags: REASONING, ..MODERN_CHAT };
const EFFORT: ChatModel = ChatModel { parameters: &["reasoning_effort"], ..REASONING_CHAT };
const GPT5_CHAT: ChatModel = ChatModel { parameters: GPT5, ..REASONING_CHAT };
const GPT5_NONE_CHAT: ChatModel = ChatModel { parameters: GPT5_NONE, ..REASONING_CHAT };
const GPT5_XHIGH_CHAT: ChatModel = ChatModel { parameters: GPT5_XHIGH, ..REASONING_CHAT };
const GPT5_MAX_CHAT: ChatModel = ChatModel { parameters: GPT5_MAX, ..REASONING_CHAT };
const GPT5_PRO_CHAT: ChatModel = ChatModel { flags: REASONING_PRO, parameters: GPT5_PRO, ..MODERN_CHAT };
const GPT45_CHAT: ChatModel = ChatModel { flags: &[HasImageInput, HasFullSystemPrompt, HasStreaming, OAICompletionTokens], ..MODERN_CHAT };
const O1_CHAT: ChatModel = ChatModel { flags: &[HasStreaming, OAICompletionTokens], ..MODERN_CHAT };
const CLASSIC_CHAT: ChatModel = ChatModel { tokenizer: 1, flags: &[HasFullSystemPrompt, HasStreaming], parameters: OPENAI };
const CLASSIC_VISION: ChatModel = ChatModel { flags: &[HasImageInput, HasStreaming], ..CLASSIC_CHAT };

/// Stock `OpenAIModels` rows with the Chat Completions format and a native tokenizer.
/// The first row wins when `getModelInfo` encounters a duplicate id, including `gpt-5`.
pub(super) const CHAT: &[Entry] = &[
    GPT5_MAX_CHAT.same_id("gpt-5.6", "GPT 5.6"),
    GPT5_MAX_CHAT.same_id("gpt-5.6-sol", "GPT 5.6 Sol"),
    GPT5_MAX_CHAT.same_id("gpt-5.6-terra", "GPT 5.6 Terra"),
    GPT5_MAX_CHAT.same_id("gpt-5.6-luna", "GPT 5.6 Luna"),
    GPT5_XHIGH_CHAT.same_id("gpt-5.5", "GPT 5.5"),
    GPT5_XHIGH_CHAT.same_id("gpt-5.5-2026-04-23", "GPT 5.5 (2026-04-23)"),
    GPT5_XHIGH_CHAT.same_id("gpt-5.4", "GPT 5.4"),
    GPT5_XHIGH_CHAT.same_id("gpt-5.4-2026-03-05", "GPT 5.4 (2026-03-05)"),
    GPT5_XHIGH_CHAT.same_id("gpt-5.2", "GPT 5.2"),
    GPT5_PRO_CHAT.same_id("gpt-5.4-pro", "GPT 5.4 Pro"),
    GPT5_PRO_CHAT.same_id("gpt-5.4-pro-2026-03-05", "GPT 5.4 Pro (2026-03-05)"),
    GPT5_NONE_CHAT.same_id("gpt-5.1", "GPT 5.1"),
    GPT5_CHAT.same_id("gpt-5", "GPT 5"),
    GPT5_CHAT.same_id("gpt-5-mini", "GPT 5 Mini"),
    GPT5_CHAT.same_id("gpt-5-mini-2025-08-07", "GPT 5 Mini (2025-08-07)"),
    GPT5_CHAT.same_id("gpt-5-nano", "GPT 5 Nano"),
    GPT5_CHAT.same_id("gpt-5-nano-2025-08-07", "GPT 5 Nano (2025-08-07)"),
    REASONING_CHAT.same_id("gpt-5.2-chat-latest", "GPT 5.2 Chat"),
    REASONING_CHAT.same_id("gpt-5.1-chat-latest", "GPT 5.1 Chat"),
    REASONING_CHAT.same_id("gpt-5-chat-latest", "GPT 5 Chat"),
    REASONING_CHAT.same_id("o1-pro", "o1-pro"),
    REASONING_CHAT.same_id("o1", "o1"),
    EFFORT.same_id("o3-pro", "o3-pro"),
    EFFORT.same_id("o4-mini-deep-research", "o4-mini Deep Research"),
    EFFORT.same_id("o3-deep-research", "o3 Deep Research"),
    EFFORT.same_id("o4-mini", "o4-mini"),
    EFFORT.same_id("o3", "o3"),
    EFFORT.same_id("o3-mini", "o3-mini"),
    MODERN_CHAT.entry("gpt41", "GPT 4.1", Some("gpt-4.1")),
    MODERN_CHAT.entry("gpt41-mini", "GPT 4.1 Mini", Some("gpt-4.1-mini")),
    MODERN_CHAT.entry("gpt41-nano", "GPT 4.1 Nano", Some("gpt-4.1-nano")),
    MODERN_CHAT.entry("gpt4o-2024-11-20", "GPT-4o 2024-11-20", Some("gpt-4o-2024-11-20")),
    MODERN_CHAT.entry("gpt4o-2024-08-06", "GPT-4o 2024-08-06", Some("gpt-4o-2024-08-06")),
    MODERN_CHAT.entry("gpt4om", "GPT-4o Mini", Some("gpt-4o-mini")),
    MODERN_CHAT.entry("gpt4o", "GPT-4o", Some("gpt-4o")),
    MODERN_CHAT.entry("gpt4o-2024-05-13", "GPT-4o 2024-05-13", Some("gpt-4o-2024-05-13")),
    MODERN_CHAT.entry("gpt4o-chatgpt", "GPT-4o ChatGPT", Some("chatgpt-4o-latest")),
    GPT45_CHAT.same_id("gpt-4.5-preview", "GPT-4.5 (preview)"),
    GPT45_CHAT.same_id("gpt-4.5-preview-2025-02-27", "GPT-4.5 (20250227)"),
    O1_CHAT.entry("gpt4o1-preview", "o1 Preview", Some("o1-preview")),
    O1_CHAT.entry("gpt4o1-mini", "o1 Mini", Some("o1-mini")),
    CLASSIC_VISION.entry("gptvi4_1106", "GPT-4 Vision 1106", Some("gpt-4-vision-preview")),
    CLASSIC_CHAT.entry("gpt4_turbo_20240409", "GPT-4 Turbo 2024-04-09", Some("gpt-4-turbo-2024-04-09")),
    CLASSIC_CHAT.entry("gpt4_turbo", "GPT-4 Turbo", Some("gpt-4-turbo")),
    CLASSIC_CHAT.entry("gpt4_0125", "GPT-4 0125", Some("gpt-4-0125-preview")),
    CLASSIC_CHAT.entry("gpt35_0125", "GPT-3.5 Turbo 0125", Some("gpt-3.5-turbo-0125")),
    CLASSIC_CHAT.entry("gpt4_1106", "GPT-4 1106", Some("gpt-4-1106-preview")),
    CLASSIC_CHAT.entry("gpt35_1106", "GPT-3.5 Turbo 1106", Some("gpt-3.5-turbo-1106")),
    CLASSIC_CHAT.entry("gpt4_0613", "GPT-4 0613", Some("gpt-4-0613")),
    CLASSIC_CHAT.entry("gpt4_32k_0613", "GPT-4 32k 0613", Some("gpt-4-32k-0613")),
    CLASSIC_CHAT.entry("gpt35_0613", "GPT-3.5 Turbo 0613", Some("gpt-3.5-turbo-0613")),
    CLASSIC_CHAT.entry("gpt35_16k_0613", "GPT-3.5 Turbo 16k", Some("gpt-3.5-turbo-16k-0613")),
    CLASSIC_CHAT.entry("gpt4_32k", "GPT-4 32k", Some("gpt-4-32k")),
    CLASSIC_CHAT.entry("gpt35_16k", "GPT-3.5 Turbo 16k", Some("gpt-3.5-turbo-16k")),
    CLASSIC_CHAT.entry("gpt4_0314", "GPT-4 0314", Some("gpt-4-0314")),
    CLASSIC_CHAT.entry("gpt4", "GPT-4", Some("gpt-4")),
    CLASSIC_CHAT.entry("gpt35_0301", "GPT-3.5 Turbo 0301", Some("gpt-3.5-turbo-0301")),
    CLASSIC_CHAT.entry("gpt35", "GPT-3.5", Some("gpt-3.5-turbo")),
];

/// The stock `OpenAIModels` row with the legacy Completions format.
pub(super) const LEGACY_INSTRUCT: &[Entry] = &[Entry {
    id: "instructgpt35", name: "InstructGPT-3.5", short_name: None, internal_id: Some("gpt-3.5-turbo-instruct"), tokenizer: 1,
    provider: Provider::OpenAI, format: LlmFormat::OpenAILegacyInstruct, flags: &[HasFullSystemPrompt, HasStreaming], parameters: OPENAI,
    key_identifier: None,
}];
