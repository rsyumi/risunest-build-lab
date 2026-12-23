//! Stored database values for a request of the stock `ooba` (`LLMFormat.Ooba`) or `mancer` (`LLMFormat.OobaLegacy`) model
//! or of a custom model in one of those formats.

use super::{LegacyServer, OobaInputs, OobaSettings};
use crate::catalog::Source;
use crate::common::js;
use crate::common::reformat::SystemReplacement;
use crate::common::BuildError;
use crate::stored::{self, Reader};
use risunest_ir::chat::Role;
use risunest_ir::provider::{LlmFormat, ModelDescriptor};
use risunest_ir::{Budget, Error, Text, Value};

/// The database fields [`project`] and [`catalog::describe`] read, by their TS names. `username` is the selected
/// persona's name, which the caller resolves.
pub const FIELDS: &[&str] = &[
    "aiModel", "enableCustomFlags", "customFlags", "textgenWebUIBlockingURL", "textgenWebUIStreamURL", "ooba", "username", "top_p", "PresensePenalty",
    "frequencyPenalty", "maxResponse", "temperature", "reverseProxyOobaArgs", "mancerHeader", "additionalParams",
    "applyAdditionalParamsToAll", "systemContentReplacement", "systemRoleReplacement",
];

pub struct Projected {
    pub descriptor: ModelDescriptor,
    /// `targ.aiModel`.
    pub ai_model: Text,
    /// The settings, with `local_stop_strings` left for the caller to set.
    pub settings: OobaSettings,
    /// `targ.maxTokens`: `db.maxResponse`.
    max_tokens: f64,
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

    /// Whether the model sends `requestOobaLegacy` (`mancer`) rather than `requestOoba`.
    pub fn legacy(&self) -> bool { self.descriptor.format == LlmFormat::OobaLegacy }

    /// The builder inputs with `prompt`, the rendered chat template. A send passes no temperature or penalties, so
    /// `targ.temperature` is `db.temperature / 100` and the penalties fall back to the stored ones.
    pub fn inputs<'a>(&'a self, prompt: &'a Text) -> OobaInputs<'a> {
        OobaInputs {
            ai_model: &self.ai_model, prompt, max_tokens: self.max_tokens, temperature: self.settings.temperature / 100.0,
            presence_penalty: None, frequency_penalty: None, settings: &self.settings,
        }
    }

    pub fn system_replacement(&self) -> SystemReplacement<'_> {
        SystemReplacement { content: self.system_content.as_ref(), role: self.system_role }
    }

    /// The stored credential the `X-API-KEY` header carries, if any.
    pub fn credential(&self) -> Option<&Text> {
        if !self.legacy() { return None; }
        match &self.settings.legacy_server {
            LegacyServer::Stock => Some(&self.settings.mancer_header),
            LegacyServer::WithoutKey => None,
            LegacyServer::Custom { key, .. } => Some(key),
        }
    }
}

impl std::fmt::Debug for Projected {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Projected")
            .field("descriptor", &self.descriptor)
            .field("ai_model", &self.ai_model)
            .field("settings", &self.settings)
            .field("max_tokens", &self.max_tokens)
            .finish_non_exhaustive()
    }
}

/// `` `${value}` `` of a stored name: an absent name is `undefined` and a null one `null`.
fn template_text(value: Option<&Value>, budget: &Budget) -> Result<Text, Error> {
    match stored::text(value, budget)? {
        Some(text) => Ok(text),
        None => js::text(if matches!(value, Some(Value::Null)) { "null" } else { "undefined" }, budget),
    }
}

/// Projects the stored settings onto a main-model request of `ooba`, `mancer` or a custom model in their formats. A model
/// of another format declines as `format`. `getStopStrings` destructures `db.ooba.formating`, which throws when it is nullish.
pub fn project(source: &dyn Source, budget: &Budget) -> Result<Projected, BuildError> {
    let reader = Reader { source, budget };
    let ai_model = reader.text("aiModel")?;
    let (descriptor, custom) = reader.text_model(&ai_model, &[LlmFormat::Ooba, LlmFormat::OobaLegacy])?;
    let is_custom = custom.is_some();
    // The address of a custom model is used only together with its key.
    let legacy_server = match custom {
        None => LegacyServer::Stock,
        Some(target) => match target.url.filter(|url| url.len_units() != 0 && target.key.len_units() != 0) {
            Some(url) => LegacyServer::Custom { url, key: target.key },
            None => LegacyServer::WithoutKey,
        },
    };

    let stored_ooba = reader.get("ooba");
    let formating = stored::named(stored_ooba, "formating");
    if matches!(formating, None | Some(Value::Undefined | Value::Null)) {
        return Err(BuildError::Thrown(js::text("Cannot destructure 'db.ooba.formating' as it is undefined.", budget)?));
    }
    let user_prefix = stored::text(stored::named(formating, "userPrefix"), budget)?;
    let ooba = match stored_ooba { Some(value) => stored::copy(value, 0, budget)?, None => Value::Undefined };
    let ooba_args = match reader.get("reverseProxyOobaArgs") { Some(value) => stored::copy(value, 0, budget)?, None => Value::Undefined };
    let settings = OobaSettings {
        blocking_url: reader.text("textgenWebUIBlockingURL")?,
        stream_url: reader.text("textgenWebUIStreamURL")?,
        ooba,
        user_prefix,
        username: template_text(reader.get("username"), budget)?,
        local_stop_strings: None,
        top_p: reader.number("top_p", 1.0)?,
        presence_penalty: reader.number("PresensePenalty", f64::NAN)?,
        frequency_penalty: reader.number("frequencyPenalty", f64::NAN)?,
        max_response: reader.number("maxResponse", 500.0)?,
        temperature: reader.number("temperature", f64::NAN)?,
        ooba_args,
        mancer_header: if is_custom { js::text("", budget)? } else { reader.text("mancerHeader")? },
        legacy_server,
        additional_params: reader.additional_parameters(&ai_model)?,
    };
    Ok(Projected {
        descriptor,
        settings,
        max_tokens: reader.number("maxResponse", 500.0)?,
        system_content: reader.optional_text("systemContentReplacement")?.filter(|text| text.len_units() != 0),
        system_role: reader.role("systemRoleReplacement")?,
        ai_model,
    })
}
