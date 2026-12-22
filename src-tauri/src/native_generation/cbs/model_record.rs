//! The model record CBS reads.

use super::*;

/// `getModelInfo(db.aiModel)` for the models whose record the route builds, from the stored `aiModel`.
pub(super) fn send_model_info(settings: &Settings<'_>, model_value: Option<&Value>, host: Option<&HostCapture>, budget: &Budget)
    -> Result<Option<Value>, StageError> {
    Ok(match model_value {
        Some(Value::Text(id)) if id.as_unicode().is_some_and(|id| id.starts_with("pluginmodel:::")) =>
            host.and_then(HostCapture::provider).and_then(|provider| provider.model_for(id.as_unicode()?))
                .map(|model| super::prepare::ir_value(model, 0, budget)).transpose()?,
        Some(Value::Text(id)) if id.equals_ascii(b"custom") || id.equals_ascii(b"reverse_proxy") || id.equals_ascii(b"openrouter") || id.equals_ascii(b"nanogpt")
            || ((id.equals_ascii(b"ollama-hosted") || id.equals_ascii(b"ollama-cloud")) && settings.truthy("enableCustomFlags", budget)?)
            || id.as_unicode().is_some_and(|id| id.starts_with("xcustom:::") || risunest_providers::catalog::is_direct_anthropic(id)
                || risunest_providers::catalog::is_bedrock_claude(id)
                || risunest_providers::catalog::is_direct_openai_chat(id)
                || risunest_providers::catalog::is_direct_openai_responses(id)
                || risunest_providers::catalog::is_direct_deepseek(id)
                || risunest_providers::catalog::is_direct_deepinfra(id)
                || risunest_providers::catalog::is_direct_gemini(id)
                || risunest_providers::catalog::is_direct_mistral(id)
                || risunest_providers::catalog::is_horde(id)
                || risunest_providers::catalog::is_text_template(id)
                || risunest_providers::catalog::is_direct_novelai(id)
                || risunest_providers::catalog::is_direct_novellist(id)
                || risunest_providers::catalog::is_direct_legacy_instruct(id)
                || risunest_providers::catalog::is_echo(id)
                || risunest_providers::catalog::is_direct_cohere(id)) => {
            let source = super::profile::ProviderSource::new(settings, &["enableCustomFlags", "customFlags", "customModels"], budget)?;
            use risunest_providers::openai_compatible::BuildError;
            Some(risunest_providers::catalog::model_record(id, &source, budget).map_err(|error| match error {
                BuildError::Budget(error) => StageError::from(error),
                _ => StageError::Unsupported(std::borrow::Cow::Borrowed("model")),
            })?)
        }
        Some(Value::Text(id)) if id.equals_ascii(b"ollama-hosted") && !settings.truthy("enableCustomFlags", budget)? =>
            Some(parse_json(OLLAMA_HOSTED, budget)?),
        Some(Value::Text(id)) if id.equals_ascii(b"ollama-cloud") && !settings.truthy("enableCustomFlags", budget)? =>
            Some(parse_json(OLLAMA_CLOUD, budget)?),
        _ => None,
    })
}
