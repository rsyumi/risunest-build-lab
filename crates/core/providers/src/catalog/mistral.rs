use super::{Entry, Provider};
use risunest_ir::provider::{LlmFlag, LlmFlag::*, LlmFormat};

const FLAGS: &[LlmFlag] = &[HasFirstSystemPrompt, MustStartWithUserInput, RequiresAlternateRole];
const SAMPLING: &[&str] = &["temperature", "presence_penalty", "frequency_penalty", "top_p"];

const fn model(id: &'static str, name: &'static str, short_name: &'static str) -> Entry {
    Entry {
        id, name, short_name: Some(short_name), internal_id: None, tokenizer: 3, provider: Provider::Mistral,
        format: LlmFormat::Mistral, flags: FLAGS, parameters: SAMPLING, key_identifier: None,
    }
}

pub(super) const ENTRIES: &[Entry] = &[
    model("mistral-small-latest", "Mistral Small Latest", "Mistral S"),
    model("mistral-medium-latest", "Mistral Medium Latest", "Mistral M"),
    model("mistral-large-2411", "Mistral Large 2411", "Mistral L 2411"),
    model("open-mistral-nemo", "Mistral Nemo", "Mistral Nemo"),
    model("mistral-large-latest", "Mistral Large Latest", "Mistral L"),
];
