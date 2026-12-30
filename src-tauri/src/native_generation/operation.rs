use risunest_sync_wire::stamp::DecimalU64;
use risunest_ir::{Budget, history::{HistoryMask, HistoryRef}, stage::StageError};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Target {
    pub character_id: String,
    pub conversation_id: String,
    pub expected_revision: i64,
    pub library_identity: String,
    pub binding_authority: DecimalU64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Ticket {
    pub epoch: String,
    pub sequence: DecimalU64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Phase {
    Reserved,
    Running,
    Completed,
    Cancelled,
    Stale,
    Interrupted,
    Failed,
}

impl Phase {
    pub(crate) fn terminal(&self) -> bool {
        !matches!(self, Self::Reserved | Self::Running)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase", deny_unknown_fields)]
pub(crate) enum FollowUp {
    Continue { used_continue_tokens: u64, #[serde(default)] unfinished: bool },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Status {
    pub ticket: Ticket,
    pub phase: Phase,
    pub message_id: String,
    #[serde(skip)]
    pub continued_message_id: Option<String>,
    #[serde(skip)]
    pub streaming: bool,
    #[serde(skip)]
    pub follow_up: Option<FollowUp>,
    pub checkpoint: DecimalU64,
    pub committed_revision: Option<i64>,
    pub pending_commit: bool,
    pub preparation_ready: bool,
    pub preparation_error: Option<super::inputs::PreparationError>,
    // The start trigger's `stopSending` ended the send, which a cancellation before execution cannot be told from by its
    // phase alone; a shape without it was not stopped.
    #[serde(default)]
    pub stopped: bool,
    #[serde(skip)]
    pub defer_streaming_display: bool,
    #[serde(skip)]
    pub message_time: u64,
}

pub(crate) fn runtime_session_id() -> &'static str {
    static SESSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    SESSION.get_or_init(|| uuid::Uuid::new_v4().to_string())
}

#[derive(Debug, Clone)]
pub(crate) struct Owner {
    pub(crate) ticket: Ticket,
    pub(crate) session: String,
    pub(crate) token: String,
}

// This is a native store snapshot, not a prepared provider prompt or a renderer projection.
#[derive(Debug, Clone)]
pub(crate) struct StoredHistory {
    pub revision: i64,
    pub character: Value,
    pub conversation: Value,
    pub messages: Vec<Value>,
    pub window: Option<StoredWindow>,
    /// The captured revision for earlier rows and for fields omitted from projected rows.
    pub lua_history: Option<crate::persistent_store::LuaHistorySource>,
}

/// The start of the physical suffix, including its reset marker when present.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct StoredWindow {
    pub start: usize,
    pub ended_at_all_before: bool,
}

impl StoredHistory {
    pub(crate) fn offset(&self) -> usize { self.window.map_or(0, |window| window.start) }

    pub(crate) fn total(&self) -> usize { self.offset() + self.messages.len() }

    pub(crate) fn explicit_window(&self) -> Option<StoredWindow> {
        self.window.filter(|_| self.lua_history.as_ref().is_none_or(|source| source.explicit()))
    }

    pub(crate) fn paged_default(&self) -> bool { self.lua_history.as_ref().is_some_and(|source| source.paged_default()) }

    pub(crate) fn visibility_floor(&self) -> usize { self.explicit_window().map_or(0, |window| window.start) }

    pub(crate) fn source(&self, b: &Budget) -> Result<Option<HistoryRef>, risunest_ir::Error> {
        self.lua_history.as_ref().map(|source| {
            if source.len() != self.offset() { return Err(risunest_ir::Error::Invariant("history-gap")); }
            source.source(&self.messages, b)
        }).transpose()
    }

    pub(crate) fn required_source(&self, b: &Budget) -> Result<HistoryRef, risunest_ir::Error> {
        match self.source(b)? {
            Some(source) => Ok(source),
            None => crate::persistent_store::LuaHistorySource::resident(self.offset(), &self.messages, b),
        }
    }

    pub(crate) fn detach(&self, b: &Budget) -> Result<(), StageError> {
        if let Some(source) = &self.lua_history { source.detach(&self.messages, b)?; }
        Ok(())
    }

    /// Store edits retain the omitted-field marker until they can be completed on a matching fence.
    pub(crate) fn stored_row(&self, absolute: usize) -> crate::persistent_store::StoreResult<Value> {
        self.stored_row_masked(absolute, HistoryMask::default())
    }

    pub(crate) fn stored_row_masked(&self, absolute: usize, omit: HistoryMask) -> crate::persistent_store::StoreResult<Value> {
        if let Some(row) = absolute.checked_sub(self.offset()).and_then(|i| self.messages.get(i)) {
            let Some(fields) = row.as_object() else { return Ok(row.clone()) };
            return Ok(Value::Object(fields.iter().map(|(key, value)| {
                let skip = match key.as_str() {
                    "role" => omit.role, "data" => omit.data, "chatId" => omit.chat_id, _ => false,
                };
                (key.clone(), if skip { Value::Null } else { value.clone() })
            }).collect()));
        }
        self.lua_history.as_ref().ok_or(crate::persistent_store::StoreError::SnapshotReleased)?.row_masked(absolute, omit)
    }

    pub(crate) fn id_at(&self, absolute: usize) -> crate::persistent_store::StoreResult<Option<String>> {
        if let Some(row) = absolute.checked_sub(self.offset()).and_then(|i| self.messages.get(i)) {
            return Ok(row["chatId"].as_str().map(str::to_owned));
        }
        self.lua_history.as_ref().ok_or(crate::persistent_store::StoreError::SnapshotReleased)?.id_at(absolute)
    }

    /// The visible suffix may have new IDs, or no longer contain the original last reply.
    pub(crate) fn unique_id(&self, absolute: usize) -> crate::persistent_store::StoreResult<Option<String>> {
        let Some(id) = self.id_at(absolute)?.filter(|id| !id.is_empty()) else { return Ok(None) };
        let resident = self.messages.iter().filter(|row| row["chatId"].as_str() == Some(id.as_str())).take(2).count();
        if resident > 1 { return Ok(None); }
        let prefix = match &self.lua_history {
            Some(source) if self.visibility_floor() < self.offset() => source.occurrences(&id)?,
            _ => 0,
        };
        Ok((resident + prefix == 1).then_some(id))
    }
}

pub(crate) fn history_value(value: &Value, b: &Budget) -> Result<risunest_ir::Value, risunest_ir::Error> {
    super::prepare::ir_value(value, 2, b)
}

pub(crate) fn first_prompt_row(messages: &[Value]) -> usize {
    messages.iter().rposition(|row| row["disabled"] == "allBefore").map_or(0, |index| index + 1)
}

// Full history fills empty strings only as the prompt reaches each row. A window fills the entire suffix up front.
pub(crate) fn history_id_vacant(row: &Value, include_empty: bool) -> bool {
    row.is_object() && (row["chatId"].is_null() || include_empty && row["chatId"] == "")
}

#[derive(Debug)]
pub(crate) enum Start {
    Started { #[cfg_attr(not(test), allow(dead_code))] owner: Owner, history: StoredHistory, status: Status },
    Existing(Status),
}

#[derive(Debug, Clone)]
pub(crate) struct Checkpoint {
    pub sequence: u64,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GenerationLease {
    pub token: String,
    pub revision: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProjectionIdentity {
    pub store_id: String,
    pub library_epoch: String,
    pub generation: String,
    pub selection_epoch: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OriginalIdState { Missing, Null, Present }

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OriginalRowWitness {
    pub original_index: usize,
    pub row_hash: String,
    pub id_state: OriginalIdState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NormalizationWitness {
    pub ticket: Ticket,
    pub target: Target,
    pub identity: ProjectionIdentity,
    pub original_revision: i64,
    pub original_count: usize,
    pub rows: Vec<OriginalRowWitness>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NormalizationReceipt {
    pub target: Target,
    pub request_id: String,
    pub intent_digest: String,
    pub receipt_revision: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NormalizationEvidence {
    Unknown,
    Pending,
    NoIdEffects,
    Recorded(NormalizationReceipt),
    Verified(NormalizationReceipt),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NormalizationResolution {
    pub status: Status,
    pub evidence: NormalizationEvidence,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProjectionUnavailable {
    ExpiredTicket, Pending, LeaseUnavailable, StaleLease, IdentityChanged,
    InvalidWitness, HistoryChanged, MessageFenceChanged, Limit, ReceiptIntegrity,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NormalizedResidentRow {
    pub original_index: usize,
    pub current_index: usize,
    pub original_row_hash: String,
    pub original_id_state: OriginalIdState,
    pub assigned_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NormalizationProjection {
    pub baseline_revision: i64,
    pub receipt_revision: i64,
    pub projected_revision: i64,
    pub original_count: usize,
    pub current_count: usize,
    // The native transition preserves precisely this prefix's original row origins.
    pub prefix_count: usize,
    pub rows: Vec<NormalizedResidentRow>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NormalizationMapping {
    NoIdEffects,
    Mapped(NormalizationProjection),
    Unavailable(ProjectionUnavailable),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NormalizationProjectionResult {
    pub status: Option<Status>,
    pub evidence: NormalizationEvidence,
    pub mapping: NormalizationMapping,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DispatchState { None, Issued, Uncertain }

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OutputState {
    None,
    EmptyChoices,
    // The receipt recorded when its output attempt resolved against the LWW request receipt.
    Committed(crate::persistent_store::generation::OutputReceipt),
    Unavailable,
}

// Persisted owner evidence for one ticket. Live transport diagnostics are not part of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OwnerStatus {
    pub status: Status,
    pub owned: bool,
    pub dispatch: DispatchState,
    pub output: OutputState,
    pub cancel_decision: Option<crate::persistent_store::generation::CancelReason>,
    pub failure: Option<crate::persistent_store::generation::FailureDescriptor>,
}

// A reserved or running record of this device store, for status reporting.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ActiveGeneration {
    pub ticket: Ticket,
    pub library_identity: String,
    pub character_id: String,
    pub conversation_id: String,
    pub phase: Phase,
}
