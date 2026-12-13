//! Stored database values for a request of the stock `kobold` model.

use super::{KoboldInputs, KoboldSettings};
use crate::catalog::{self, Source};
use crate::common::params;
use crate::common::reformat::SystemReplacement;
use crate::common::settings::SamplingSettings;
use crate::common::BuildError;
use crate::stored::Reader;
use risunest_ir::chat::Role;
use risunest_ir::provider::{LlmFormat, ModelDescriptor};
use risunest_ir::{Budget, Error, Text};

/// The database fields [`project`] and [`catalog::describe`] read, by their TS names.
pub const FIELDS: &[&str] = &[
    "aiModel", "enableCustomFlags", "customFlags", "koboldURL", "maxContext", "maxResponse", "temperature", "top_k",
    "repetition_penalty", "min_p", "top_a", "top_p", "frequencyPenalty", "PresensePenalty", "thinkingTokens", "reasoningEffort",
    "verbosity", "seperateParametersEnabled", "seperateParametersByModel", "seperateParameters", "additionalParams",
    "applyAdditionalParamsToAll", "systemContentReplacement", "systemRoleReplacement",
];

const PARAMETERS: [&str; 5] = ["temperature", "top_p", "repetition_penalty", "top_k", "top_a"];

pub struct Projected {
    pub descriptor: ModelDescriptor,
    /// `targ.aiModel`, the `modelId` of `applyParameters`.
    pub ai_model: Text,
    pub settings: KoboldSettings,
    /// `targ.maxTokens`: `db.maxResponse`.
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

    /// The builder inputs with `prompt`, the rendered chat template.
    pub fn inputs<'a>(&'a self, prompt: &'a Text) -> KoboldInputs<'a> {
        KoboldInputs { ai_model: &self.ai_model, prompt, max_tokens: self.max_tokens, sampling: &self.sampling, settings: &self.settings }
    }

    pub fn system_replacement(&self) -> SystemReplacement<'_> {
        SystemReplacement { content: self.system_content.as_ref(), role: self.system_role }
    }
}

impl std::fmt::Debug for Projected {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Projected")
            .field("descriptor", &self.descriptor)
            .field("ai_model", &self.ai_model)
            .field("max_context", &self.settings.max_context)
            .field("additional_params", &format_args!("{} entries", self.settings.additional_params.len()))
            .field("max_tokens", &self.max_tokens)
            .finish_non_exhaustive()
    }
}

/// Projects the stored settings onto a main-model Kobold request. Any model but the stock `kobold` declines as `model`.
pub fn project(source: &dyn Source, budget: &Budget) -> Result<Projected, BuildError> {
    project_in_mode(source, &Text::from_str("model", budget)?, budget)
}

/// Select the same separate parameters at projection as at request time.
pub fn project_in_mode(source: &dyn Source, mode: &Text, budget: &Budget) -> Result<Projected, BuildError> {
    let reader = Reader { source, budget };
    let ai_model = reader.text("aiModel")?;
    if !ai_model.equals_ascii(b"kobold") { return Err(BuildError::Unsupported("model")); }
    let descriptor = catalog::describe(&ai_model, source, budget)?;
    if descriptor.format != LlmFormat::Kobold { return Err(BuildError::Unsupported("format")); }

    let sampling = reader.sampling_settings()?;
    // `applyParameters` throws for a missing model-specific set before any request is made.
    let names = PARAMETERS.iter().map(|name| Text::from_str(name, budget)).collect::<Result<Vec<_>, _>>()?;
    params::apply_parameters(&names, &sampling, mode, &ai_model, budget)?;

    let settings = KoboldSettings {
        kobold_url: reader.text("koboldURL")?,
        max_context: reader.number("maxContext", f64::NAN)?,
        additional_params: params::additional_parameters(&ai_model, &reader.pair_list("additionalParams")?,
            reader.flag("applyAdditionalParamsToAll"), None, budget)?,
    };
    Ok(Projected {
        descriptor,
        settings,
        max_tokens: reader.number("maxResponse", 500.0)?,
        sampling,
        system_content: reader.optional_text("systemContentReplacement")?.filter(|text| text.len_units() != 0),
        system_role: reader.role("systemRoleReplacement")?,
        ai_model,
    })
}
