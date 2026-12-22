//! The memory of a run that made summaries, kept apart from the run. A received summary is paid for, and a preparation
//! that is cancelled hard, lost or out of date ends without the write its run prepared.
use super::{
    memory_http::Operation,
    operation::Owner,
    preparation_effects::{stored, PreparedMemory, PreparedVariablePlan},
};
use crate::persistent_store::{PersistentStore, StoreError, StoreResult};
use risunest_ir::stage::{Effect, MemoryOutput, StageError, Step};
use serde_json::Value;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

#[derive(Default)]
struct Slot {
    /// A summary arrived that `plan` does not hold yet.
    received: bool,
    plan: Option<Arc<PreparedVariablePlan>>,
}

#[derive(Default)]
pub(crate) struct PaidMemory(Mutex<Slot>);

impl PaidMemory {
    fn slot(&self) -> MutexGuard<'_, Slot> { self.0.lock().unwrap_or_else(PoisonError::into_inner) }
    pub(super) fn receive(&self) { self.slot().received = true; }
    pub(super) fn clear(&self) { *self.slot() = Slot::default(); }
}

/// The memory fields of the conversation as a run read them, and where the run keeps its new ones.
pub(super) struct Keeper { slot: Option<Arc<PaidMemory>>, read: Vec<(&'static str, Option<Value>)> }

impl Keeper {
    pub(super) fn new(operation: Option<&Operation>, conversation: &Value, fields: &[&'static str]) -> Self {
        Self { slot: operation.map(|operation| operation.paid_memory().clone()),
            read: fields.iter().map(|field| (*field, conversation.get(field).cloned())).collect() }
    }

    pub(super) fn slot(&self) -> Option<Arc<PaidMemory>> { self.slot.clone() }

    /// Called after every step of the policy. `waiting` gives what a policy that waits would store now.
    pub(super) fn keep(&self, step: &Result<Step<MemoryOutput>, StageError>,
        waiting: impl FnOnce() -> Result<Option<Vec<Effect>>, StageError>) {
        let Some(paid) = &self.slot else { return };
        let (received, holds) = { let slot = paid.slot(); (slot.received, slot.plan.is_some()) };
        let plan = match step {
            Ok(Step::NeedsHost(_)) if received => waiting().ok().flatten().map(|effects| self.plan(&effects)),
            Ok(Step::Done(output)) if (received || holds) && !output.effects.is_empty() => Some(self.plan(&output.effects)),
            _ => None,
        };
        if let Some(plan) = plan { *paid.slot() = Slot { received: false, plan: Some(Arc::new(plan)) }; }
    }

    fn plan(&self, effects: &[Effect]) -> PreparedVariablePlan {
        let mut plan = PreparedVariablePlan::default();
        for effect in effects {
            let Effect::ChatField { field, value } = effect else { continue };
            let Some((name, original)) = self.read.iter().find(|(name, _)| field.equals_ascii(name.as_bytes())) else { continue };
            let write = match *name {
                "supaMemoryData" => &mut plan.supa_memory_data,
                "hypaV2Data" => &mut plan.hypa_v2_data,
                "hypaV3Data" => &mut plan.hypa_v3_data,
                _ => &mut plan.last_memory,
            };
            *write = Some(PreparedMemory { value: stored(value), original: original.clone() });
        }
        plan
    }
}

/// Stores the kept memory ahead of a settlement that writes nothing. `ending` is false while the preparation can still
/// store its own effects, and then only a changed history needs this. A busy store answers so, for the settlement to be
/// repeated; after any other refusal the settlement goes on without the memory.
pub(super) fn store_paid(store: &mut PersistentStore, owner: &Owner, lifecycle_id: &str, paid: &PaidMemory, ending: bool) -> StoreResult<()> {
    let Some(plan) = paid.slot().plan.clone() else { return Ok(()) };
    match store.generation_keep_paid_memory(owner, lifecycle_id, &plan, ending) {
        Err(error @ (StoreError::CommitBusy | StoreError::RevisionConflict { .. })) => Err(error),
        _ => Ok(()),
    }
}
