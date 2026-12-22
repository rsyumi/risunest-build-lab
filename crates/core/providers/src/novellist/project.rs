//! Stored settings for ordinary NovelList sends.

use super::{BuildError, NovelListInputs, NovelListSettings};
use crate::catalog::{self, Source};
use crate::common::params;
use crate::common::reformat::SystemReplacement;
use crate::stored::{self, Reader};
use risunest_ir::chat::Role;
use risunest_ir::provider::ModelDescriptor;
use risunest_ir::{Budget, Error, Text, Value};

pub const FIELDS: &[&str] = &[
    "aiModel", "enableCustomFlags", "customFlags", "novellistAPI", "ainconfig", "maxResponse", "temperature",
    "additionalParams", "applyAdditionalParamsToAll", "systemContentReplacement", "systemRoleReplacement",
];

pub struct Projected {
    pub descriptor: ModelDescriptor,
    pub ai_model: Text,
    pub settings: NovelListSettings,
    pub label: Text,
    stored_key: bool,
    max_tokens: f64,
    temperature: f64,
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

    pub fn inputs<'a>(&'a self, char_name: &'a Text, user_name: &'a Text) -> NovelListInputs<'a> {
        NovelListInputs {
            ai_model: &self.ai_model, custom_url: None, max_tokens: self.max_tokens, temperature: self.temperature,
            char_name, user_name, continued: false, settings: &self.settings,
        }
    }

    pub fn system_replacement(&self) -> SystemReplacement<'_> {
        SystemReplacement { content: self.system_content.as_ref(), role: self.system_role }
    }

    pub fn credential(&self) -> Option<&Text> { self.stored_key.then_some(&self.settings.api_key) }
}

impl std::fmt::Debug for Projected {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Projected").field("descriptor", &self.descriptor)
            .field("settings", &self.settings).field("max_tokens", &self.max_tokens).finish_non_exhaustive()
    }
}

pub fn project(source: &dyn Source, budget: &Budget) -> Result<Projected, BuildError> {
    let reader = Reader { source, budget };
    let ai_model = reader.text("aiModel")?;
    if !ai_model.as_unicode().is_some_and(catalog::is_direct_novellist) { return Err(BuildError::Unsupported("model")); }
    let descriptor = catalog::describe(&ai_model, source, budget)?;
    // The bearer header interpolates an absent key, but that placeholder is not a credential.
    let key = reader.get("novellistAPI");
    let (api_key, stored_key) = match stored::text(key, budget)? {
        Some(text) => (text, true),
        None => (Text::from_str(if matches!(key, Some(Value::Null)) { "null" } else { "undefined" }, budget)?, false),
    };
    let mut ainconfig = stored::copy(reader.get("ainconfig").unwrap_or(&Value::Undefined), 0, budget)?;
    if let Value::Object(fields) = &mut ainconfig {
        for (name, value) in fields.as_mut_slice() {
            if (name.equals_ascii(b"badwords") || name.equals_ascii(b"stoptokens")) && !matches!(value, Value::Text(_)) {
                if let Some(text) = value.stored_text(budget)? { *value = Value::Text(text); }
            }
        }
    }
    let additional_params = params::additional_parameters(
        &ai_model, &reader.pair_list("additionalParams")?, reader.flag("applyAdditionalParamsToAll"), None, budget,
    )?;
    Ok(Projected {
        descriptor,
        settings: NovelListSettings { api_key, ainconfig, additional_params },
        label: ai_model.copy(budget)?,
        stored_key,
        max_tokens: reader.number("maxResponse", 500.0)?,
        temperature: reader.number("temperature", f64::NAN)? / 100.0,
        system_content: reader.optional_text("systemContentReplacement")?.filter(|text| text.len_units() != 0),
        system_role: reader.role("systemRoleReplacement")?,
        ai_model,
    })
}
