use super::{Entry, Provider};
use risunest_ir::provider::LlmFormat;

const fn model(id: &'static str, name: &'static str) -> Entry {
    Entry {
        id, name, short_name: None, internal_id: None, tokenizer: 7, provider: Provider::NovelList, format: LlmFormat::NovelList,
        flags: &[], parameters: &[], key_identifier: None,
    }
}

pub(super) const ENTRIES: &[Entry] = &[model("novellist", "SuperTrin"), model("novellist_damsel", "Damsel")];
