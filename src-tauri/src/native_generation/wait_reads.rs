//! What other writers stored while a run waited, as the changes the run reads from then on.

use crate::persistent_store::generation::{Waited, WaitedMessages};
use risunest_ir::{json::parse_json, stage::{Effect, StageError}, Budget, Text, Value as Ir};
use serde_json::{Map, Value};
use std::{borrow::Cow, sync::Arc};

/// Reads the store past a revision. It finds nothing while the store is closed, which the next wait tries again.
pub(super) type StoreWaits = Arc<dyn Fn(i64, Option<&WaitedMessages>) -> Option<Waited> + Send + Sync>;

/// The root's `globalChatVariables` and the conversation's `GLGlobalVariables`.
pub(super) type Globals = [Value; 2];

pub(super) fn globals(shared: Option<Value>, own: Option<Value>) -> Globals {
    [shared, own].map(|values| values.unwrap_or_else(|| Map::new().into()))
}

pub(super) fn ir(value: &Value, budget: &Budget) -> Result<Ir, StageError> {
    let text = serde_json::to_string(value).map_err(|_| StageError::Invalid(Cow::Borrowed("records")))?;
    Ok(parse_json(&text, budget)?)
}

/// `value` of the `scriptstate` field `key`, or nothing for a field that is no variable. `None` is a removed one.
pub(super) fn variable(key: &str, value: Option<&Value>, budget: &Budget) -> Result<Option<Effect>, StageError> {
    let Some(name) = key.strip_prefix('$') else { return Ok(None) };
    let value = match value { Some(value) => ir(value, budget)?, None => Ir::Undefined };
    Ok(Some(Effect::ChatVariable { name: Text::from_str(name, budget)?, value }))
}

/// What the records of a script take over from `changed`. Its variables come with each call.
pub(super) fn beside_variables(changed: &[Effect]) -> Vec<&Effect> {
    changed.iter().filter(|effect| !matches!(effect, Effect::ChatVariable { .. })).collect()
}

pub(super) fn global_variables(globals: &Globals, budget: &Budget) -> Result<Effect, StageError> {
    Ok(Effect::GlobalVariables { shared: ir(&globals[0], budget)?, own: ir(&globals[1], budget)? })
}
