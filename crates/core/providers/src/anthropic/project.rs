//! Stored database values for an Anthropic Messages request. The owner selects the mode and supplies messages.

use super::request::RequestInputs;
use super::settings::{Settings, ThinkingType};
use super::BuildError;
use crate::catalog::{self, Source};
use crate::common::attempts::{AttemptRule, DEFAULT_REQUEST_RETRYS};
use crate::common::{js, params};
use crate::common::reformat::SystemReplacement;
use crate::stored::Reader;
use risunest_ir::provider::{LlmFormat, ModelDescriptor};
use risunest_ir::{Budget, Error, Text, Value};

/// Fields read by the Messages projection. The owner supplies the signing clock for Bedrock.
pub const FIELDS: &[&str] = &[
    "aiModel", "enableCustomFlags", "customFlags", "customAPIFormat", "customProxyRequestModel", "reverseProxyOobaMode",
    "claudeAPIKey", "proxyKey", "forceReplaceUrl", "maxResponse", "temperature", "top_k", "top_p", "frequencyPenalty",
    "PresensePenalty", "repetition_penalty", "min_p", "top_a", "thinkingTokens", "reasoningEffort", "verbosity",
    "seperateParametersEnabled", "seperateParametersByModel", "seperateParameters", "autofillRequestUrl",
    "claude1HourCaching", "thinkingType", "adaptiveThinkingEffort", "usePlainFetch", "claudeBatching",
    "additionalParams", "applyAdditionalParamsToAll", "requestRetrys", "antiServerOverloads",
    "systemContentReplacement", "systemRoleReplacement",
];

pub struct Projected {
    pub descriptor: ModelDescriptor,
    pub ai_model: Text,
    pub key: Option<Text>,
    pub custom_url: Option<Text>,
    pub max_tokens: f64,
    pub sampling: Vec<(Text, Value)>,
    pub settings: Settings,
    pub attempts: AttemptRule,
    pub label: Text,
    missing_http_key: Option<Text>,
    system_content_replacement: Option<Text>,
    system_role_replacement: Option<risunest_ir::chat::Role>,
}

impl Projected {
    pub fn model_copy(&self, budget: &Budget) -> Result<ModelDescriptor, Error> {
        let model = &self.descriptor;
        Ok(ModelDescriptor {
            id: model.id.copy(budget)?,
            internal_id: model.internal_id.as_ref().map(|text| text.copy(budget)).transpose()?,
            format: model.format,
            flags: model.flags.clone(),
            parameters: model.parameters.iter().map(|name| name.copy(budget)).collect::<Result<_, _>>()?,
            endpoint: model.endpoint.as_ref().map(|text| text.copy(budget)).transpose()?,
        })
    }

    pub fn sampling_copy(&self, budget: &Budget) -> Result<Vec<(Text, Value)>, Error> {
        self.sampling.iter().map(|(name, value)| Ok((name.copy(budget)?, crate::stored::copy(value, 0, budget)?))).collect()
    }

    pub fn inputs(&self) -> RequestInputs<'_> {
        RequestInputs {
            ai_model: &self.ai_model, key: self.key.as_ref(), custom_url: self.custom_url.as_ref(),
            max_tokens: self.max_tokens, now_ms: 0, settings: &self.settings,
        }
    }

    pub fn http_inputs(&self) -> RequestInputs<'_> {
        RequestInputs { key: self.key.as_ref().or(self.missing_http_key.as_ref()), ..self.inputs() }
    }

    pub fn system_replacement(&self) -> SystemReplacement<'_> {
        SystemReplacement { content: self.system_content_replacement.as_ref(), role: self.system_role_replacement }
    }
}

impl std::fmt::Debug for Projected {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Projected")
            .field("ai_model", &self.ai_model)
            .field("key", &"<redacted>")
            .field("custom_url", &"<redacted>")
            .field("max_tokens", &self.max_tokens)
            .field("settings", &self.settings)
            .field("attempts", &self.attempts)
            .finish_non_exhaustive()
    }
}

/// The stored main-model settings for an Anthropic Messages or Bedrock Claude request.
pub fn project(source: &dyn Source, budget: &Budget) -> Result<Projected, BuildError> {
    project_in_mode(source, &js::text("model", budget)?, budget)
}

/// [`project`] for a request in the model mode `mode` (`model`, `memory`, ...), which selects the separate parameters.
pub fn project_in_mode(source: &dyn Source, mode: &Text, budget: &Budget) -> Result<Projected, BuildError> {
    let reader = Reader { source, budget };
    let ai_model = reader.text("aiModel")?;
    let mut descriptor = catalog::describe(&ai_model, source, budget)?;
    let reverse = ai_model.equals_ascii(b"reverse_proxy");
    if reverse {
        descriptor.format = catalog::format_of(reader.number("customAPIFormat", f64::NAN)?)
            .ok_or(BuildError::Unsupported("format"))?;
        descriptor.internal_id = Some(reader.text("customProxyRequestModel")?);
    }
    if !matches!(descriptor.format, LlmFormat::Anthropic | LlmFormat::AnthropicLegacy)
        && !ai_model.as_unicode().is_some_and(catalog::is_bedrock_claude) {
        return Err(BuildError::Unsupported("format"));
    }
    let key_field = if reverse { "proxyKey" } else { "claudeAPIKey" };
    let custom = reader.target(&ai_model)?;
    let key = if !reverse && custom.key.is_some() { custom.key } else { reader.optional_text(key_field)? };
    // The Tauri HTTP plugin constructs a Fetch Headers object from the original credential field.
    let missing_http_key = match reader.get(key_field) {
        None | Some(Value::Undefined) => Some(js::text("undefined", budget)?),
        Some(Value::Null) => Some(js::text("null", budget)?),
        _ => None,
    };
    let custom_url = if reverse { reader.optional_text("forceReplaceUrl")? } else { custom.custom_url };
    let label = if reverse {
        let prefix = js::text("custom-", budget)?;
        if reader.flag("reverseProxyOobaMode") {
            js::concat(&prefix, &js::text("ooba", budget)?, budget)?
        } else {
            js::concat(&prefix, descriptor.internal_id.as_ref().expect("reverse proxy model"), budget)?
        }
    } else { ai_model.copy(budget)? };

    let thinking_type = match reader.optional_text("thinkingType")?.as_ref().and_then(Text::as_unicode) {
        Some("off") => ThinkingType::Off,
        Some("budget") => ThinkingType::Budget,
        Some("adaptive") => ThinkingType::Adaptive,
        _ => ThinkingType::Other,
    };
    let settings = Settings {
        claude_api_key: js::text("", budget)?,
        proxy_key: js::text("", budget)?,
        autofill_request_url: reader.flag("autofillRequestUrl"),
        claude_one_hour_caching: reader.flag("claude1HourCaching"),
        thinking_type,
        adaptive_thinking_effort: reader.optional_text("adaptiveThinkingEffort")?,
        use_plain_fetch: reader.flag("usePlainFetch"),
        claude_batching: reader.flag("claudeBatching"),
        additional_params: reader.additional_parameters(&ai_model)?,
    };
    let mut sampling = params::apply_parameters(&descriptor.parameters, &reader.sampling_settings()?,
        mode, &ai_model, budget)?;
    // The Messages builder removes the thinking block for an explicit null budget before it serializes.
    if matches!(reader.get("thinkingTokens"), Some(Value::Null)) {
        if let Some((_, value)) = sampling.iter_mut()
            .find(|(name, value)| name.equals_ascii(b"thinking_tokens") && matches!(value, Value::Number(number) if number.is_nan())) {
            *value = Value::Null;
        }
    }
    Ok(Projected {
        descriptor, ai_model, key, custom_url, settings, sampling, label, missing_http_key,
        max_tokens: reader.number("maxResponse", f64::NAN)?,
        attempts: AttemptRule {
            request_retrys: reader.number("requestRetrys", DEFAULT_REQUEST_RETRYS)?,
            half_on_overload: reader.flag("antiServerOverloads"),
        },
        system_content_replacement: reader.optional_text("systemContentReplacement")?,
        system_role_replacement: reader.role("systemRoleReplacement")?,
    })
}

/// Fields read by the Ollama Cloud Messages projection.
pub const OLLAMA_CLOUD_FIELDS: &[&str] = &[
    "aiModel", "enableCustomFlags", "customFlags", "ollamaApiKey", "ollamaCloudModel", "ollamaModel", "ollamaModelName", "maxResponse",
    "temperature", "top_k", "top_p", "frequencyPenalty", "PresensePenalty", "repetition_penalty", "min_p", "top_a",
    "thinkingTokens", "reasoningEffort", "verbosity", "seperateParametersEnabled", "seperateParametersByModel",
    "seperateParameters", "claude1HourCaching", "thinkingType", "adaptiveThinkingEffort", "usePlainFetch",
    "additionalParams", "applyAdditionalParamsToAll", "requestRetrys", "antiServerOverloads",
    "systemContentReplacement", "systemRoleReplacement",
];

/// The stored settings for `ollama-cloud` when `ollamaRequestFormat` selects the Messages format: `requestOllama`
/// passes `ollamaApiKey`, the ollama.com Messages URL and `ollamaCloudModel` with three sampling parameters to
/// `requestClaude`, which then neither autofills the URL nor batches.
pub fn project_ollama_cloud(source: &dyn Source, budget: &Budget) -> Result<Projected, BuildError> {
    project_ollama_cloud_in_mode(source, &js::text("model", budget)?, budget)
}

/// [`project_ollama_cloud`] with the separate parameters for the caller's mode.
pub fn project_ollama_cloud_in_mode(source: &dyn Source, mode: &Text, budget: &Budget) -> Result<Projected, BuildError> {
    let reader = Reader { source, budget };
    let ai_model = reader.text("aiModel")?;
    if !ai_model.equals_ascii(b"ollama-cloud") { return Err(BuildError::Unsupported("model")); }
    let key = reader.text("ollamaApiKey")?;
    let mut descriptor = catalog::describe(&ai_model, source, budget)?;
    let model = reader.text("ollamaCloudModel")?;
    descriptor.internal_id = Some(model.copy(budget)?);
    descriptor.parameters = ["temperature", "top_k", "top_p"].into_iter().map(|name| js::text(name, budget)).collect::<Result<_, _>>()?;
    // `sendChat` records `getGenerationModelString()`, which names the local Ollama model, since this reply names no model.
    let local = reader.text("ollamaModel")?;
    let name = reader.optional_text("ollamaModelName")?.filter(|name| name.len_units() != 0);
    let label = js::concat(&js::text("Ollama Local ", budget)?, name.as_ref().unwrap_or(&local), budget)?;

    let thinking_type = match reader.optional_text("thinkingType")?.as_ref().and_then(Text::as_unicode) {
        Some("off") => ThinkingType::Off,
        Some("budget") => ThinkingType::Budget,
        Some("adaptive") => ThinkingType::Adaptive,
        _ => ThinkingType::Other,
    };
    let settings = Settings {
        // `requestClaude` sends `claudeAPIKey` for an empty Ollama key. Another provider's key never goes to ollama.com,
        // so an empty Ollama key is sent as TypeScript sends it when both keys are empty.
        claude_api_key: js::text("", budget)?,
        proxy_key: js::text("", budget)?,
        autofill_request_url: false,
        claude_one_hour_caching: reader.flag("claude1HourCaching"),
        thinking_type,
        adaptive_thinking_effort: reader.optional_text("adaptiveThinkingEffort")?,
        use_plain_fetch: reader.flag("usePlainFetch"),
        claude_batching: false,
        additional_params: reader.additional_parameters(&ai_model)?,
    };
    let sampling = params::apply_parameters(&descriptor.parameters, &reader.sampling_settings()?,
        mode, &ai_model, budget)?;
    Ok(Projected {
        descriptor, ai_model, settings, sampling, label,
        key: Some(key),
        custom_url: Some(js::text("https://ollama.com/v1/messages", budget)?),
        missing_http_key: None,
        max_tokens: reader.number("maxResponse", f64::NAN)?,
        attempts: AttemptRule {
            request_retrys: reader.number("requestRetrys", DEFAULT_REQUEST_RETRYS)?,
            half_on_overload: reader.flag("antiServerOverloads"),
        },
        system_content_replacement: reader.optional_text("systemContentReplacement")?,
        system_role_replacement: reader.role("systemRoleReplacement")?,
    })
}
