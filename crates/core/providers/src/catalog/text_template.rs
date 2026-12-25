use super::{Entry, Provider};
use risunest_ir::provider::{LlmFlag::HasFirstSystemPrompt, LlmFormat};

const fn model(id: &'static str, name: &'static str, format: LlmFormat, parameters: &'static [&'static str], tokenizer: u8) -> Entry {
    Entry {
        id, name, short_name: None, internal_id: None, tokenizer, provider: Provider::AsIs, format,
        flags: &[HasFirstSystemPrompt], parameters, key_identifier: None,
    }
}

/// The models that send the chat template's text (`modellist.ts`): `LLMTokenizer.Unknown` for Kobold, `Llama` for the
/// text-generation-webui formats.
pub(super) const ENTRIES: &[Entry] = &[
    model("ooba", "Ooba", LlmFormat::Ooba, &[], 4),
    model("mancer", "Mancer", LlmFormat::OobaLegacy, &[], 4),
    model("kobold", "Kobold", LlmFormat::Kobold, &["temperature", "top_p", "repetition_penalty", "top_k", "top_a"], 0),
];
