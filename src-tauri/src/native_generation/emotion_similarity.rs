//! Emotion view uses the same HypaV1 documents, cache and embedding transports as a similarity search.

use super::{
    host_port::HostPort,
    inputs::{PreparationError, PreparationSnapshot},
    memory, memory_http::{Executor, Operation},
    memory_retrieval::terminal_failure,
    owner::OwnerLimits,
    preparation_owner::{embedding_call, http_limits, EmbeddingCaller, OwnerError},
    rng::{Dependency, DependencyCut},
    trigger_similarity::{self, Model},
};
use crate::persistent_store::commands::hypa::native_cache::NativeCache;
use risunest_ir::{stage::{HostRequest, StageError, Step}, Budget, Text};
use risunest_memory::hanurai::{Retrieval, RetrievalOutput, ScoredDocument};
use serde_json::Value;

pub(super) struct Plan {
    model: Model,
    settings: Value,
}

pub(super) fn screen(snapshot: &PreparationSnapshot, db: &Value, _user_agent: &str) -> Result<Plan, PreparationError> {
    let model = trigger_similarity::search_model(db, snapshot.host.as_ref().is_some_and(|host| host.emotion_mini_lm))
        .ok_or_else(|| PreparationError::Unsupported("memory-local-embedding".into()))?;
    Ok(Plan { model, settings: trigger_similarity::settings(db) })
}

fn name(row: &ScoredDocument) -> Option<&str> {
    row.document.as_ref()?.as_unicode()?.strip_prefix("emotion:")
}

fn select(mut rows: Vec<ScoredDocument>, recent: &[String], budget: &Budget) -> Result<Option<String>, StageError> {
    budget.work(rows.len())?;
    if rows.iter().any(|row| name(row).is_none()) {
        return Err(StageError::Invalid("emotion-embedding-document".into()));
    }
    for (index, previous) in recent.iter().enumerate() {
        budget.work(rows.len())?;
        if let Some(row) = rows.iter_mut().find(|row| name(row) == Some(previous.as_str())) {
            let age = recent.len() - index - 1;
            row.score -= (5.0 - age as f64) / 200.0;
        }
    }
    // A stable descending sort would keep the first equal score in retrieval order.
    let best = rows.iter().reduce(|first, row| if row.score > first.score { row } else { first });
    Ok(best.and_then(name).map(str::to_owned))
}

// A retrieval step can open the device store or commit a batch of vectors.
async fn advance<R: Retrieval + Send + 'static>(mut retrieval: R, operation: &Operation,
    next: impl FnOnce(&mut R, &Budget) -> Result<Step<RetrievalOutput>, StageError> + Send + 'static)
    -> Result<(R, Step<RetrievalOutput>), StageError> {
    let operation = operation.clone();
    tokio::task::spawn_blocking(move || {
        let step = next(&mut retrieval, operation.budget())?;
        Ok((retrieval, step))
    }).await.map_err(|_| StageError::Invalid("emotion-embedding-task".into()))?
}

impl Plan {
    pub(super) fn local_embedding(&self) -> bool { self.model == Model::Local }

    pub(super) async fn run(&self, result: &Text, names: &[String], recent: &[String], operation: &Operation,
        cache: NativeCache, port: Option<&HostPort>) -> Result<Option<String>, StageError> {
        let budget = operation.budget();
        let retrieval = memory::search_retrieval(&self.settings, self.local_embedding(), DependencyCut::default(),
            Dependency::TriggerSearch, Some((operation, cache)), budget)?;
        let _documents = budget.reserve_owned(names.len().saturating_mul(std::mem::size_of::<Text>()))?;
        let documents = names.iter().map(|name| Text::from_str(&format!("emotion:{name}"), budget))
            .collect::<Result<Vec<_>, _>>()?;
        let (mut retrieval, mut step) = advance(retrieval, operation, move |search, budget| search.prepare(documents, budget)).await?;
        loop {
            (retrieval, step) = match step {
                Step::Done(RetrievalOutput::Prepared) => {
                    let query = result.copy(budget)?;
                    advance(retrieval, operation, move |search, budget| search.query(query, budget)).await?
                }
                Step::Done(RetrievalOutput::Scored(rows)) => return select(rows, recent, budget),
                Step::NeedsHost(HostRequest::Embed(request)) => {
                    // The page's HypaProcesser finishes a started search on Stop. Hard cancellation still closes the port.
                    let reply = embedding_call(request, port, operation, None, EmbeddingCaller::Emotion).await.map_err(|error| match error {
                        OwnerError::Http(error) => terminal_failure(error),
                        OwnerError::Stage(error) => error,
                        OwnerError::Join => StageError::Invalid("emotion-embedding-task".into()),
                    })?;
                    advance(retrieval, operation, move |search, budget| search.resume(reply, budget)).await?
                }
                Step::NeedsHost(HostRequest::Http(request)) => {
                    let mut executor = Executor::new(operation.clone(), http_limits(OwnerLimits::production().transport))
                        .map_err(terminal_failure)?;
                    let response = executor.execute(request, None).await.map_err(terminal_failure)?;
                    advance(retrieval, operation, move |search, budget| {
                        executor.resume(response, |reply| search.resume(reply, budget)).map_err(terminal_failure)?
                    }).await?
                }
                Step::NeedsHost(_) => return Err(StageError::Invalid("emotion-embedding-host".into())),
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_generation::{cbs::HostCapture, host_port::HostExchange, prepare::PREPARATION_LIMITS};
    use crate::persistent_store::{commands::PersistentStoreState, generation::preparation_tests::{database, stored}};
    use base64::{engine::general_purpose::STANDARD, Engine};
    use serde_json::json;
    use std::{sync::Arc, time::Duration};
    use tokio::sync::Semaphore;

    #[tokio::test]
    async fn minilm_uses_the_reply_and_penalizes_repeated_emotions() {
        let (_directory, mut store, intent) = stored(&database(&json!({})));
        let mut snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        let mut host = HostCapture::new(vec![(0, 0)], 8_640_000_000_000_000);
        host.emotion_mini_lm = true;
        snapshot.host = Some(host);
        let plan = screen(&snapshot, &json!({}), "").unwrap();
        assert!(plan.local_embedding());
        let cache = NativeCache::new(Arc::new(PersistentStoreState::with_test_store(store)), Arc::new(|| {}));
        let operation = Operation::new(Arc::new(Semaphore::new(1)), PREPARATION_LIMITS).unwrap();
        let port = HostPort::default();
        let page = async {
            let consumer = uuid::Uuid::new_v4();
            for (texts, vectors) in [
                (json!(["emotion:bright", "emotion:calm", "emotion:other"]), vec![0.5_f32, 0.484375, 0.46875]),
                (json!(["Synthetic reply."]), vec![1.0]),
            ] {
                let offered = port.exchange(consumer, true, None, None, Duration::from_secs(10)).await.unwrap();
                let HostExchange::Call { id, .. } = offered else { panic!("expected a MiniLM request: {offered:?}") };
                assert_eq!(serde_json::to_value(&offered).unwrap()["call"],
                    json!({"kind":"embed","model":"MiniLM","texts":texts,"finishOnStop":true}));
                let bytes: Vec<_> = vectors.into_iter().flat_map(f32::to_le_bytes).collect();
                let answer = json!({"ok":true,"value":{"dimensions":1,"data":STANDARD.encode(bytes)}});
                let part = serde_json::from_value(json!({"id":id,"index":0,"last":true,"text":answer.to_string()})).unwrap();
                port.exchange(consumer, false, Some(id), Some(part), Duration::ZERO).await.unwrap();
            }
        };
        let query = Text::from_str("Synthetic reply.", operation.budget()).unwrap();
        let names = ["bright", "calm", "other"].map(String::from);
        let recent = ["bright", "calm", "removed", "bright"].map(String::from);
        let search = plan.run(&query, &names, &recent, &operation, cache, Some(&port));
        let (result, ()) = tokio::time::timeout(Duration::from_secs(60), async { tokio::join!(search, page) })
            .await.expect("emotion search did not settle");
        // After both penalties for bright and the older one for calm the scores are 0.465, 0.469375, 0.46875.
        assert_eq!(result.unwrap().as_deref(), Some("calm"));
    }
}
