use super::{Entry, Provider};
use risunest_ir::provider::{LlmFlag, LlmFlag::*, LlmFormat};

const FLAGS: &[LlmFlag] = &[HasFirstSystemPrompt, RequiresAlternateRole, MustStartWithUserInput];
const SAMPLING: &[&str] = &["temperature", "top_k", "top_p", "presence_penalty", "frequency_penalty"];

const fn model(id: &'static str, internal_id: &'static str, name: &'static str) -> Entry {
    Entry {
        id, name, short_name: None, internal_id: Some(internal_id), tokenizer: 11, provider: Provider::Cohere,
        format: LlmFormat::Cohere, flags: FLAGS, parameters: SAMPLING, key_identifier: None,
    }
}

pub(super) const ENTRIES: &[Entry] = &[
    model("cohere-command-r", "command-r", "Command R"),
    model("cohere-command-r-plus", "command-r-plus", "Command R Plus"),
    model("cohere-command-r-08-2024", "command-r-08-2024", "Command R 08-2024"),
    model("cohere-command-r-03-2024", "command-r-03-2024", "Command R 03-2024"),
    model("cohere-command-r-plus-08-2024", "command-r-plus-08-2024", "Command R Plus 08-2024"),
    model("cohere-command-r-plus-04-2024", "command-r-plus-04-2024", "Command R Plus 04-2024"),
];
