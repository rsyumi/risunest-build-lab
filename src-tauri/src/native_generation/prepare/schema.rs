//! The JSON schema of the request.

use super::*;
use crate::native_generation::inputs::budget_error;
use risunest_ir::provider::LlmFlag;

/// Share the prompt's live CBS context across summaries, the main request and outer retries.
pub(in crate::native_generation) struct RequestSchema {
    text: Option<SharedText>,
    schema: Option<Text>,
    extract: Option<Text>,
}

impl std::fmt::Debug for RequestSchema {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("RequestSchema").finish_non_exhaustive()
    }
}

impl RequestSchema {
    pub(in crate::native_generation) fn capture(settings: &Settings<'_>, text: &SharedText, budget: &Budget) -> Result<Option<Self>, StageError> {
        if !settings.truthy("jsonSchemaEnabled", budget)? {
            // Stop strings read the same context.
            if !settings.truthy("localStopStrings", budget)? { return Ok(None); }
            return Ok(Some(Self { text: Some(text.clone()), schema: None, extract: None }));
        }
        Ok(Some(Self {
            text: Some(text.clone()),
            schema: settings.text("jsonSchema", budget)?,
            extract: settings.text("extractJson", budget)?.filter(|key| key.len_units() != 0),
        }))
    }

    // Summaries have finished and the main stop strings are already rendered. Only a later provider attempt
    // can still use this processor. Keep its exact view and draws without holding a database reader over HTTP.
    pub(super) fn for_turn(mut self, snapshot: &PreparationSnapshot, targets: &[SendTarget<'_>], budget: &Budget) -> Result<Self, PreparationError> {
        if snapshot.record_units.is_none() || snapshot.history.lua_history.is_none() { return Ok(self); }
        let extracts = targets.iter().any(|target| match target.profile.transport(&snapshot.root) {
            Profile::OpenAiCompatible | Profile::Gemini => true,
            Profile::Anthropic => !target.streaming,
            _ => false,
        });
        let dynamic = |input: Option<&Text>| -> Result<bool, PreparationError> {
            let Some(input) = input else { return Ok(false) };
            budget.work(input.len_units()).map_err(budget_error)?;
            Ok(input.as_unicode().is_none_or(has_message_cbs))
        };
        let interface = self.schema.as_ref().filter(|input| risunest_prompt::templates::json_schema::is_interface(input));
        if extracts && (dynamic(self.extract.as_ref())? || dynamic(interface)? && sends_interface(snapshot, targets, budget)?) {
            snapshot.history.detach(budget).map_err(|error| preparation_error(error, &TokenizerFailure::default()))?;
        } else {
            self.text = None;
        }
        Ok(self)
    }

    pub(in crate::native_generation) fn uses_variables(&self, send_schema: bool, preview: bool) -> bool {
        (!preview && self.extract.is_some())
            || (send_schema && self.schema.as_ref().is_some_and(risunest_prompt::templates::json_schema::is_interface))
    }

    // Apply only committed changes. The same CBS processor retains earlier draws and preview-local writes.
    pub(in crate::native_generation) fn refresh_variables(&mut self, previous: &Value, current: &Value, budget: &Budget) -> Result<(), StageError> {
        let Some(text) = &mut self.text else { return Ok(()) };
        let mut apply = |key: &str, value: &Value| -> Result<(), StageError> {
            let Some(name) = key.strip_prefix('$') else { return Ok(()) };
            let name = Text::from_str(name, budget)?;
            let value = match value {
                Value::Array(_) | Value::Object(_) => Ir::Text(Text::from_str("", budget)?),
                _ => stored_scalar(value, budget)?,
            };
            text.apply(&Effect::ChatVariable { name, value }, budget)
        };
        for (key, value) in current.as_object().into_iter().flatten() {
            budget.work(key.len().saturating_add(1))?;
            if previous.get(key) != Some(value) { apply(key, value)?; }
        }
        for key in previous.as_object().into_iter().flat_map(|state| state.keys()) {
            budget.work(key.len().saturating_add(1))?;
            if current.get(key).is_none() { apply(key, &Value::Null)?; }
        }
        Ok(())
    }

    pub(in crate::native_generation) fn render(&mut self, input: &Text, budget: &Budget) -> Result<Text, StageError> {
        let text = self.text.as_mut().ok_or_else(|| StageError::Invalid("localStopStrings".into()))?;
        Ok(text.process(input, &risunest_ir::stage::TextContext::default(), budget)?.text)
    }

    pub(in crate::native_generation) fn resolve(&mut self, send_schema: bool, preview: bool, budget: &Budget)
        -> Result<(Option<Ir>, Option<Text>), StageError> {
        let context = risunest_ir::stage::TextContext::default();
        let mut render = |input: &Text| match &mut self.text {
            Some(text) => text.process(input, &context, budget).map(|output| output.text),
            None => Ok(input.copy(budget)?),
        };
        let schema = if send_schema {
            self.schema.as_ref().map(|input| risunest_prompt::templates::json_schema::convert_interface_to_schema(
                input, budget, &mut render)).transpose()?
        } else { None };
        let extract = if preview { None } else { self.extract.as_ref().map(render).transpose()? };
        Ok((schema, extract))
    }
}

// Match OpenAiConfig::sends_schema without building a provider request or evaluating its hooks early.
fn sends_interface(snapshot: &PreparationSnapshot, targets: &[SendTarget<'_>], budget: &Budget) -> Result<bool, PreparationError> {
    let compatible = targets.iter().filter(|target| target.profile.transport(&snapshot.root) == Profile::OpenAiCompatible);
    if targets.iter().any(|target| target.profile == Profile::Gemini) || compatible.clone().any(|target| target.uses_responses(snapshot)) {
        return Ok(true);
    }
    let Some(first) = compatible.clone().next() else { return Ok(false) };
    let model = compatible.clone().find(|target| target.id.starts_with("xcustom:::")).unwrap_or(first);
    let fields = profile::request_fields(snapshot, model.id, &["enableCustomFlags", "customFlags"]);
    let records = profile::ProviderRecords::capture(snapshot, &fields, budget)?;
    let settings = records.settings(budget)?;
    let source = profile::ProviderSource::new(&settings, &fields, budget).map_err(budget_error)?.with_models(snapshot.host.as_ref());
    for target in compatible {
        let id = Text::from_str(target.id, budget).map_err(budget_error)?;
        if !risunest_providers::catalog::model_flags(&id, &source).contains(&LlmFlag::NoStructuredOutput) { return Ok(true); }
    }
    Ok(false)
}
