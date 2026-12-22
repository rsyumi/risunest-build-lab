//! Stored settings for AI Studio, Vertex AI, the Gemini-compatible Custom API or a custom model in either format.

use super::{request::RequestInputs, settings::Settings, BuildError};
use crate::catalog::{self, Source};
use crate::common::attempts::{AttemptRule, DEFAULT_REQUEST_RETRYS};
use crate::common::reformat::SystemReplacement;
use crate::common::settings::SamplingSettings;
use crate::common::{js, params};
use crate::stored::{self, Reader};
use risunest_ir::chat::Role;
use risunest_ir::provider::{LlmFlag, LlmFormat, ModelDescriptor};
use risunest_ir::{Budget, Error, Text};

pub const FIELDS: &[&str] = &[
    "aiModel", "enableCustomFlags", "customFlags", "google", "maxResponse", "temperature", "top_k", "top_p",
    "frequencyPenalty", "PresensePenalty", "thinkingTokens", "reasoningEffort", "seperateParametersEnabled",
    "seperateParametersByModel", "seperateParameters", "gptVisionQuality", "saveSignatures", "jsonSchemaEnabled",
    "antiServerOverloads", "simplifiedToolUse", "streamGeminiThoughts", "additionalParams", "applyAdditionalParamsToAll",
    "requestRetrys", "systemContentReplacement", "systemRoleReplacement", "outputImageModal",
    "vertexRegion", "vertexClientEmail", "vertexPrivateKey",
    "customAPIFormat", "customProxyRequestModel", "reverseProxyOobaMode", "proxyKey", "forceReplaceUrl",
];

/// Only a stock Vertex model can request a service-account token.
pub struct VertexCredentials {
    pub client_email: Text,
    pub private_key: Text,
}

pub struct Projected {
    pub descriptor: ModelDescriptor,
    pub attempts: AttemptRule,
    pub settings: Settings,
    /// The account of a stock Vertex model. A custom one sends its own key as the bearer.
    pub vertex: Option<VertexCredentials>,
    /// `getGenerationModelString()`: the model ID, or `custom-` and the requested model for the Custom API.
    pub label: Text,
    /// `arg.key` and `arg.customURL` of the Custom API.
    key: Option<Text>,
    custom_url: Option<Text>,
    max_tokens: f64,
    image_response: bool,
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

    pub fn image_output(&self) -> bool {
        self.image_response || self.descriptor.flags.contains(&LlmFlag::HasImageOutput)
    }

    /// Whether the request asks for media, which never streams.
    pub fn media_output(&self) -> bool { self.image_output() || self.descriptor.flags.contains(&LlmFlag::HasAudioOutput) }

    pub fn is_vertex(&self) -> bool { self.descriptor.format == LlmFormat::VertexAIGemini }

    pub fn inputs(&self) -> RequestInputs<'_> {
        RequestInputs {
            key: self.key.as_ref(), custom_url: self.custom_url.as_ref(), max_tokens: self.max_tokens, image_response: self.image_response,
            bearer: if self.is_vertex() && self.vertex.is_none() { self.key.as_ref() } else { None }, sampling: &self.sampling, settings: &self.settings,
        }
    }

    /// The key the request URL carries. Vertex uses a bearer instead.
    pub fn wire_key(&self) -> &Text {
        self.key.as_ref().filter(|key| key.len_units() != 0).unwrap_or(&self.settings.access_token)
    }

    pub fn system_replacement(&self) -> SystemReplacement<'_> {
        SystemReplacement { content: self.system_content.as_ref(), role: self.system_role }
    }
}

// With no offered tools, the request starts with tools undefined. Apply only edits to that field, in order.
fn declares_functions(params: &[(Text, Text)], budget: &Budget) -> Result<bool, BuildError> {
    let mut body = js::new_object();
    let mut headers = js::new_object();
    for pair in params {
        if pair.0.equals_ascii(b"tools") || js::starts_with(&pair.0, "tools.") {
            params::apply_additional_parameters(&mut body, &mut headers, std::slice::from_ref(pair), budget)?;
        }
    }
    let declares = |tool: &js::J| ["functionDeclarations", "function_declarations"].iter().any(|key| {
        matches!(js::get(tool, key), Some(js::J::Arr(items)) if !items.is_empty())
    });
    Ok(match js::get(&body, "tools") {
        Some(js::J::Arr(tools)) => tools.iter().any(declares),
        Some(tool) => declares(tool),
        None => false,
    })
}

pub fn project(source: &dyn Source, budget: &Budget) -> Result<Projected, BuildError> {
    let reader = Reader { source, budget };
    let model = reader.text("aiModel")?;
    let reverse = model.equals_ascii(b"reverse_proxy");
    let custom = catalog::custom_model(&model, source).is_some();
    let anti_server_overloads = reader.flag("antiServerOverloads");
    let empty = || Text::from_str("", budget);
    let google = reader.get("google");
    let mut descriptor = catalog::describe(&model, source, budget)?;
    // `requestChatDataMain` takes the Custom API's format, model, URL and key from the stored settings.
    let (key, custom_url, label) = if reverse {
        // Profile selection sends only this format here.
        descriptor.format = catalog::format_of(reader.number("customAPIFormat", f64::NAN)?)
            .filter(|format| *format == LlmFormat::GoogleCloud).ok_or(BuildError::Unsupported("model"))?;
        let internal_id = reader.text("customProxyRequestModel")?;
        let prefix = js::text("custom-", budget)?;
        let label = if reader.flag("reverseProxyOobaMode") { js::concat(&prefix, &js::text("ooba", budget)?, budget)? }
            else { js::concat(&prefix, &internal_id, budget)? };
        descriptor.internal_id = Some(internal_id);
        let key = if reader.flag("proxyKey") { Some(reader.text("proxyKey")?) } else { None };
        let custom_url = if reader.flag("forceReplaceUrl") { Some(reader.text("forceReplaceUrl")?) } else { None };
        (key, custom_url, label)
    } else if custom {
        if !matches!(descriptor.format, LlmFormat::GoogleCloud | LlmFormat::VertexAIGemini) { return Err(BuildError::Unsupported("model")); }
        // A template literal spells out an absent model ID.
        if descriptor.internal_id.is_none() { descriptor.internal_id = Some(js::text("undefined", budget)?); }
        let target = reader.target(&model)?;
        (target.key, target.custom_url, model.copy(budget)?)
    } else {
        if !matches!(descriptor.format, LlmFormat::GoogleCloud | LlmFormat::VertexAIGemini) { return Err(BuildError::Unsupported("model")); }
        (None, None, model.copy(budget)?)
    };
    let image_response = reader.flag("outputImageModal");
    let (access_token, project_id, vertex_region, vertex) = if descriptor.format == LlmFormat::VertexAIGemini {
        let project_id = stored::text(stored::named(google, "projectId"), budget)?.unwrap_or(empty()?);
        let region = reader.optional_text("vertexRegion")?.unwrap_or(js::text("global", budget)?);
        let credentials = if custom { None } else {
            Some(VertexCredentials { client_email: reader.text("vertexClientEmail")?, private_key: reader.text("vertexPrivateKey")? })
        };
        (empty()?, project_id, region, credentials)
    } else {
        let key = if custom { empty()? } else { stored::text(stored::named(google, "accessToken"), budget)?.unwrap_or(empty()?) };
        (key, empty()?, empty()?, None)
    };
    let projected = Projected {
        vertex,
        descriptor,
        attempts: AttemptRule {
            request_retrys: reader.number("requestRetrys", DEFAULT_REQUEST_RETRYS)?,
            half_on_overload: anti_server_overloads,
        },
        settings: Settings {
            access_token,
            project_id,
            vertex_region,
            vision_high: reader.text("gptVisionQuality")?.equals_ascii(b"high"),
            save_signatures: reader.flag("saveSignatures"),
            json_schema_enabled: reader.flag("jsonSchemaEnabled"),
            anti_server_overloads,
            simplified_tool_use: reader.flag("simplifiedToolUse"),
            stream_gemini_thoughts: reader.flag("streamGeminiThoughts"),
            additional_params: reader.additional_parameters(&model)?,
        },
        label,
        key,
        custom_url,
        max_tokens: reader.number("maxResponse", 500.0)?,
        image_response,
        sampling: reader.sampling_settings()?,
        system_content: reader.optional_text("systemContentReplacement")?,
        system_role: reader.role("systemRoleReplacement")?,
    };
    if !reverse && !custom && declares_functions(&projected.settings.additional_params, budget)? {
        return Err(BuildError::Unsupported("tools"));
    }
    Ok(projected)
}
