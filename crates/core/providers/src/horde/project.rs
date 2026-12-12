//! Stored settings for a dynamic Horde text model.

use super::{HordeInputs, HordeSettings};
use crate::catalog::{self, Source};
use crate::common::{params, reformat::SystemReplacement, BuildError};
use crate::stored::{self, Reader};
use risunest_ir::{chat::Role, provider::{LlmFormat, ModelDescriptor}, Budget, Error, Text};

pub const FIELDS: &[&str] = &[
    "aiModel", "hordeConfig", "maxContext", "maxResponse", "temperature", "top_k", "top_p", "additionalParams",
    "applyAdditionalParamsToAll", "systemContentReplacement", "systemRoleReplacement",
];

pub struct Projected {
    pub descriptor: ModelDescriptor,
    pub settings: HordeSettings,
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

    pub fn inputs<'a>(&'a self, prompt: &'a Text) -> HordeInputs<'a> {
        HordeInputs { ai_model: &self.descriptor.id, prompt, settings: &self.settings }
    }

    pub fn system_replacement(&self) -> SystemReplacement<'_> {
        SystemReplacement { content: self.system_content.as_ref(), role: self.system_role }
    }
}

pub fn project(source: &dyn Source, budget: &Budget) -> Result<Projected, BuildError> {
    let reader = Reader { source, budget };
    let ai_model = reader.text("aiModel")?;
    let descriptor = catalog::describe(&ai_model, source, budget)?;
    if descriptor.format != LlmFormat::Horde { return Err(BuildError::Unsupported("model")); }
    let key = stored::named(reader.get("hordeConfig"), "apiKey");
    // requestHorde reads the database values directly, including on a submodel call.
    let settings = HordeSettings {
        api_key: match stored::text(key, budget)? { Some(key) => key, None => Text::from_str("", budget)? },
        max_context: reader.number("maxContext", f64::NAN)?,
        max_response: reader.number("maxResponse", 500.0)?,
        temperature: reader.number("temperature", f64::NAN)?,
        top_k: reader.number("top_k", f64::NAN)?,
        top_p: reader.number("top_p", f64::NAN)?,
        additional_params: params::additional_parameters(&ai_model, &reader.pair_list("additionalParams")?,
            reader.flag("applyAdditionalParamsToAll"), None, budget)?,
    };
    Ok(Projected {
        descriptor, settings,
        system_content: reader.optional_text("systemContentReplacement")?.filter(|text| text.len_units() != 0),
        system_role: reader.role("systemRoleReplacement")?,
    })
}
