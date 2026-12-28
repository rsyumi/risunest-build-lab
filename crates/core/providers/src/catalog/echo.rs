use super::{Entry, Provider};
use risunest_ir::provider::{LlmFlag::HasFullSystemPrompt, LlmFormat};

/// The developer model, which sends no request.
pub(super) const ENTRIES: &[Entry] = &[Entry {
    id: "echo_model", name: "Echo", short_name: None, internal_id: None, tokenizer: 0, provider: Provider::Echo, format: LlmFormat::Echo,
    flags: &[HasFullSystemPrompt], parameters: &[], key_identifier: None,
}];
