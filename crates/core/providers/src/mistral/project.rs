//! Stored database values for a Mistral request: a stock Mistral model, or `reverse_proxy` in `LLMFormat.Mistral`.

use super::request::{MistralInputs, MistralSettings};
use super::BuildError;
use crate::catalog::{self, Source};
use crate::common::js;
use crate::common::owner::{resolve_target, CustomModelRef, TargetSource};
use crate::common::params;
use crate::common::reformat::SystemReplacement;
use crate::common::settings::SamplingSettings;
use crate::stored::{self, Reader};
use risunest_ir::chat::Role;
use risunest_ir::provider::{LlmFormat, ModelDescriptor};
use risunest_ir::{Budget, Error, Text, Value};

/// The database fields [`project`] and [`catalog::describe`] read, by their TS names.
pub const FIELDS: &[&str] = &[
    "aiModel", "enableCustomFlags", "customFlags", "customAPIFormat", "forceReplaceUrl", "proxyKey", "customProxyRequestModel",
    "reverseProxyOobaMode", "newOAIHandle", "mistralKey", "maxResponse", "temperature", "top_k", "repetition_penalty", "min_p",
    "top_a", "top_p", "frequencyPenalty", "PresensePenalty", "thinkingTokens", "reasoningEffort", "verbosity",
    "seperateParametersEnabled", "seperateParametersByModel", "seperateParameters", "systemContentReplacement",
    "systemRoleReplacement",
];

const PARAMETERS: [&str; 4] = ["temperature", "presence_penalty", "frequency_penalty", "top_p"];

pub struct Projected {
    pub descriptor: ModelDescriptor,
    /// `targ.aiModel`, which the request also sends as `model`.
    pub ai_model: Text,
    pub settings: MistralSettings,
    /// `getGenerationModelString(aiModel)`, the model name a generation records.
    pub label: Text,
    /// `targ.key`: `db.proxyKey` for `reverse_proxy`.
    key: Option<Text>,
    /// `targ.customURL`: `db.forceReplaceUrl` for `reverse_proxy`.
    custom_url: Option<Text>,
    /// Whether `db.mistralKey` is a stored value rather than the `undefined` or `null` the header spells out.
    stored_key: bool,
    max_tokens: f64,
    sampling: SamplingSettings,
    system_content: Option<Text>,
    system_role: Option<Role>,
}

impl Projected {
    pub fn model_copy(&self, budget: &Budget) -> Result<ModelDescriptor, Error> {
        let model = &self.descriptor;
        Ok(ModelDescriptor {
            id: model.id.copy(budget)?,
            internal_id: model.internal_id.as_ref().map(|id| id.copy(budget)).transpose()?,
            format: model.format,
            flags: model.flags.clone(),
            parameters: model.parameters.iter().map(|name| name.copy(budget)).collect::<Result<_, _>>()?,
            endpoint: None,
        })
    }

    pub fn inputs(&self) -> MistralInputs<'_> {
        MistralInputs {
            ai_model: &self.ai_model, key: self.key.as_ref(), custom_url: self.custom_url.as_ref(), max_tokens: self.max_tokens,
            sampling: &self.sampling, settings: &self.settings,
        }
    }

    pub fn system_replacement(&self) -> SystemReplacement<'_> {
        SystemReplacement { content: self.system_content.as_ref(), role: self.system_role }
    }

    /// The stored credential the `Authorization` header carries, if any.
    pub fn credential(&self) -> Option<&Text> {
        self.key.as_ref().or(self.stored_key.then_some(&self.settings.mistral_key))
    }
}

impl std::fmt::Debug for Projected {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let shown = |value: &Option<Text>| if value.is_some() { "Some(<redacted>)" } else { "None" };
        formatter.debug_struct("Projected")
            .field("descriptor", &self.descriptor)
            .field("ai_model", &self.ai_model)
            .field("settings", &self.settings)
            .field("label", &self.label)
            .field("key", &format_args!("{}", shown(&self.key)))
            .field("custom_url", &format_args!("{}", shown(&self.custom_url)))
            .field("max_tokens", &self.max_tokens)
            .finish_non_exhaustive()
    }
}

/// `"Bearer " + db.mistralKey` spells an absent key `undefined` and a null one `null`.
fn mistral_key(value: Option<&Value>, budget: &Budget) -> Result<(Text, bool), Error> {
    match stored::text(value, budget)? {
        Some(key) => Ok((key, true)),
        None => Ok((Text::from_str(if matches!(value, Some(Value::Null)) { "null" } else { "undefined" }, budget)?, false)),
    }
}

/// Projects the stored settings onto a main-model Mistral request. Any other model declines as `model`, and a
/// `reverse_proxy` whose `customAPIFormat` is not `LLMFormat.Mistral` as `format`.
pub fn project(source: &dyn Source, budget: &Budget) -> Result<Projected, BuildError> {
    project_in_mode(source, &Text::from_str("model", budget)?, budget)
}

/// [`project`] for a request in the model mode `mode` (`model`, `memory`, ...), which selects the separate parameters.
pub fn project_in_mode(source: &dyn Source, mode: &Text, budget: &Budget) -> Result<Projected, BuildError> {
    let reader = Reader { source, budget };
    let ai_model = reader.text("aiModel")?;
    let reverse_proxy = ai_model.equals_ascii(b"reverse_proxy");
    if !reverse_proxy && !ai_model.as_unicode().is_some_and(catalog::is_direct_mistral) { return Err(BuildError::Unsupported("model")); }
    let mut descriptor = catalog::describe(&ai_model, source, budget)?;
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
    if descriptor.format != LlmFormat::Mistral { return Err(BuildError::Unsupported("format")); }

    let sampling = reader.sampling_settings()?;
    // `applyParameters` throws for a missing model-specific set before any request is made.
    let names = PARAMETERS.iter().map(|name| Text::from_str(name, budget)).collect::<Result<Vec<_>, _>>()?;
    params::apply_parameters(&names, &sampling, mode, &descriptor.id, budget)?;

    let reverse_proxy_ooba_mode = reader.flag("reverseProxyOobaMode");
    let label = if reverse_proxy {
        let name = if reverse_proxy_ooba_mode { Text::from_str("ooba", budget)? } else { custom_proxy_request_model };
        js::concat(&Text::from_str("custom-", budget)?, &name, budget)?
    } else { ai_model.copy(budget)? };
    let (mistral_key, stored_key) = mistral_key(reader.get("mistralKey"), budget)?;
    Ok(Projected {
        descriptor,
        settings: MistralSettings { mistral_key, new_oai_handle: reader.flag("newOAIHandle"), reverse_proxy_ooba_mode },
        label,
        key: target.key,
        custom_url: target.custom_url,
        stored_key,
        max_tokens: reader.number("maxResponse", 500.0)?,
        sampling,
        system_content: reader.optional_text("systemContentReplacement")?.filter(|text| text.len_units() != 0),
        system_role: reader.role("systemRoleReplacement")?,
        ai_model,
    })
}
