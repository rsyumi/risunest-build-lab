//! Emotion view uses the same HypaV1 documents, cache and embedding transports as a similarity search.

use super::{
    embedding_search,
    host_port::HostPort,
    memory_http::Operation,
    trigger_similarity,
};
use crate::persistent_store::commands::hypa::native_cache::NativeCache;
use risunest_ir::{stage::StageError, Budget, Text};
use risunest_memory::hanurai::ScoredDocument;
use serde_json::Value;

pub(super) struct Plan { settings: Value }

pub(super) fn screen(db: &Value) -> Plan { Plan { settings: trigger_similarity::settings(db) } }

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

impl Plan {
    pub(super) fn local_embedding(&self) -> bool { trigger_similarity::local(&self.settings) }

    pub(super) async fn run(&self, result: &Text, names: &[String], recent: &[String], operation: &Operation,
        cache: NativeCache, port: Option<&HostPort>) -> Result<Option<String>, StageError> {
        let budget = operation.budget();
        let _documents = budget.reserve_owned(names.len().saturating_mul(std::mem::size_of::<Text>()))?;
        let documents = names.iter().map(|name| Text::from_str(&format!("emotion:{name}"), budget))
            .collect::<Result<Vec<_>, _>>()?;
        let rows = embedding_search::search(&self.settings, documents, result.copy(budget)?, operation, cache, port, &mut false).await?;
        select(rows, recent, budget)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_generation::{host_port::HostExchange, prepare::PREPARATION_LIMITS};
    use crate::persistent_store::{commands::PersistentStoreState, generation::preparation_tests::{database, stored}};
    use base64::{engine::general_purpose::STANDARD, Engine};
    use serde_json::json;
    use std::{sync::Arc, time::Duration};
    use tokio::sync::Semaphore;

    #[tokio::test]
    async fn minilm_uses_the_reply_and_penalizes_repeated_emotions() {
        let (_directory, store, _intent) = stored(&database(&json!({})));
        let plan = screen(&json!({}));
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
