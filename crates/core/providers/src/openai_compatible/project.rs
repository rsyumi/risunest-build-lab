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
use super::settings::{OpenRouterProvider, ParameterValues, SamplingSettings, Settings};
use super::BuildError;
use crate::catalog::{self, Provider, Source};
use crate::common::js;
use crate::stored::{self, Sample};
use risunest_ir::chat::Role;
use risunest_ir::provider::{LlmFlag, ModelDescriptor};
use risunest_ir::{Budget, Error, Text, Value};

/// The database fields [`project`] and [`catalog::describe`] read, by their TS names.
pub const FIELDS: &[&str] = &[
    "aiModel", "enableCustomFlags", "customFlags", "customAPIFormat", "forceReplaceUrl", "proxyKey", "proxyRequestModel",
    "customProxyRequestModel", "reverseProxyOobaMode", "reverseProxyOobaArgs", "newOAIHandle", "gptVisionQuality",
    "openrouterRequestModel", "generationSeed", "jsonSchemaEnabled", "strictJsonSchema", "extractJson", "OAIPrediction",
    "openrouterFallback", "openrouterMiddleOut", "openrouterProvider", "useInstructPrompt", "deepseekThinkingType",
    "deepseekReasoningEffort", "autofillRequestUrl", "openAIFlexProcessing", "openAIKey", "openrouterKey", "nanogptKey",
    "nanogptRequestModel", "nanogptUseSubscriptionEndpoint", "nanogptProvider", "OaiCompAPIKeys", "genTime",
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

struct Reader<'a> {
    source: &'a dyn Source,
    budget: &'a Budget,
}

impl Reader<'_> {
    fn get(&self, name: &str) -> Option<&Value> { self.source.get(name) }

    fn text(&self, name: &str) -> Result<Text, Error> {
        match stored::text(self.get(name), self.budget)? { Some(text) => Ok(text), None => Text::from_str("", self.budget) }
    }

    fn optional_text(&self, name: &str) -> Result<Option<Text>, Error> { stored::text(self.get(name), self.budget) }

    fn flag(&self, name: &str) -> bool { stored::truthy(self.get(name)) }

    /// A number field. An array or an object takes the field default; `fallback` is what TS reads for a field that is
    /// absent and has no default.
    fn number(&self, name: &str, fallback: f64) -> Result<f64, Error> {
        if let Some(number) = stored::number(self.get(name), self.budget)? { return Ok(number); }
        if !matches!(self.get(name), Some(Value::Array(_) | Value::Object(_))) { return Ok(fallback); }
        Ok(stored::number(self.source.default(name), self.budget)?.unwrap_or(fallback))
    }

    /// The entries of a stored object, each value read as text.
    fn text_entries(&self, name: &str) -> Result<Vec<(Text, Text)>, Error> {
        stored::entries(self.get(name)).iter().map(|(key, value)| Ok((key.copy(self.budget)?, self.text_of(Some(value))?))).collect()
    }

    /// `db.additionalParams`: the `[key, value]` entries, each read as text; an entry that is not an array is skipped.
    fn pair_list(&self, name: &str) -> Result<Vec<(Text, Text)>, Error> {
        let mut output = Vec::new();
        for item in stored::items(self.get(name)) {
            let Some(pair) = item.array() else { continue };
            output.push((self.text_of(pair.first())?, self.text_of(pair.get(1))?));
        }
        Ok(output)
    }

    fn text_of(&self, value: Option<&Value>) -> Result<Text, Error> {
        match stored::text(value, self.budget)? { Some(text) => Ok(text), None => Text::from_str("", self.budget) }
    }

    fn text_list(&self, value: Option<&Value>) -> Result<Vec<Text>, Error> {
        stored::items(value).iter().filter_map(|item| stored::text(Some(item), self.budget).transpose()).collect()
    }
}

/// `(database name, separate-set name, divided by 100, a word)` for each `ParameterValues` field, in field order.
const SAMPLING: [(&str, &str, bool, bool); 11] = [
    ("temperature", "temperature", true, false), ("top_k", "top_k", false, false),
    ("repetition_penalty", "repetition_penalty", false, false), ("min_p", "min_p", false, false), ("top_a", "top_a", false, false),
    ("top_p", "top_p", false, false), ("frequencyPenalty", "frequency_penalty", true, false),
    ("PresensePenalty", "presence_penalty", true, false), ("thinkingTokens", "thinking_tokens", false, false),
    ("reasoningEffort", "reasoning_effort", false, true), ("verbosity", "verbosity", false, true),
];

/// The value [`params::apply_parameters`] reads for a sample. On the database path an absent value is left out of the
/// body (`-1000`), and an absent scaled one is `undefined / 100`, sent as `null` (`NaN`); a separate set skips both.
/// `null / 100` is `0`; an unscaled `null` is sent as `null` (`NaN`), and a separate set skips it.
fn encode(sample: Sample, scaled: bool, word: bool, separate: bool) -> f64 {
    match sample {
        Sample::Number(number) => number,
        _ if word => f64::NAN,
        Sample::Absent => if separate || scaled { f64::NAN } else { -1000.0 },
        Sample::Null => if scaled { 0.0 } else { f64::NAN },
    }
}

fn parameter_values(read: &dyn Fn(usize) -> Result<f64, Error>) -> Result<ParameterValues, Error> {
    Ok(ParameterValues {
        temperature: read(0)?, top_k: read(1)?, repetition_penalty: read(2)?, min_p: read(3)?, top_a: read(4)?, top_p: read(5)?,
        frequency_penalty: read(6)?, presence_penalty: read(7)?, thinking_tokens: read(8)?, reasoning_effort: read(9)?, verbosity: read(10)?,
    })
}

fn field<'a>(value: Option<&'a Value>, key: &Text) -> Option<&'a Value> {
    stored::entries(value).iter().find(|(name, _)| name.equals(key)).map(|(_, value)| value)
}

fn named<'a>(value: Option<&'a Value>, key: &str) -> Option<&'a Value> {
    stored::entries(value).iter().find(|(name, _)| name.equals_ascii(key.as_bytes())).map(|(_, value)| value)
}

/// The separate-parameter sets of a stored table. A set that is `null` is left out, so choosing it throws as
/// `sepParams.temperature` does; `skip_falsy` leaves out every falsy set, as the `!sepParams` check of the overrides
/// does. A set that is not an object reads every field as absent.
fn separate_sets(table: Option<&Value>, defaults: Option<&Value>, skip_falsy: bool, budget: &Budget) -> Result<Vec<(Text, ParameterValues)>, Error> {
    let mut output = Vec::new();
    for (key, set) in stored::entries(table) {
        if matches!(set, Value::Undefined | Value::Null) || (skip_falsy && !set.truthy()) { continue; }
        let default_set = field(defaults, key);
        let values = parameter_values(&|index| {
            let (_, name, scaled, word) = SAMPLING[index];
            Ok(encode(stored::sample(named(Some(set), name), named(default_set, name), budget)?, scaled, word, true))
        })?;
        output.push((key.copy(budget)?, values));
    }
    Ok(output)
}

fn sampling_settings(reader: &Reader<'_>) -> Result<SamplingSettings, Error> {
    let budget = reader.budget;
    let base = parameter_values(&|index| {
        let (name, _, scaled, word) = SAMPLING[index];
        Ok(encode(stored::sample(reader.get(name), reader.source.default(name), budget)?, scaled, word, false))
    })?;
    let table = reader.get("seperateParameters");
    let defaults = reader.source.default("seperateParameters");
    Ok(SamplingSettings {
        base,
        separate_enabled: reader.flag("seperateParametersEnabled"),
        separate_by_model: reader.flag("seperateParametersByModel"),
        by_mode: separate_sets(table, defaults, false, budget)?,
        overrides: separate_sets(named(table, "overrides"), named(defaults, "overrides"), true, budget)?,
    })
}

/// `db.systemRoleReplacement || 'user'`. A role name the chat format does not have reads as `user`.
fn role(text: Option<Text>) -> Option<Role> {
    let text = text?;
    [("system", Role::System), ("user", Role::User), ("assistant", Role::Assistant), ("function", Role::Function)]
        .into_iter().find(|(name, _)| text.equals_ascii(name.as_bytes())).map(|(_, role)| role)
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

    let additional = reader.pair_list("additionalParams")?;
    let additional_params = params::additional_parameters(&ai_model, &additional, reader.flag("applyAdditionalParamsToAll"), None, budget)?;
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
        system_role_replacement: role(reader.optional_text("systemRoleReplacement")?),
    };

    let sampling = params::apply_parameters(&descriptor.parameters, &sampling_settings(&reader)?, mode, &descriptor.id, budget)?;
    let main_model = reader.text("aiModel")?;
    let main_flags = if main_model.equals(&ai_model) { None } else { Some(catalog::describe(&main_model, source, budget)?.flags) };
    let main_model_has_image_input = main_flags.as_deref().unwrap_or(&descriptor.flags).contains(&LlmFlag::HasImageInput);
    let label = if reverse_proxy {
        let name = if reverse_proxy_ooba_mode { Text::from_str("ooba", budget)? } else { custom_proxy_request_model };
        js::concat(&Text::from_str("custom-", budget)?, &name, budget)?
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
        extract_json: reader.optional_text("extractJson")?,
        settings,
        ai_model,
    })
}
