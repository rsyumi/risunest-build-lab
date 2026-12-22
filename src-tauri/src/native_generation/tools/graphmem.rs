use super::{check_cancel, ToolsError};
use super::super::{
    embedding_search,
    host_port::HostPort,
    inputs::PreparationSnapshot,
    memory,
    ollama_decode::Cancellation,
    operation::Owner,
    owner::{segment, OwnerStore},
    preparation_effects::{preparation_variables, PreparedVariablePlan},
    preparation_owner::admit_tool,
    tool_driver::ToolCallRecords,
    trigger_similarity::{self, Model},
};
use risunest_ir::{stage::{Effect, StageError}, Budget, Error, Text, Value};
use risunest_services::exchange::{Need, Reply};
use serde_json::Value as Stored;
use std::sync::Arc;

pub(in crate::native_generation) struct GraphMem {
    pub(in crate::native_generation) access: Arc<dyn OwnerStore>,
    pub(in crate::native_generation) owner: Owner,
    pub(in crate::native_generation) port: Option<Arc<HostPort>>,
    pub(in crate::native_generation) records: Arc<ToolCallRecords>,
    pub(in crate::native_generation) hard_cancel: Cancellation,
}

impl GraphMem {
    // Output scripts read the graph first and may overwrite it. The combined write is fenced against
    // the original store value, not the intermediate value visible to those scripts.
    pub(in crate::native_generation) fn overlay(graph: &PreparedVariablePlan, snapshot: &mut PreparationSnapshot) {
        let state = &mut snapshot.history.conversation["scriptstate"];
        if !state.is_object() { *state = serde_json::json!({}); }
        for (name, value) in &graph.assignments { state[format!("${name}")] = value.clone(); }
    }

    pub(in crate::native_generation) fn prepend(graph: &PreparedVariablePlan, effects: &mut PreparedVariablePlan) {
        effects.assignments.splice(..0, graph.assignments.iter().cloned());
        effects.original.extend(graph.original.clone());
        effects.malformed_scriptstate.clone_from(&graph.malformed_scriptstate);
        effects.selected_preset_id.clone_from(&graph.selected_preset_id);
    }

    async fn snapshot(&self) -> Result<PreparationSnapshot, ToolsError> {
        let owner = self.owner.clone();
        segment(&self.access, move |store| store.generation_owned_tool_snapshot(&owner)).await
            .ok().and_then(Result::ok).flatten().ok_or(ToolsError::Protocol("graphmem-snapshot"))
    }

    pub(super) async fn answer(&mut self, need: Need, read: &mut Option<PreparationSnapshot>, budget: &Budget)
        -> Result<Reply, ToolsError> {
        check_cancel(&self.hard_cancel)?;
        match need {
            Need::ReadChatVariable { key } => {
                let snapshot = self.snapshot().await?;
                let value = match self.records.pending_graph(key, budget)? {
                    Some(value) => value,
                    None => chat_variable(&snapshot, key, budget)?,
                };
                *read = Some(snapshot);
                Ok(Reply::ChatVariable(value))
            }
            Need::WriteChatVariable { key, value } => {
                let snapshot = read.take().ok_or(ToolsError::Protocol("graphmem-read"))?;
                let effect = Effect::ChatVariable { name: Text::from_str(key, budget)?, value: Value::Text(value) };
                let (plan, result) = preparation_variables(&snapshot, &[effect]);
                result.map_err(|_| ToolsError::Protocol("graphmem-write"))?;
                check_cancel(&self.hard_cancel)?;
                self.records.write_graph(plan);
                Ok(Reply::Written)
            }
            Need::Search { documents, query } => {
                // Each answer uses the current settings and holds no chat history over the request.
                *read = None;
                let db = self.snapshot().await?.root;
                self.search(&db, documents, query, budget).await
            }
            _ => Err(ToolsError::Protocol("graphmem-need")),
        }
    }

    // The user's Stop lets a started search finish. Only hard cancellation ends it.
    async fn search(&self, db: &Stored, documents: Vec<Text>, query: Text, budget: &Budget) -> Result<Reply, ToolsError> {
        let model = if memory::remote_embedding(db).is_some() {
            Model::Remote
        } else if memory::local_model(db).is_some() {
            Model::Local
        } else {
            // A stored model that the app does not have asks nothing, and reading its missing answer throws.
            return Ok(Reply::SearchFailed(Some(Text::from_str("Cannot read properties of null (reading 'data')", budget)?)));
        };
        let settings = trigger_similarity::settings(db);
        let cache = self.access.memory_cache().map_err(|_| ToolsError::Protocol("graphmem-cache"))?;
        let operation = admit_tool(budget).map_err(|_| ToolsError::Protocol("graphmem-admission"))?;
        let mut requested = false;
        let ranked = {
            let work = embedding_search::search(&settings, model, documents, query, &operation, cache, self.port.as_deref(), &mut requested);
            tokio::pin!(work);
            tokio::select! { biased;
                _ = self.hard_cancel.cancelled() => {
                    operation.cancel().cancel();
                    (&mut work).await
                }
                ranked = &mut work => ranked,
            }
        };
        check_cancel(&self.hard_cancel)?;
        match ranked {
            Ok(rows) => Ok(Reply::Ranked(rows.into_iter().map(|row| row.document).collect())),
            Err(StageError::Cancelled) => Err(Error::Cancelled.into()),
            Err(StageError::Limit(_)) => Err(Error::Limit("graphmem-embedding").into()),
            Err(error) => {
                let failure = embedding_search::Failure::new(error, &settings, requested);
                Ok(Reply::SearchFailed(if failure.thrown_text { None } else { Some(Text::from_str(&failure.message, budget)?) }))
            }
        }
    }
}

// getChatVarFromConversation and parseKeyValue use the first nonempty pair for each name.
fn chat_variable(snapshot: &PreparationSnapshot, key: &str, budget: &Budget) -> Result<Text, ToolsError> {
    let stored = &snapshot.history.conversation["scriptstate"][format!("${key}")];
    match stored {
        Stored::Null => {}
        Stored::String(value) => return Ok(Text::from_str(value, budget)?),
        Stored::Array(_) | Stored::Object(_) => return Ok(Text::from_str("", budget)?),
        _ => return Ok(Text::from_str(&stored.to_string(), budget)?),
    }
    for source in [&snapshot.history.character["defaultVariables"], &snapshot.preset["templateDefaultVariables"]] {
        let Some(defaults) = source.as_str() else { continue };
        budget.work(defaults.len())?;
        for line in defaults.split('\n') {
            let mut parts = line.split('=');
            if parts.next() == Some(key) {
                if let Some(value) = parts.next().filter(|value| !value.is_empty()) {
                    return Ok(Text::from_str(value, budget)?);
                }
            }
        }
    }
    Ok(Text::from_str("null", budget)?)
}
