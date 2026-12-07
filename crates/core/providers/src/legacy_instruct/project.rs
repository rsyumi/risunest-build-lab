//! Stored database values for a legacy instruct request of the stock `instructgpt35` model.

use super::{BuildError, LegacyInstructInputs};
use crate::catalog::{self, Source};
use crate::common::params;
use crate::common::reformat::SystemReplacement;
use crate::stored::Reader;
use risunest_ir::chat::Role;
use risunest_ir::provider::ModelDescriptor;
use risunest_ir::{Budget, Error, Text};

/// The database fields [`project`] and [`catalog::describe`] read, by their TS names.
pub const FIELDS: &[&str] = &[
    "aiModel", "enableCustomFlags", "customFlags", "openAIKey", "maxResponse", "temperature", "frequencyPenalty", "PresensePenalty",
    "additionalParams", "applyAdditionalParamsToAll", "systemContentReplacement", "systemRoleReplacement",
];

pub struct Projected {
    pub descriptor: ModelDescriptor,
    /// `getGenerationModelString(aiModel)`, the model name a generation records.
    pub label: Text,
    openai_key: Text,
    max_tokens: f64,
    temperature: f64,
    presence_penalty: f64,
    frequency_penalty: f64,
    additional_params: Vec<(Text, Text)>,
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

    pub fn inputs(&self) -> LegacyInstructInputs<'_> {
        LegacyInstructInputs {
            key: None, openai_key: &self.openai_key, custom_url: None, max_tokens: self.max_tokens, temperature: self.temperature,
            presence_penalty: self.presence_penalty, frequency_penalty: self.frequency_penalty, additional_params: &self.additional_params,
        }
    }

    pub fn system_replacement(&self) -> SystemReplacement<'_> {
        SystemReplacement { content: self.system_content.as_ref(), role: self.system_role }
    }

    /// The stored credential the `Authorization` header carries, if any.
    pub fn credential(&self) -> Option<&Text> { Some(&self.openai_key).filter(|key| key.len_units() != 0) }
}

impl std::fmt::Debug for Projected {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Projected")
            .field("descriptor", &self.descriptor)
            .field("label", &self.label)
            .field("openai_key", &"<redacted>")
            .field("max_tokens", &self.max_tokens)
            .field("additional_params", &self.additional_params.len())
            .finish_non_exhaustive()
    }
}

/// Projects the stored settings onto a main-model legacy instruct request. Any model but `instructgpt35` declines as
/// `model`: `reverse_proxy`, custom models and NanoGPT reach this request only through settings the native route does
/// not read.
pub fn project(source: &dyn Source, budget: &Budget) -> Result<Projected, BuildError> {
    let reader = Reader { source, budget };
    let ai_model = reader.text("aiModel")?;
    if !ai_model.as_unicode().is_some_and(catalog::is_direct_legacy_instruct) { return Err(BuildError::Unsupported("model")); }
    let descriptor = catalog::describe(&ai_model, source, budget)?;
    let additional_params = params::additional_parameters(
        &ai_model, &reader.pair_list("additionalParams")?, reader.flag("applyAdditionalParamsToAll"), None, budget,
    )?;
    Ok(Projected {
        descriptor,
        label: ai_model.copy(budget)?,
        openai_key: reader.text("openAIKey")?,
        max_tokens: reader.number("maxResponse", 500.0)?,
        temperature: reader.number("temperature", f64::NAN)? / 100.0,
        presence_penalty: reader.number("PresensePenalty", f64::NAN)? / 100.0,
        frequency_penalty: reader.number("frequencyPenalty", f64::NAN)? / 100.0,
        additional_params,
        system_content: reader.optional_text("systemContentReplacement")?.filter(|text| text.len_units() != 0),
        system_role: reader.role("systemRoleReplacement")?,
    })
}
