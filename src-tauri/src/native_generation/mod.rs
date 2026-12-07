pub(crate) mod operation;
pub(crate) mod inputs;
pub(crate) mod host_port;
pub(crate) mod send_mode;
pub(crate) mod prepare;
mod profile;
pub(crate) mod lua_admission;
pub(crate) mod preparation_effects;
pub(crate) mod preparation_owner;
pub(crate) mod cbs;
mod scripts;
mod lore;
mod modules;
mod tool_entries;
mod rng;
mod memory;
mod triggers;
pub(crate) mod service;
pub(crate) mod owner;
mod owner_response;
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
mod anthropic_transport;
mod anthropic_keepalive;
mod gemini_transport;
mod mistral_transport;
mod openai_transport;
mod novelai_transport;
mod legacy_instruct_transport;
mod echo_transport;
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
