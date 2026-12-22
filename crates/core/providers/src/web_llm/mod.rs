//! `LLMFormat.WebLLM` (`requestWebLLM`, `src/ts/process/request/request.ts`): a Hugging Face model that runs in the page.
//! The page receives the rendered chat template and these generation settings; nothing is sent to a provider.

use crate::catalog::{self, Source};
use crate::common::js::{self, J};
use crate::common::jsprop::stringify;
use crate::common::params;
use crate::common::reformat::SystemReplacement;
use crate::common::BuildError;
use crate::stored::{self, Reader};
use crate::text_completion::field;
use risunest_ir::chat::Role;
use risunest_ir::provider::{LlmFlag, LlmFormat};
use risunest_ir::{Budget, Text, Value};

#[cfg(test)]
mod replay;

/// What the preview mode returns instead of a request.
pub const PREVIEW_RESULT: &str = "{\"error\":\"Preview body is not supported for WebLLM\"}";

/// The database fields [`project`] and [`catalog::describe`] read, by their TS names.
pub const FIELDS: &[&str] = &["aiModel", "enableCustomFlags", "customFlags", "maxResponse", "temperature", "ooba", "additionalParams",
    "applyAdditionalParamsToAll", "systemContentReplacement", "systemRoleReplacement"];

pub struct Projected {
    /// `targ.aiModel`, the response model label.
    pub ai_model: Text,
    /// The repository `runTransformers` loads: `aiModel.split(':::')[1]`.
    pub repository: Text,
    pub flags: Vec<LlmFlag>,
    /// `targ.maxTokens`: `db.maxResponse`.
    max_tokens: f64,
    /// `targ.temperature`: `db.temperature / 100`.
    temperature: f64,
    /// `db.ooba`.
    ooba: Value,
    additional_params: Vec<(Text, Text)>,
    system_content: Option<Text>,
    system_role: Option<Role>,
}

impl Projected {
    pub fn system_replacement(&self) -> SystemReplacement<'_> {
        SystemReplacement { content: self.system_content.as_ref(), role: self.system_role }
    }

    /// The JSON of the settings `requestWebLLM` hands the text generation pipeline, with a caller's own limits.
    pub fn generation_config(&self, temperature: Option<f64>, max_tokens: Option<f64>, budget: &Budget) -> Result<Text, BuildError> {
        let mut config = js::new_object();
        js::set_str(&mut config, "temperature", J::Num(temperature.unwrap_or(self.temperature)), budget)?;
        js::set_str(&mut config, "max_new_tokens", J::Num(max_tokens.unwrap_or(self.max_tokens)), budget)?;
        for name in ["top_k", "top_p", "repetition_penalty", "typical_p"] {
            js::set_str(&mut config, name, field(&self.ooba, name, budget)?, budget)?;
        }
        params::apply_additional_parameters(&mut config, &mut js::new_object(), &self.additional_params, budget)?;
        Ok(stringify(&config, budget)?)
    }
}

/// Projects the stored settings onto a main-model request of an `hf:::` model. A model of another format declines as
/// `model`.
pub fn project(source: &dyn Source, budget: &Budget) -> Result<Projected, BuildError> {
    let reader = Reader { source, budget };
    let ai_model = reader.text("aiModel")?;
    let descriptor = catalog::describe(&ai_model, source, budget)?;
    if descriptor.format != LlmFormat::WebLLM { return Err(BuildError::Unsupported("model")); }
    let units = js::units(&ai_model);
    let separator = js::utf16(":::");
    let start = js::find_units(&units, &separator, 0).map_or(units.len(), |at| at + separator.len());
    let end = js::find_units(&units, &separator, start).unwrap_or(units.len());
    Ok(Projected {
        repository: js::from_units(&units[start..end], budget)?,
        flags: descriptor.flags,
        max_tokens: reader.number("maxResponse", 500.0)?,
        temperature: reader.number("temperature", f64::NAN)? / 100.0,
        ooba: match reader.get("ooba") { Some(value) => stored::copy(value, 0, budget)?, None => Value::Undefined },
        additional_params: reader.additional_parameters(&ai_model)?,
        system_content: reader.optional_text("systemContentReplacement")?.filter(|text| text.len_units() != 0),
        system_role: reader.role("systemRoleReplacement")?,
        ai_model,
    })
}
