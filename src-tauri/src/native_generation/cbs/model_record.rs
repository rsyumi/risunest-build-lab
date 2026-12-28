//! The model record CBS reads.

use super::*;

/// `getModelInfo(db.aiModel)` from the stored `aiModel`.
pub(crate) fn send_model_info(settings: &Settings<'_>, model_value: Option<&Value>, provider: Option<&PluginProvider>,
    host: Option<&HostCapture>, budget: &Budget) -> Result<Option<Value>, StageError> {
    let Some(Value::Text(id)) = model_value else { return Ok(None) };
    if let Some(model) = id.as_unicode().and_then(|id| provider?.model_for(id)) {
        return super::prepare::ir_value(model, 0, budget).map(Some).map_err(StageError::from);
    }
    if !settings.truthy("enableCustomFlags", budget)? {
        if id.equals_ascii(b"ollama-hosted") { return Ok(Some(parse_json(OLLAMA_HOSTED, budget)?)); }
        if id.equals_ascii(b"ollama-cloud") { return Ok(Some(parse_json(OLLAMA_CLOUD, budget)?)); }
    }
    let source = super::profile::ProviderSource::new(settings, &["enableCustomFlags", "customFlags", "customModels"], budget)?
        .with_models(host);
    Ok(Some(risunest_providers::catalog::model_record(id, &source, budget)?))
}
