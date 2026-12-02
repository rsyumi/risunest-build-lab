use super::{
    inputs::{array, truth, unsupported, PreparationError, PreparationSnapshot, SendMode},
    anthropic_transport::AnthropicConfig,
    openai_transport::OpenAiConfig,
    owner::BufferedProvider,
    prepare::{ir_value, PREPARATION_LIMITS},
};
use risunest_ir::{Budget, Error, OwnedVec, Text, Value as Ir};
use risunest_providers::{
    anthropic::{project as anthropic, response::supports_literal_json_extraction},
    catalog::{self, Source},
    openai_compatible::{project as openai, BuildError},
};
use risunest_records::{preset::{Preset, MIRRORS}, root::Root, settings::Settings};
use risunest_tokenizer::id::{self, ModelTokenizer, TokenizerId, TokenizerSettings};
use serde_json::Value;
use std::sync::{atomic::AtomicBool, Arc};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Profile { Ollama, OpenAiCompatible, Anthropic }

impl Profile {
    pub(super) fn select(preset: &Value) -> Result<Self, PreparationError> {
        // A bound preset resets the root's unprotected model and format mirrors before applying its values.
        match preset["aiModel"].as_str() {
            Some("ollama-hosted") => Ok(Self::Ollama),
            Some("reverse_proxy") => match preset["customAPIFormat"].as_f64() {
                Some(2.0) => Ok(Self::Anthropic),
                Some(0.0) => Ok(Self::OpenAiCompatible),
                None if preset["customAPIFormat"].is_null() => Ok(Self::OpenAiCompatible),
                _ => Err(unsupported("model")),
            },
            Some(id) if catalog::is_direct_anthropic(id) => Ok(Self::Anthropic),
            _ => Err(unsupported("model")),
        }
    }

    pub(super) fn check_streaming(self, mode: SendMode, root: &Value, reserved: Option<bool>) -> Result<bool, PreparationError> {
        let requested = || truth(&root["useStreaming"]);
        if self == Self::Ollama && mode.is_ordinary() {
            return Ok(reserved.unwrap_or_else(requested));
        }
        if reserved == Some(true) || requested() { return Err(unsupported("useStreaming")); }
        Ok(false)
    }

    pub(super) fn admit(self, snapshot: &PreparationSnapshot, db: &Value) -> Result<(), PreparationError> {
        if self == Self::Anthropic {
            if truth(&db["claudeRetrivalCaching"]) { return Err(unsupported("claudeRetrivalCaching")); }
            if truth(&db["claudeBatching"]) { return Err(unsupported("claudeBatching")); }
            if truth(&db["claude1HourCaching"]) { return Err(unsupported("promptCache")); }
            if !array(&db["bias"]).is_empty() || !array(&snapshot.history.character["bias"]).is_empty() {
                return Err(unsupported("logitBias"));
            }
            return Ok(());
        }
        if self != Self::OpenAiCompatible { return Ok(()); }
        if truth(&db["reverseProxyOobaMode"]) { return Err(unsupported("reverseProxyOobaMode")); }
        if truth(&snapshot.preset["seperateParametersEnabled"]) && truth(&db["seperateParametersByModel"]) {
            return Err(unsupported("seperateParameters"));
        }
        if truth(&snapshot.preset["jsonSchemaEnabled"]) { return Err(unsupported("jsonSchema")); }
        if !array(&db["bias"]).is_empty() || !array(&snapshot.history.character["bias"]).is_empty() {
            return Err(unsupported("logitBias"));
        }
        Ok(())
    }

    pub(super) fn capture_buffered(self, snapshot: &PreparationSnapshot) -> Result<Option<BufferedProvider>, PreparationError> {
        let anthropic_fields;
        let fields = match self {
            Self::Ollama => return Ok(None),
            Self::OpenAiCompatible => openai::FIELDS,
            Self::Anthropic => {
                anthropic_fields = [anthropic::FIELDS, &["jsonSchemaEnabled", "extractJson", "jsonSchema"]].concat();
                &anthropic_fields
            }
        };
        let capture_error = |_| unsupported("requestBudget");
        let budget = Budget::new(PREPARATION_LIMITS, Arc::new(AtomicBool::new(false))).map_err(capture_error)?;
        let root = provider_record(&snapshot.root, false, fields, &budget).map_err(capture_error)?;
        let preset = provider_record(&snapshot.preset, true, fields, &budget).map_err(capture_error)?;
        let root = Root::new(&root).map_err(|_| unsupported("requestBudget"))?;
        let preset = Preset::new(&preset).map_err(|_| unsupported("requestBudget"))?;
        let settings = Settings::derive(root, Some(preset), &budget).map_err(|_| unsupported("requestBudget"))?;
        let source = ProviderSource::new(&settings, fields, &budget).map_err(|_| unsupported("requestBudget"))?
            .with_defaults(&budget).map_err(capture_error)?;
        let provider = match self {
            Self::Ollama => unreachable!("Ollama has its own transport"),
            Self::OpenAiCompatible => BufferedProvider::OpenAiCompatible(Box::new(openai_config(&source, &snapshot.root, &budget)?)),
            Self::Anthropic => BufferedProvider::Anthropic(Box::new(anthropic_config(&source, &budget)?)),
        };
        Ok(Some(provider))
    }
}

pub(super) fn route_tokenizer(model: &Value, custom_tokenizer: Option<&str>, budget: &Budget) -> Result<TokenizerId, PreparationError> {
    let model = model.as_str().ok_or_else(|| unsupported("model"))?;
    let invalid = |_| unsupported("requestBudget");
    let model = Text::from_str(model, budget).map_err(invalid)?;
    let model_tokenizer = catalog::model_tokenizer(&model).ok_or_else(|| unsupported("model"))?;
    let custom_tokenizer = custom_tokenizer.filter(|_| model.equals_ascii(b"reverse_proxy"))
        .map(|name| Text::from_str(name, budget)).transpose().map_err(invalid)?;
    let settings = TokenizerSettings { ai_model: &model, custom_tokenizer: custom_tokenizer.as_ref(),
        google_claude_tokenizing: false, model_tokenizer: ModelTokenizer::from_number(f64::from(model_tokenizer)), plugin: None };
    match id::select(&settings) {
        Ok(id @ (TokenizerId::Cl100kBase | TokenizerId::O200kBase)) => Ok(id),
        Ok(TokenizerId::Claude) => Ok(TokenizerId::Claude),
        _ => Err(unsupported("tokenizer")),
    }
}

pub(super) fn route_counter(model: &Value, custom_tokenizer: Option<&str>, budget: &Budget)
    -> Result<crate::native_tokenizer::GenerationCounter, PreparationError>
{
    let id = route_tokenizer(model, custom_tokenizer, budget)?;
    crate::native_tokenizer::GenerationCounter::resolve(id).map_err(|_| unsupported("tokenizerModel"))
}

#[cfg(test)]
#[test]
fn the_anthropic_catalog_capture_selects_only_direct_messages_models() {
    let catalog: Value = serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/providers/anthropic/catalog.expected.json")).unwrap();
    let budget = Budget::new(PREPARATION_LIMITS, Arc::default()).unwrap();
    let entries = catalog["cases"][0]["result"]["entries"].as_array().unwrap();
    for entry in entries {
        let record = &entry["record"];
        let preset = serde_json::json!({"aiModel":record["id"]});
        if record["provider"] == 1 && record["format"] == 2 {
            assert!(matches!(Profile::select(&preset), Ok(Profile::Anthropic)), "{}", record["id"]);
            assert_eq!(route_tokenizer(&preset["aiModel"], None, &budget).unwrap(), TokenizerId::Claude);
        } else {
            assert!(!matches!(Profile::select(&preset), Ok(Profile::Anthropic)), "{}", record["id"]);
        }
    }
}

// The catalog and projector read only a small list of resolved settings. Keep failures budgeted while
// collecting those values, before the projector's infallible lookup interface is used.
pub(super) struct ProviderSource<'a> {
    settings: Vec<(&'static str, &'a Ir)>,
    defaults: Ir,
}

impl<'a> ProviderSource<'a> {
    pub(super) fn new(settings: &'a Settings<'_>, fields: &[&'static str], budget: &Budget)
        -> Result<Self, risunest_ir::stage::StageError>
    {
        let mut values = Vec::with_capacity(fields.len());
        for &name in fields {
            if let Some(value) = settings.get(name, budget)? { values.push((name, value)); }
        }
        Ok(Self { settings: values, defaults: Ir::Undefined })
    }

    fn with_defaults(mut self, budget: &Budget) -> Result<Self, Error> {
        self.defaults = risunest_ir::parse_json(DEFAULTS, budget)?;
        Ok(self)
    }
}

impl Source for ProviderSource<'_> {
    fn get(&self, name: &str) -> Option<&Ir> {
        let value = self.settings.iter().find(|(field, _)| *field == name).map(|(_, value)| *value);
        match name {
            "autofillRequestUrl" | "generationSeed" | "newOAIHandle" | "gptVisionQuality" =>
                value.filter(|value| !matches!(value, Ir::Null)).or_else(|| self.default(name)),
            _ => value,
        }
    }
    fn default(&self, name: &str) -> Option<&Ir> {
        self.defaults.object()?.iter().find(|(key, _)| key.equals_ascii(name.as_bytes())).map(|(_, value)| value)
    }
}

// Database normalization defaults used by the projector for non-mirrored fields and malformed numbers.
const DEFAULTS: &str = r#"{"autofillRequestUrl":true,"generationSeed":-1,"newOAIHandle":true,"gptVisionQuality":"low","maxResponse":500,"temperature":80,"frequencyPenalty":70,"PresensePenalty":70,"top_p":1,"top_k":0,"repetition_penalty":1,"min_p":0,"top_a":0,"reasoningEffort":0,"verbosity":1}"#;

pub(super) fn build_error(error: BuildError) -> PreparationError {
    match error {
        BuildError::Unsupported(name) => unsupported(name),
        BuildError::Fail(_) | BuildError::Thrown(_) => unsupported("requestBuild"),
        BuildError::Budget(_) => unsupported("requestBudget"),
    }
}

fn openai_config(source: &ProviderSource<'_>, raw_root: &Value, budget: &Budget) -> Result<OpenAiConfig, PreparationError> {
    let id = Text::from_str("reverse_proxy", budget).map_err(|_| unsupported("requestBudget"))?;
    let mode = Text::from_str("model", budget).map_err(|_| unsupported("requestBudget"))?;
    let model = catalog::describe(&id, source, budget).map_err(build_error)?;
    let projected = openai::project(source, model, &mode, budget).map_err(build_error)?;
    let retry_count = raw_root["requestRetrys"].as_f64().unwrap_or(2.0) as u32;
    Ok(OpenAiConfig::new(projected, retry_count))
}

fn anthropic_config(source: &ProviderSource<'_>, budget: &Budget) -> Result<AnthropicConfig, PreparationError> {
    if source.get("seperateParametersEnabled").is_some_and(Ir::truthy)
        && source.get("seperateParametersByModel").is_some_and(Ir::truthy) {
        return Err(unsupported("seperateParameters"));
    }
    let projected = anthropic::project(source, budget).map_err(build_error)?;
    if !projected.ai_model.equals_ascii(b"reverse_proxy") && !projected.settings.additional_params.is_empty() {
        return Err(unsupported("additionalParams"));
    }
    // The Anthropic reply parser tests extractJson but reads the format from jsonSchema.
    let format = if source.get("jsonSchemaEnabled").is_some_and(Ir::truthy)
        && source.get("extractJson").is_some_and(Ir::truthy) {
        let format = source.get("jsonSchema").unwrap_or(&Ir::Undefined).stored_text(budget)
            .and_then(|format| format.map_or_else(|| Text::from_str("", budget), Ok))
            .map_err(|_| unsupported("requestBudget"))?;
        let units: Vec<_> = format.units().collect();
        if !supports_literal_json_extraction(&format) || risunest_cbs_experimental::cbs::parser::has_cbs_syntax(&units) {
            return Err(unsupported("jsonSchema"));
        }
        Some(format)
    } else { None };
    Ok(AnthropicConfig::new(projected, format))
}

fn provider_record(record: &Value, preset: bool, fields: &[&str], budget: &Budget) -> Result<Ir, Error> {
    let mut result = Ir::Object(OwnedVec::new(budget)?);
    let protection = ["disableSeperateParameterChangeOnPresetChange", "protectedPresetValues"];
    for &name in fields.iter().chain(protection.iter().take(if preset { 0 } else { protection.len() })) {
        let key = if preset {
            MIRRORS.iter().find(|(field, _)| *field == name).map(|(_, key)| *key).unwrap_or(name)
        } else { name };
        if let Some(value) = record.get(key) {
            result.define(Text::from_str(key, budget)?, ir_value(value, 0, budget)?, budget)?;
        }
    }
    Ok(result)
}
