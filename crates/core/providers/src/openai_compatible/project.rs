//! The settings projection for this family: every value `requestChatDataMain`, `reformater`, `applyParameters`,
//! `getAdditionalParameters` and `requestOpenAI` read from the database, from a [`Source`] of stored values, plus the
//! owner duties around `build_request`: the `reverse_proxy` overrides (`customAPIFormat`, `customProxyRequestModel`,
//! `forceReplaceUrl`, `proxyKey`), the key choice by `keyIdentifier`, `multiGen`, `extractJson` and the generation label.
//!
//! Stored values of the wrong type are read by the rules of `crate::stored`. Request arguments (`maxTokens`, `bias`,
//! `continue`, `noMultiGen`, `schema`, `extractJson`), the transport fields (`useStreaming`, `usePlainFetch`,
//! `requestRetrys`, `localNetworkMode`), the tokenizer and the target selection (`staticModel`, `subModel`,
//! `seperateModels`) stay with the caller.

use super::owner::{resolve_target, CustomModelRef, TargetSource};
use super::params;
use super::request::RequestInputs;
use super::responses_request::{self, ResponsesInputs, ResponsesSettings};
use super::settings::{OpenRouterProvider, Settings};
use super::BuildError;
use crate::catalog::{self, Provider, Source};
use crate::common::js;
use crate::common::{built::BuiltRequest, settings::SamplingSettings, tools::DecodedToolCall};
use crate::stored::{self, named, Reader};
use risunest_ir::provider::{LlmFlag, LlmFormat, ModelDescriptor, ProviderCall};
use risunest_ir::{Budget, Error, Text, Value};

/// The database fields [`project`] and [`catalog::describe`] read, by their TS names.
pub const FIELDS: &[&str] = &[
    "aiModel", "enableCustomFlags", "customFlags", "customAPIFormat", "forceReplaceUrl", "proxyKey", "proxyRequestModel",
    "customProxyRequestModel", "reverseProxyOobaMode", "reverseProxyOobaArgs", "newOAIHandle", "gptVisionQuality",
    "openrouterRequestModel", "generationSeed", "jsonSchemaEnabled", "strictJsonSchema", "extractJson", "OAIPrediction",
    "openrouterFallback", "openrouterMiddleOut", "openrouterProvider", "useInstructPrompt", "deepseekThinkingType",
    "deepseekReasoningEffort", "autofillRequestUrl", "openAIFlexProcessing", "openAIKey", "openrouterKey", "nanogptKey",
    "nanogptRequestModel", "nanogptRequestModelName", "nanogptUseSubscriptionEndpoint", "nanogptProvider", "OaiCompAPIKeys", "genTime",
    "additionalParams", "applyAdditionalParamsToAll", "systemContentReplacement", "systemRoleReplacement", "maxResponse",
    "temperature", "top_k", "repetition_penalty", "min_p", "top_a", "top_p", "frequencyPenalty", "PresensePenalty",
    "thinkingTokens", "reasoningEffort", "verbosity", "seperateParametersEnabled", "seperateParametersByModel",
    "seperateParameters",
];

/// What [`project`] derives for one request target.
pub struct Projected {
    /// The target's descriptor after the `reverse_proxy` overrides: `customAPIFormat` as its format and
    /// `customProxyRequestModel` as its `internalID`.
    pub model: ModelDescriptor,
    /// `targ.aiModel`, the target's id.
    pub ai_model: Text,
    pub provider_is_openai: bool,
    pub key_identifier: Option<Text>,
    /// `targ.key`: `db.proxyKey` for `reverse_proxy`.
    pub key: Option<Text>,
    /// `targ.customURL`: `db.forceReplaceUrl` for `reverse_proxy`.
    pub custom_url: Option<Text>,
    /// `db.maxResponse`, the `maxTokens` of a request whose argument sets none.
    pub max_tokens: f64,
    /// `supportsInlayImage()`: whether `db.aiModel` accepts images.
    pub main_model_has_image_input: bool,
    /// `applyParameters(...)` for the request's model mode, the `ProviderCall::sampling` of the request.
    pub sampling: Vec<(Text, Value)>,
    /// `getGenerationModelString(aiModel)`, the model name a generation records.
    pub label: Text,
    pub settings: Settings,
    responses_sampling: Option<SamplingSettings>,
    extract_json: Option<Text>,
}

impl Projected {
    /// `targ.multiGen` for a request with these `continue` and `noMultiGen` arguments.
    pub fn multi_gen(&self, continuing: bool, no_multi_gen: bool) -> bool {
        super::owner::multi_gen(self.settings.gen_time, &self.ai_model, continuing, no_multi_gen)
    }

    /// `arg.extractJson ?? db.extractJson` when it is not empty and `db.jsonSchemaEnabled || arg.schema` holds: the
    /// text [`super::response::ParseContext::extract_json`] takes after the owner has run it through `risuChatParser`.
    pub fn extract_json(&self, argument: Option<&Text>, schema_argument: bool, budget: &Budget) -> Result<Option<Text>, Error> {
        let Some(text) = argument.or(self.extract_json.as_ref()) else { return Ok(None) };
        if text.len_units() == 0 || !(self.settings.json_schema_enabled || schema_argument) { return Ok(None); }
        Ok(Some(text.copy(budget)?))
    }

    /// A copy of [`Self::model`] for the `ProviderCall` of one attempt, since [`Self::inputs`] borrows the rest.
    pub fn model_copy(&self, budget: &Budget) -> Result<ModelDescriptor, Error> {
        Ok(ModelDescriptor {
            id: self.model.id.copy(budget)?,
            internal_id: self.model.internal_id.as_ref().map(|text| text.copy(budget)).transpose()?,
            format: self.model.format,
            flags: self.model.flags.clone(),
            parameters: self.model.parameters.iter().map(|name| name.copy(budget)).collect::<Result<_, _>>()?,
            endpoint: self.model.endpoint.as_ref().map(|text| text.copy(budget)).transpose()?,
        })
    }

    /// A copy of [`Self::sampling`] for the `ProviderCall` of one attempt.
    pub fn sampling_copy(&self, budget: &Budget) -> Result<Vec<(Text, Value)>, Error> {
        self.sampling.iter().map(|(name, value)| Ok((name.copy(budget)?, stored::copy(value, 0, budget)?))).collect()
    }

    /// The [`RequestInputs`] of a request without a `maxTokens` argument.
    pub fn inputs<'a>(&'a self, logit_bias: &'a [(Text, f64)], multi_gen: bool) -> RequestInputs<'a> {
        RequestInputs {
            ai_model: &self.ai_model,
            provider_is_openai: self.provider_is_openai,
            key_identifier: self.key_identifier.as_ref(),
            key: self.key.as_ref(),
            custom_url: self.custom_url.as_ref(),
            max_tokens: self.max_tokens,
            logit_bias,
            multi_gen,
            main_model_has_image_input: self.main_model_has_image_input,
            settings: &self.settings,
        }
    }

    /// Builds the official stock Responses request from the captured owner settings.
    pub fn build_stock_responses_request(&self, call: &ProviderCall,
        decode_tool_call: &mut dyn FnMut(&Text) -> Result<Option<DecodedToolCall>, Error>, budget: &Budget) -> Result<BuiltRequest, BuildError> {
        let sampling = self.responses_sampling.as_ref().ok_or(BuildError::Unsupported("model"))?;
        let settings = ResponsesSettings {
            openai_key: self.settings.openai_key.copy(budget)?,
            proxy_key: Text::from_str("", budget)?,
            gpt_vision_quality: self.settings.gpt_vision_quality.copy(budget)?,
            new_oai_handle: self.settings.new_oai_handle,
            json_schema_enabled: self.settings.json_schema_enabled,
            strict_json_schema: self.settings.strict_json_schema,
            autofill_request_url: false,
            oai_comp_api_keys: Vec::new(),
            model_tools_search: false,
            additional_params: Vec::new(),
        };
        let inputs = ResponsesInputs { ai_model: &self.ai_model, key: None, custom_url: None, key_identifier: None,
            max_tokens: self.max_tokens, sampling, settings: &settings };
        responses_request::build_request(call, &inputs, decode_tool_call, budget)
    }
}

impl std::fmt::Debug for Projected {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let shown = |value: &Option<Text>| if value.is_some() { "Some(<redacted>)" } else { "None" };
        formatter.debug_struct("Projected")
            .field("model", &self.model)
            .field("ai_model", &self.ai_model)
            .field("provider_is_openai", &self.provider_is_openai)
            .field("key_identifier", &self.key_identifier)
            .field("key", &format_args!("{}", shown(&self.key)))
            .field("custom_url", &format_args!("{}", shown(&self.custom_url)))
            .field("max_tokens", &self.max_tokens)
            .field("main_model_has_image_input", &self.main_model_has_image_input)
            .field("sampling", &self.sampling)
            .field("label", &self.label)
            .field("settings", &self.settings)
            .field("extract_json", &format_args!("{}", shown(&self.extract_json)))
            .finish()
    }
}

/// Projects the stored settings onto a request for `descriptor`, the [`catalog::describe`] result of the target id,
/// in the model mode `mode` (`model`, `submodel`, `memory`, ...). An id outside the catalog declines as `model`, and a
/// `customAPIFormat` that is no `LLMFormat` number as `format`.
pub fn project(source: &dyn Source, mut descriptor: ModelDescriptor, mode: &Text, budget: &Budget) -> Result<Projected, BuildError> {
    let entry = catalog::entry(&descriptor.id).ok_or(BuildError::Unsupported("model"))?;
    let reader = Reader { source, budget };
    let ai_model = descriptor.id.copy(budget)?;
    let reverse_proxy = ai_model.equals_ascii(b"reverse_proxy");

    let proxy_key = reader.text("proxyKey")?;
    let force_replace_url = reader.text("forceReplaceUrl")?;
    let custom_proxy_request_model = reader.text("customProxyRequestModel")?;
    let no_custom_models: [CustomModelRef<'_>; 0] = [];
    let target = resolve_target(&TargetSource {
        ai_model: &ai_model, proxy_key: &proxy_key, force_replace_url: &force_replace_url,
        custom_proxy_request_model: &custom_proxy_request_model, custom_models: &no_custom_models,
    }, budget)?;
    target.apply(&mut descriptor, budget)?;
    if reverse_proxy {
        descriptor.format = catalog::format_of(reader.number("customAPIFormat", f64::NAN)?).ok_or(BuildError::Unsupported("format"))?;
    }

    let stock_responses = entry.provider == Provider::OpenAI && descriptor.format == LlmFormat::OpenAIResponseAPI;
    let additional_params = if stock_responses { Vec::new() } else {
        let additional = reader.pair_list("additionalParams")?;
        params::additional_parameters(&ai_model, &additional, reader.flag("applyAdditionalParamsToAll"), None, budget)?
    };
    let openrouter_provider = match reader.get("openrouterProvider") {
        Some(value) if value.object().is_some() => Some(OpenRouterProvider {
            order: reader.text_list(named(Some(value), "order"))?,
            only: reader.text_list(named(Some(value), "only"))?,
            ignore: reader.text_list(named(Some(value), "ignore"))?,
        }),
        _ => None,
    };
    let reverse_proxy_ooba_mode = reader.flag("reverseProxyOobaMode");
    let settings = Settings {
        new_oai_handle: reader.flag("newOAIHandle"),
        gpt_vision_quality: reader.text("gptVisionQuality")?,
        reverse_proxy_ooba_mode,
        reverse_proxy_ooba_args: match reader.get("reverseProxyOobaArgs") { Some(value) => stored::copy(value, 0, budget)?, None => Value::Undefined },
        proxy_request_model: reader.text("proxyRequestModel")?,
        custom_proxy_request_model: custom_proxy_request_model.copy(budget)?,
        openrouter_request_model: reader.text("openrouterRequestModel")?,
        generation_seed: reader.number("generationSeed", f64::NAN)?,
        json_schema_enabled: reader.flag("jsonSchemaEnabled"),
        strict_json_schema: reader.get("strictJsonSchema").filter(|value| !matches!(value, Value::Undefined | Value::Null)).map(Value::truthy),
        oai_prediction: reader.text("OAIPrediction")?,
        openrouter_fallback: reader.flag("openrouterFallback"),
        openrouter_middle_out: reader.flag("openrouterMiddleOut"),
        openrouter_provider,
        use_instruct_prompt: reader.flag("useInstructPrompt"),
        deepseek_thinking_enabled: reader.text("deepseekThinkingType")?.equals_ascii(b"enabled"),
        deepseek_reasoning_effort: reader.optional_text("deepseekReasoningEffort")?,
        autofill_request_url: reader.flag("autofillRequestUrl"),
        open_ai_flex_processing: reader.flag("openAIFlexProcessing"),
        openai_key: reader.text("openAIKey")?,
        proxy_key: proxy_key.copy(budget)?,
        openrouter_key: reader.text("openrouterKey")?,
        nanogpt_key: reader.text("nanogptKey")?,
        nanogpt_request_model: reader.text("nanogptRequestModel")?,
        nanogpt_use_subscription_endpoint: reader.flag("nanogptUseSubscriptionEndpoint"),
        nanogpt_provider: reader.text("nanogptProvider")?,
        oai_comp_api_keys: reader.text_entries("OaiCompAPIKeys")?,
        gen_time: reader.number("genTime", f64::NAN)?,
        additional_params,
        system_content_replacement: reader.optional_text("systemContentReplacement")?.filter(|text| text.len_units() != 0),
        system_role_replacement: reader.role("systemRoleReplacement")?,
    };

    let sampling_settings = reader.sampling_settings()?;
    let (sampling, responses_sampling) = if stock_responses {
        (Vec::new(), Some(sampling_settings))
    } else {
        (params::apply_parameters(&descriptor.parameters, &sampling_settings, mode, &descriptor.id, budget)?, None)
    };
    let main_model = reader.text("aiModel")?;
    let main_flags = if main_model.equals(&ai_model) { None } else { Some(catalog::describe(&main_model, source, budget)?.flags) };
    let main_model_has_image_input = main_flags.as_deref().unwrap_or(&descriptor.flags).contains(&LlmFlag::HasImageInput);
    let label = if reverse_proxy {
        let name = if reverse_proxy_ooba_mode { Text::from_str("ooba", budget)? } else { custom_proxy_request_model };
        js::concat(&Text::from_str("custom-", budget)?, &name, budget)?
    } else if ai_model.equals_ascii(b"openrouter") {
        js::concat(&Text::from_str("openrouter-", budget)?, &settings.openrouter_request_model, budget)?
    } else if ai_model.equals_ascii(b"nanogpt") {
        let name = reader.optional_text("nanogptRequestModelName")?.filter(|text| text.len_units() != 0);
        let model_label = name.as_ref().unwrap_or(&settings.nanogpt_request_model);
        let mut label = js::concat(&Text::from_str("NanoGPT ", budget)?, model_label, budget)?;
        if settings.nanogpt_use_subscription_endpoint { label.append(&Text::from_str(" [SUB]", budget)?)?; }
        label
    } else { ai_model.copy(budget)? };

    Ok(Projected {
        model: descriptor,
        provider_is_openai: entry.provider == Provider::OpenAI,
        key_identifier: entry.key_identifier.map(|name| Text::from_str(name, budget)).transpose()?,
        key: target.key,
        custom_url: target.custom_url,
        max_tokens: reader.number("maxResponse", f64::NAN)?,
        main_model_has_image_input,
        sampling,
        label,
        responses_sampling,
        extract_json: reader.optional_text("extractJson")?,
        settings,
        ai_model,
    })
}

/// The database fields [`project_ollama_cloud`] reads besides [`FIELDS`].
pub const OLLAMA_CLOUD_FIELDS: &[&str] = &["ollamaApiKey", "ollamaCloudModel", "ollamaModel", "ollamaModelName"];

/// [`project`] for `ollama-cloud` when `ollamaRequestFormat` selects this format: `requestOllama` passes `ollamaApiKey`,
/// an empty one included, the ollama.com chat completions URL and `ollamaCloudModel` as the `internalID` to
/// `requestOpenAI`, which builds every format but Mistral as a chat completions request.
pub fn project_ollama_cloud(source: &dyn Source, descriptor: ModelDescriptor, mode: &Text, budget: &Budget) -> Result<Projected, BuildError> {
    if !descriptor.id.equals_ascii(b"ollama-cloud") { return Err(BuildError::Unsupported("model")); }
    let reader = Reader { source, budget };
    let mut projected = project(source, descriptor, mode, budget)?;
    let model = reader.text("ollamaCloudModel")?;
    // `sendChat` records `getGenerationModelString()`, which names the local Ollama model, since this reply names no model.
    let local = reader.text("ollamaModel")?;
    let name = reader.optional_text("ollamaModelName")?.filter(|name| name.len_units() != 0);
    projected.label = js::concat(&Text::from_str("Ollama Local ", budget)?, name.as_ref().unwrap_or(&local), budget)?;
    projected.model.internal_id = Some(model);
    projected.model.format = LlmFormat::OpenAICompatible;
    projected.key = Some(reader.text("ollamaApiKey")?);
    projected.custom_url = Some(Text::from_str("https://ollama.com/v1/chat/completions", budget)?);
    Ok(projected)
}
