use super::{Entry, Provider, OPENAI_PARAMETERS};
use risunest_ir::provider::{LlmFlag, LlmFormat};

const fn model(id: &'static str, name: &'static str) -> Entry {
    Entry {
        id, name, short_name: None, internal_id: None, tokenizer: 12, provider: Provider::WebLLM, format: LlmFormat::WebLLM,
        flags: &[LlmFlag::HasFullSystemPrompt], parameters: OPENAI_PARAMETERS, key_identifier: None,
    }
}

pub(super) const ENTRIES: &[Entry] = &[
    model("hf:::Xenova/opt-350m", "opt-350m"),
    model("hf:::Xenova/tiny-random-mistral", "tiny-random-mistral"),
    model("hf:::Xenova/gpt2-large-conversational", "gpt2-large-conversational"),
];
