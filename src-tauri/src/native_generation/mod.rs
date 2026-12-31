pub(crate) mod operation;
pub(crate) mod inputs;
pub(crate) mod root_defaults;
pub(crate) mod host_port;
mod inlay_read;
pub(crate) mod send_mode;
pub(crate) mod prepare;
pub(crate) mod prepared_history;
mod profile;
pub(crate) mod lua_admission;
pub(crate) mod lua_lore;
mod lua_models;
mod lua_tokens;
pub(crate) mod preparation_effects;
pub(crate) mod preparation_owner;
pub(crate) mod cbs;
mod scripts;
mod lore;
mod modules;
mod tool_driver;
mod tool_entries;
mod tools;
mod rng;
mod memory;
pub(crate) mod paid_memory;
mod triggers;
pub(crate) use lore::KeyPatterns;
/// A pattern whose search keeps ways back for 2,000 groups at every `a`, more than a search may hold for 3,000 of them.
#[cfg(test)]
pub(crate) fn stuck_pattern() -> String { format!("(?:{}a)*[b-z]", "()".repeat(2000)) }
#[cfg(test)]
pub(crate) mod stopped_search;
pub(crate) use triggers::Patterns;
pub(crate) mod request_triggers;
pub(crate) mod interaction;
pub(crate) mod redraw;
pub(crate) mod service;
pub(crate) mod owner;
mod owner_response;
mod output_count;
mod output_hosts;
mod wait_reads;
mod live_output;
#[cfg(test)]
mod owner_tests;

#[cfg(test)]
mod ollama_transport_tests;
#[cfg(test)]
mod hypa_http_tests;
pub(crate) mod ollama_decode;
pub(crate) mod ollama_transport;
mod provider_http;
pub(crate) mod request_history;
mod anthropic_transport;
mod anthropic_batch;
mod anthropic_keepalive;
mod aux_request;
mod emotion;
mod emotion_logic;
mod emotion_similarity;
pub(crate) mod embedding_search;
mod image_view;
mod igp;
mod gemini_images;
mod gemini_transport;
mod mistral_transport;
mod openai_transport;
mod tool_records;
mod chat_template;
mod text_template_transport;
pub(crate) mod page_model;
mod horde_transport;
mod novelai_transport;
mod novellist_transport;
mod legacy_instruct_transport;
mod echo_transport;
mod cohere_transport;
mod plugin_transport;
pub(crate) mod sub_request;
pub(crate) mod memory_http;
pub(crate) mod memory_retrieval;
#[cfg(test)]
mod sub_request_tests;

pub(crate) mod commands;
#[cfg(test)]
mod commands_tests;
mod trigger_similarity;
mod preview;
#[cfg(test)]
mod preview_tests;

/// The records a trigger run over `input` reads, as the start trigger reads them.
pub(crate) fn trigger_input(input: &risunest_prompt::machine::PromptInput, modules: &risunest_records::modules::SelectedModules,
    budget: &risunest_ir::Budget) -> Result<risunest_triggers::input::TriggerInput, risunest_ir::stage::StageError> {
    triggers::input(input, modules, budget)
}
