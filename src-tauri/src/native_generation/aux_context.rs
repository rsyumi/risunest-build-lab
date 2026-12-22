use super::{prepare, unsupported, Budget, PersistentStore, PreparationError, PreparationSnapshot, Request, Response, StageError,
    StoreError, StoreResult};
use crate::native_generation::{cbs, scripts::SharedText, service::GenerationError};
use risunest_records::{preset::Preset, root::Root, settings::Settings};

impl Request {
    pub(super) fn load_history(&self, store: &mut PersistentStore, snapshot: &mut PreparationSnapshot)
        -> StoreResult<Result<(), Response>> {
        let (Some(character), Some(chat)) = (&self.character_id, &self.conversation_id) else {
            return Ok(Err(unsupported("requestBuild").into()));
        };
        if snapshot.history.character["type"] != "character" {
            return Ok(Err(unsupported("requestBuild").into()));
        }
        match store.generation_aux_messages(character, chat, self.expected_revision) {
            Ok(messages) => {
                snapshot.history.messages = messages;
                Ok(Ok(()))
            }
            Err(GenerationError::Store(StoreError::RevisionConflict { .. })) => Ok(Err(unsupported("requestBuild").into())),
            Err(GenerationError::Store(error)) => Err(error),
            Err(GenerationError::Preparation(error)) => Ok(Err(error.into())),
        }
    }
}

pub(super) fn schema(snapshot: &PreparationSnapshot, budget: &Budget) -> Result<prepare::RequestSchema, PreparationError> {
    let capture = || -> Result<Option<prepare::RequestSchema>, StageError> {
        let input = prepare::prompt_input(snapshot, budget)?;
        let preset = input.preset.as_ref().map(Preset::new).transpose()?;
        let settings = Settings::derive(Root::new(&input.root)?, preset, budget)?;
        let text = SharedText::new(cbs::processor(&input, budget, &cbs::Draws::Fresh, snapshot.host.as_ref())?);
        prepare::RequestSchema::capture(&settings, &text, budget)
    };
    capture().map_err(refusal)?.ok_or_else(|| unsupported("jsonSchema"))
}

pub(super) fn refusal(error: StageError) -> PreparationError {
    match error {
        StageError::Unsupported(name) => PreparationError::Unsupported(name.into_owned()),
        StageError::Limit(_) => unsupported("requestBudget"),
        _ => unsupported("requestBuild"),
    }
}
