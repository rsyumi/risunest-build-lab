use super::{Entry, Provider};
use risunest_ir::provider::{LlmFlag, LlmFlag::*, LlmFormat};

pub(super) const ENDPOINT: &str = "https://api.deepinfra.com/v1/openai/chat/completions";

const FLAGS: &[LlmFlag] = &[HasFirstSystemPrompt, RequiresAlternateRole, MustStartWithUserInput, HasPrefill,
    DeepSeekThinkingOutput, HasStreaming];

// `makeDeepInfraModels`: the stored id carries the `deepinfra_` prefix, the name and wire model are the bare id.
const fn model(id: &'static str, name: &'static str) -> Entry {
    Entry {
        id, name, short_name: None, internal_id: Some(name), tokenizer: 13, provider: Provider::DeepInfra,
        format: LlmFormat::OpenAICompatible, flags: FLAGS,
        parameters: &["frequency_penalty", "presence_penalty", "temperature", "top_p"], key_identifier: Some("deepinfra"),
    }
}

macro_rules! models {
    ($($name:literal),* $(,)?) => { &[$(model(concat!("deepinfra_", $name), $name)),*] };
}

pub(super) const ENTRIES: &[Entry] = models![
    "deepseek-ai/DeepSeek-R1",
    "deepseek-ai/DeepSeek-R1-Distill-Llama-70B",
    "deepseek-ai/DeepSeek-V3",
    "meta-llama/Llama-3.3-70B-Instruct-Turbo",
    "meta-llama/Llama-3.3-70B-Instruct",
    "microsoft/phi-4",
    "meta-llama/Meta-Llama-3.1-70B-Instruct",
    "meta-llama/Meta-Llama-3.1-8B-Instruct",
    "meta-llama/Meta-Llama-3.1-405B-Instruct",
    "Qwen/QwQ-32B-Preview",
    "meta-llama/Meta-Llama-3.1-8B-Instruct-Turbo",
    "meta-llama/Meta-Llama-3.1-70B-Instruct-Turbo",
    "Qwen/Qwen2.5-Coder-32B-Instruct",
    "nvidia/Llama-3.1-Nemotron-70B-Instruct",
    "Qwen/Qwen2.5-72B-Instruct",
    "meta-llama/Llama-3.2-90B-Vision-Instruct",
    "meta-llama/Llama-3.2-11B-Vision-Instruct",
    "microsoft/WizardLM-2-8x22B",
    "01-ai/Yi-34B-Chat",
    "Austism/chronos-hermes-13b-v2",
    "Gryphe/MythoMax-L2-13b",
    "Gryphe/MythoMax-L2-13b-turbo",
    "Sao10K/L3.3-70B-Euryale-v2.3",
    "Sao10K/L3.1-70B-Euryale-v2.2",
    "Sao10K/L3-70B-Euryale-v2.1",
    "google/gemma-2-27b-it",
    "google/gemma-2-9b-it",
];
