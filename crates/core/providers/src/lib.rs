//! Provider request builders, response parsers, stream decoders and error mapping, one module per family.

pub mod anthropic;
pub mod catalog;
pub mod cohere;
pub mod common;
pub mod echo;
pub mod google;
pub mod horde;
pub mod kobold;
pub mod mistral;
pub mod novelai;
pub mod novellist;
pub mod ooba;
pub mod openai_compatible;
pub mod plugin;
pub mod text_completion;
pub mod embeddings;
pub mod legacy_instruct;
pub mod web_llm;
mod stored;
#[cfg(test)]
mod stream_work_tests;
