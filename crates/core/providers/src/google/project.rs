//! Stored database values for a direct Google AI Studio text request.

use super::{request::{raw_key, RequestInputs}, settings::Settings, BuildError};
use crate::catalog::{self, Source};
use crate::common::attempts::{AttemptRule, DEFAULT_REQUEST_RETRYS};
use crate::common::reformat::SystemReplacement;
use crate::common::settings::SamplingSettings;
use crate::stored::{self, Reader};
use risunest_ir::chat::Role;
use risunest_ir::provider::ModelDescriptor;
use risunest_ir::{Budget, Error, Text};

pub const FIELDS: &[&str] = &[
    "aiModel", "enableCustomFlags", "customFlags", "google", "maxResponse", "temperature", "top_k", "top_p",
    "frequencyPenalty", "PresensePenalty", "thinkingTokens", "reasoningEffort", "seperateParametersEnabled",
    "seperateParametersByModel", "seperateParameters", "gptVisionQuality", "saveSignatures", "jsonSchemaEnabled",
    "antiServerOverloads", "simplifiedToolUse", "streamGeminiThoughts", "additionalParams", "applyAdditionalParamsToAll",
    "requestRetrys", "systemContentReplacement", "systemRoleReplacement", "outputImageModal",
];

pub struct Projected {
    pub descriptor: ModelDescriptor,
    pub attempts: AttemptRule,
    pub settings: Settings,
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

    pub fn inputs(&self) -> RequestInputs<'_> {
        RequestInputs {
            key: None, custom_url: None, max_tokens: self.max_tokens, image_response: false, bearer: None,
            sampling: &self.sampling, settings: &self.settings,
        }
    }

    pub fn system_replacement(&self) -> SystemReplacement<'_> {
        SystemReplacement { content: self.system_content.as_ref(), role: self.system_role }
    }
}

pub fn project(source: &dyn Source, budget: &Budget) -> Result<Projected, BuildError> {
    let reader = Reader { source, budget };
    let model = reader.text("aiModel")?;
    if !model.as_unicode().is_some_and(catalog::is_direct_gemini) { return Err(BuildError::Unsupported("model")); }
    if reader.flag("outputImageModal") { return Err(BuildError::Unsupported("outputImageModal")); }
    if reader.flag("jsonSchemaEnabled") { return Err(BuildError::Unsupported("jsonSchema")); }
    let anti_server_overloads = reader.flag("antiServerOverloads");
    let empty = || Text::from_str("", budget);
    let google = reader.get("google");
    let access_token = match stored::text(stored::named(google, "accessToken"), budget)? {
        Some(token) => token,
        None => empty()?,
    };
    raw_key(&access_token)?;
    // Direct AI Studio always uses the fixed Gemini URL. Additional parameters can replace the body or set headers.
    if reader.flag("applyAdditionalParamsToAll")
        && reader.pair_list("additionalParams")?.iter().any(|(key, value)| key.len_units() != 0 && value.len_units() != 0) {
        return Err(BuildError::Unsupported("additionalParams"));
    }
    Ok(Projected {
        descriptor: catalog::describe(&model, source, budget)?,
        attempts: AttemptRule {
            request_retrys: reader.number("requestRetrys", DEFAULT_REQUEST_RETRYS)?,
            half_on_overload: anti_server_overloads,
        },
        settings: Settings {
            access_token,
            project_id: empty()?,
            vertex_region: empty()?,
            vision_high: reader.text("gptVisionQuality")?.equals_ascii(b"high"),
            save_signatures: reader.flag("saveSignatures"),
            json_schema_enabled: false,
            anti_server_overloads,
            simplified_tool_use: reader.flag("simplifiedToolUse"),
            stream_gemini_thoughts: reader.flag("streamGeminiThoughts"),
            additional_params: Vec::new(),
        },
        max_tokens: reader.number("maxResponse", 500.0)?,
        sampling: reader.sampling_settings()?,
        system_content: reader.optional_text("systemContentReplacement")?,
        system_role: reader.role("systemRoleReplacement")?,
    })
}
