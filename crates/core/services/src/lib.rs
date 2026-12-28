//! Service request building, response parsing, polling and caching rules (translation, image generation, speech, MCP and
//! file preprocessing) as sans-IO machines, one module per family, over the exchange in [`exchange`].

pub mod exchange;

pub mod files;
pub mod image;
pub mod mcp;
pub mod speech;
pub mod tools;
pub mod translation;

mod fetch;
mod js;
