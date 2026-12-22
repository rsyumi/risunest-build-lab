//! The JSON schema of the request.

use super::*;

/// Share the prompt's live CBS context across summaries, the main request and outer retries.
pub(in crate::native_generation) struct RequestSchema {
    text: SharedText,
    schema: Option<Text>,
    extract: Option<Text>,
    anthropic_extract: bool,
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
            return Ok(Some(Self { text: text.clone(), schema: None, extract: None, anthropic_extract: false }));
        }
        let extract = settings.get("extractJson", budget)?;
        Ok(Some(Self {
            text: text.clone(),
            schema: settings.text("jsonSchema", budget)?,
            extract: extract.unwrap_or(&Ir::Undefined).stored_text(budget)?.filter(|key| key.len_units() != 0),
            anthropic_extract: extract.is_some_and(Ir::truthy),
        }))
    }

    pub(in crate::native_generation) fn uses_variables(&self, send_schema: bool, preview: bool) -> bool {
        (!preview && self.extract.is_some())
            || (send_schema && self.schema.as_ref().is_some_and(risunest_prompt::templates::json_schema::is_interface))
    }

    pub(in crate::native_generation) fn uses_anthropic_variables(&self) -> bool { self.anthropic_extract && self.schema.is_some() }

    // Apply only committed changes. The same CBS processor retains earlier draws and preview-local writes.
    pub(in crate::native_generation) fn refresh_variables(&mut self, previous: &Value, current: &Value, budget: &Budget) -> Result<(), StageError> {
        let mut apply = |key: &str, value: &Value| -> Result<(), StageError> {
            let Some(name) = key.strip_prefix('$') else { return Ok(()) };
            let name = Text::from_str(name, budget)?;
            let value = match value {
                Value::Array(_) | Value::Object(_) => Ir::Text(Text::from_str("", budget)?),
                _ => stored_scalar(value, budget)?,
            };
            self.text.apply(&Effect::ChatVariable { name, value }, budget)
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

    // A fallback may switch providers. Claude tests extractJson but uses jsonSchema as the extraction key.
    pub(in crate::native_generation) fn resolve_anthropic(&mut self, budget: &Budget) -> Result<Option<Text>, StageError> {
        if !self.anthropic_extract { return Ok(None); }
        let Some(input) = &self.schema else { return Ok(None) };
        Ok(Some(self.text.process(input, &risunest_ir::stage::TextContext::default(), budget)?.text))
    }

    pub(in crate::native_generation) fn render(&mut self, input: &Text, budget: &Budget) -> Result<Text, StageError> {
        Ok(self.text.process(input, &risunest_ir::stage::TextContext::default(), budget)?.text)
    }

    pub(in crate::native_generation) fn resolve(&mut self, send_schema: bool, preview: bool, budget: &Budget)
        -> Result<(Option<Ir>, Option<Text>), StageError> {
        let context = risunest_ir::stage::TextContext::default();
        let mut render = |input: &Text| self.text.process(input, &context, budget).map(|output| output.text);
        let schema = if send_schema {
            self.schema.as_ref().map(|input| risunest_prompt::templates::json_schema::convert_interface_to_schema(
                input, budget, &mut render)).transpose()?
        } else { None };
        let extract = if preview { None } else { self.extract.as_ref().map(render).transpose()? };
        Ok((schema, extract))
    }
}
