use super::{has_cbs, prepare, profile, Budget, Draws, Effect, Ir, PersistentStore, PreparationError, PreparationSnapshot,
    Request, Response, StageError, StoreError, StoreResult, Text};
use crate::native_generation::{cbs, inputs::{budget_error, truth}, request_triggers::RequestView, scripts::SharedText, service::GenerationError};
use risunest_ir::stage::{TextContext, TextOutput, TextProcessor};

const FIELDS: [&str; 4] = ["jsonSchemaEnabled", "jsonSchema", "extractJson", "localStopStrings"];

impl Request {
    /// The messages of the open conversation, or none while none is open.
    pub(super) fn load_history(&self, store: &mut PersistentStore, snapshot: &mut PreparationSnapshot)
        -> StoreResult<Result<(), Response>> {
        let (Some(character), Some(chat)) = (&self.character_id, &self.conversation_id) else { return Ok(Ok(())) };
        let whole = prepare::names_stored_rows([&snapshot.root, &snapshot.preset, &snapshot.history.character, &snapshot.history.conversation]);
        match store.generation_aux_messages(character, chat, self.expected_revision, whole) {
            Ok(messages) => {
                snapshot.history.messages = messages;
                Ok(Ok(()))
            }
            Err(GenerationError::Store(StoreError::RevisionConflict { .. })) => Ok(Err(Response::STALE)),
            Err(GenerationError::Store(error)) => Err(error),
            Err(GenerationError::Preparation(error)) => Ok(Err(error.into())),
        }
    }
}

/// The schema and stop strings of a request that nothing else renders, over the conversation of `snapshot` as `view`
/// changes it.
pub(super) fn schema(snapshot: &PreparationSnapshot, draws: &Draws, view: &RequestView, budget: &Budget)
    -> Result<prepare::RequestSchema, PreparationError> {
    let processor = || -> Result<Box<dyn TextProcessor + Send>, StageError> {
        let mut input = prepare::prompt_input(snapshot, budget)?;
        if let Some(records) = &view.records { records.copy(budget)?.replace(&mut input, budget)?; }
        // A request made while no character is selected has an empty record.
        let selected = snapshot.history.character.as_object().is_some_and(|character| !character.is_empty());
        let mut text = if selected { cbs::processor(&input, budget, draws, snapshot.host.as_ref())? }
            else { cbs::unselected_processor(&input, budget, draws, snapshot.host.as_ref())? };
        for write in &view.writes { text.apply(write, budget)?; }
        Ok(text)
    };
    with_text(processor().map_err(refusal)?, snapshot, budget)
}

fn with_text(text: Box<dyn TextProcessor + Send>, snapshot: &PreparationSnapshot, budget: &Budget) -> Result<prepare::RequestSchema, PreparationError> {
    let records = profile::ProviderRecords::capture(snapshot, &FIELDS, budget)?;
    prepare::RequestSchema::capture(&records.settings(budget)?, &SharedText::new(text), budget).map_err(refusal)?
        .ok_or_else(|| PreparationError::Invalid("jsonSchema".into()))
}

/// The stored schema and stop strings that a request renders with the conversation, as that request reads them.
pub(in crate::native_generation) fn dynamic_texts(snapshot: &PreparationSnapshot, budget: &Budget) -> Result<Vec<Text>, PreparationError> {
    // Every Lua call asks, most send neither, and resolving the settings takes memory the call may not have left.
    let stored = |record: &serde_json::Value| truth(&record["jsonSchemaEnabled"]) || truth(&record["localStopStrings"]);
    if ![&snapshot.root, &snapshot.preset, &snapshot.root["protectedPresetValues"]].into_iter().any(stored) { return Ok(Vec::new()); }
    let records = profile::ProviderRecords::capture(snapshot, &FIELDS, budget)?;
    let settings = records.settings(budget)?;
    let mut texts = Vec::new();
    if settings.truthy("jsonSchemaEnabled", budget).map_err(refusal)? {
        for field in ["jsonSchema", "extractJson"] {
            let value = settings.get(field, budget).map_err(refusal)?.unwrap_or(&Ir::Undefined);
            texts.extend(value.stored_text(budget).map_err(budget_error)?);
        }
    }
    // A list that is no list of text refuses the requests that read it.
    if let Ok(Some(stops)) = profile::local_stop_strings(snapshot, budget) { texts.extend(stops); }
    texts.retain(has_cbs);
    Ok(texts)
}

/// Texts already rendered elsewhere, each after its stored form.
struct Rendered(Vec<(Text, Text)>);

impl TextProcessor for Rendered {
    fn process(&mut self, input: &Text, _: &TextContext, budget: &Budget) -> Result<TextOutput, StageError> {
        let text = self.0.iter().find(|(stored, _)| stored == input).map_or(input, |(_, text)| text);
        Ok(TextOutput { text: text.copy(budget)?, effects: Vec::new() })
    }
    fn apply(&mut self, _: &Effect, _: &Budget) -> Result<(), StageError> { Ok(()) }
}

pub(super) fn rendered(texts: Vec<(Text, Text)>, snapshot: &PreparationSnapshot, budget: &Budget) -> Result<prepare::RequestSchema, PreparationError> {
    with_text(Box::new(Rendered(texts)), snapshot, budget)
}

pub(super) fn refusal(error: StageError) -> PreparationError {
    match error {
        StageError::Unsupported(name) => PreparationError::Unsupported(name.into_owned()),
        error @ StageError::Limit(_) => budget_error(error),
        _ => PreparationError::Invalid("jsonSchema".into()),
    }
}
