use super::{Entry, Provider};
use risunest_ir::provider::{LlmFlag::HasFullSystemPrompt, LlmFormat};

const fn model(id: &'static str, name: &'static str) -> Entry {
    Entry {
        id, name, short_name: None, internal_id: None, tokenizer: 5, provider: Provider::NovelAI, format: LlmFormat::NovelAI,
        flags: &[HasFullSystemPrompt], parameters: &["temperature", "top_k", "top_p", "presence_penalty", "frequency_penalty"],
        key_identifier: None,
    }
}

pub(super) const ENTRIES: &[Entry] = &[model("novelai", "Clio"), model("novelai_kayra", "Kayra")];
