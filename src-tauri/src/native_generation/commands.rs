use super::{
    aux_request,
    cbs::HostCapture,
    host_port::{HostAnswerPart, HostExchange, HostPort},
    inputs::{HistoryWindowRequest, LocalEmbedding, OllamaIntent, PreparationError},
    live_output::{StreamEmotions, StreamUpdate},
    operation::{
        DispatchState, FollowUp, GenerationLease, NormalizationEvidence, NormalizationMapping, NormalizationReceipt, NormalizationWitness,
        NormalizedResidentRow, OriginalIdState, OriginalRowWitness, OutputState, OwnerStatus, Phase, ProjectionIdentity, Status, Target, Ticket,
    },
    owner::{self, OwnerHost, OwnerLimits, OwnerStore, ReadyOllama},
    redraw::Redraws,
    send_mode::{self, SendIntentDto},
    service::{self, GenerationError, ReadyPreparation},
};
use crate::native_log::logged;
use crate::native_script::input_host;
use crate::native_script::lua_thread::{handler_error, RequestListenerNotice, RequestListenerNoticeSink, ScriptNotice};
use crate::persistent_store::{
    commands::{copy_document, hypa::native_cache::NativeCache, with_store_if_ready},
    generation::{CancelReason, Execution, FailureDescriptor, GenerationRequestPatch, OutputReceipt, RerollAction, RerollDisposition, TerminalDecision},
    PersistentStore, PersistentStoreState, StoreError, StoreResult,
};
use risunest_sync_wire::{stamp::DecimalU64, unit::UnitKey};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex, MutexGuard, OnceLock, PoisonError},
    time::Duration,
};
use tauri::{AppHandle, Manager, Runtime};
use tokio::sync::watch;
use super::{emotion, image_view, inputs, preparation_owner, preview};
#[cfg(test)]
use super::commands_tests;

mod emotions;
mod exchange;
mod status;
mod supervise;
#[cfg(test)]
mod test_gates;
mod ipc;
mod previews;
mod auxiliary;

pub(super) use emotions::*;
pub(crate) use exchange::*;
pub(crate) use status::*;
use supervise::*;
#[cfg(test)]
pub(super) use test_gates::*;
pub(crate) use ipc::*;
pub(crate) use previews::*;
pub(crate) use auxiliary::*;

// Caps the requested change-notification wait, not store access or terminal publication work.
pub(crate) const MAX_STATUS_WAIT_MS: u64 = 25_000;
// One per reserved, running or recently settled ticket; journals keep at most 16 records each.
const MAX_OPERATIONS: usize = 64;
const MAINTENANCE_POLL: Duration = Duration::from_millis(100);
const SETTLE_ATTEMPTS: usize = 40;
// The text the WebView fetch rejects with when the connection fails, which the TS route shows.
const NETWORK_MESSAGE: &str = "Failed to fetch";

fn invalid(code: &str) -> StoreError {
    StoreError::Validation { message: format!("native-generation:{code}") }
}

fn is_code(error: &StoreError, code: &str) -> bool {
    matches!(error, StoreError::Validation { message } if message.strip_prefix("native-generation:") == Some(code))
}

fn ticket_gone(error: &StoreError) -> bool {
    is_code(error, "expired-ticket") || is_code(error, "unknown-ticket")
}

// ---- Frozen command DTOs ----

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ReserveRequest {
    #[serde(default)]
    document: Option<String>,
    character_id: String,
    conversation_id: String,
    expected_revision: i64,
    library_identity: String,
    binding_authority: DecimalU64,
    effective_preset_id: String,
    #[serde(default)]
    intent: Option<SendIntentDto>,
    #[serde(default)]
    host: Option<HostCapture>,
    #[serde(default)]
    history_window: Option<HistoryWindowRequest>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct FinishRerollRequest {
    pub(crate) ticket: Ticket,
    pub(crate) document: String,
    pub(crate) action: RerollAction,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub(crate) enum FinishRerollResult {
    Pending,
    Released,
    Projected { revision: i64, character_id: String, conversation_id: String, affected_unit_keys: Vec<String> },
    Retained { revision: i64, character_id: String, conversation_id: String, affected_unit_keys: Vec<String> },
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(untagged)]
pub(crate) enum Reservation {
    Ticket {
        ticket: Ticket,
        #[serde(rename = "localEmbedding", skip_serializing_if = "std::ops::Not::not")]
        local_embedding: bool,
        #[serde(rename = "localSummary", skip_serializing_if = "std::ops::Not::not")]
        local_summary: bool,
        #[serde(rename = "finishLocalEmbeddingOnStop", skip_serializing_if = "std::ops::Not::not")]
        finish_local_embedding_on_stop: bool,
        /// The record unit keys the send can write, which the page guards beside the target.
        #[serde(rename = "recordKeys", skip_serializing_if = "Vec::is_empty")]
        record_keys: Vec<String>,
        /// Preparation can call the page before the main request starts.
        #[serde(rename = "pageCalls", skip_serializing_if = "std::ops::Not::not")]
        page_calls: bool,
        #[serde(rename = "remoteMcp", skip_serializing_if = "std::ops::Not::not")]
        remote_mcp: bool,
        #[serde(rename = "preparationOnlyBans", skip_serializing_if = "std::ops::Not::not")]
        preparation_only_bans: bool,
        #[serde(rename = "banCharacterset", skip_serializing_if = "Vec::is_empty")]
        ban_characterset: Vec<String>,
    },
    Unsupported { unsupported: String },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum RouteDispatch { None, Issued, Uncertain }

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) enum RouteOutput { None, Committed, EmptyChoices, Unavailable }

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RouteFailure {
    pub(crate) category: String,
    pub(crate) field: Option<String>,
    pub(crate) stage: Option<String>,
    pub(crate) http_status: Option<u16>,
    pub(crate) sdk_message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) prefix: Option<&'static str>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RouteStatus {
    pub(crate) ticket: Ticket,
    pub(crate) character_id: String,
    pub(crate) conversation_id: String,
    pub(crate) phase: Phase,
    pub(crate) message_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) continued_message_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) follow_up: Option<FollowUp>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) resend_chat: bool,
    pub(crate) checkpoint: DecimalU64,
    pub(crate) committed_revision: Option<i64>,
    pub(crate) pending_commit: bool,
    /// Nothing runs for the send any more, and what it left is not settled yet.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) recovering: bool,
    /// A reply of the recovering send is kept, and the next process stores it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) reply_kept: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) reroll_pending: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) reroll_detached: bool,
    pub(crate) preparation_ready: bool,
    pub(crate) preparation_error: Option<PreparationError>,
    pub(crate) stopped: bool,
    pub(crate) dispatch: RouteDispatch,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) output_record_keys: Vec<String>,
    pub(crate) output: RouteOutput,
    pub(crate) cancel_decision: Option<CancelReason>,
    pub(crate) failure: Option<RouteFailure>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) error_info: Option<owner::ErrorInfo>,
    pub(crate) diagnostics_available: bool,
    #[serde(skip_serializing_if = "ScriptNotice::is_empty")]
    pub(crate) lua_request_notice: ScriptNotice,
    #[serde(skip_serializing_if = "ScriptNotice::is_empty")]
    pub(crate) lua_output_notice: ScriptNotice,
    #[serde(skip_serializing_if = "ScriptNotice::is_empty")]
    pub(crate) lua_output_trigger_notice: ScriptNotice,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) regex_timeout_notice: bool,
    pub(crate) streaming: bool,
    /// Whether the reply comes as a stream, also once it is done. A page can first see it then.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) streamed: bool,
    /// Only the active list carries the latest accepted buffered retry rules to a new renderer.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) ban_characterset: Vec<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) defer_streaming_display: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) message_time: Option<u64>,
    /// What the row of a streamed reply tells about its request while the reply is written.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) generation_info: Option<Value>,
    /// Names from editprocess belong to preparation, even when no reply commits.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) process_emotions: Vec<String>,
    /// Accepted stream passes survive Stop or failure, even without a committed reply.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) stream_emotions: Option<StreamEmotions>,
    /// The `@@emo` names of the committed buffered reply, in order, for the WebView to record after adoption.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) emotions: Vec<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) emotion_pending: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) emotion_local_embedding: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) image_view: bool,
    /// The cumulative `alertError` texts of tool rounds and of failed start and named triggers, in order, so a missed
    /// status never loses an alert.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) tool_alerts: Vec<String>,
    /// What scripts asked to draw again. The initiating page draws it once it holds the writes made before.
    #[serde(skip_serializing_if = "Redraws::is_empty")]
    pub(crate) redraw: Redraws,
    /// What the initiating Send speaks if Auto Speech is on when it would speak, once the reply is committed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) speech: Vec<RouteSpeech>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RouteSpeech {
    pub(crate) text: String,
    pub(crate) streamed: bool,
}

/// What the page has seen of a notice.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
struct SeenNotice { errors: usize, more: bool, timed_out: bool }

impl From<&ScriptNotice> for SeenNotice {
    fn from(notice: &ScriptNotice) -> Self { Self { errors: notice.errors.len(), more: notice.more, timed_out: notice.timed_out } }
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct StatusObservation {
    phase: Phase,
    dispatch: RouteDispatch,
    continued_message_id: Option<String>,
    checkpoint: DecimalU64,
    committed_revision: Option<i64>,
    pending_commit: bool,
    preparation_ready: bool,
    output: RouteOutput,
    cancel_decision: Option<CancelReason>,
    diagnostics_available: bool,
    #[serde(default)]
    lua_request_notice: SeenNotice,
    #[serde(default)]
    lua_output_notice: SeenNotice,
    #[serde(default)]
    lua_output_trigger_notice: SeenNotice,
    #[serde(default)]
    tool_alerts: usize,
    #[serde(default)]
    redraw: u32,
    #[serde(default)]
    regex_timeout_notice: bool,
    #[serde(default)]
    recovering: bool,
    streaming: Option<bool>,
}

impl From<&RouteStatus> for StatusObservation {
    fn from(status: &RouteStatus) -> Self {
        Self { phase: status.phase.clone(), dispatch: status.dispatch, continued_message_id: status.continued_message_id.clone(),
            checkpoint: status.checkpoint,
            committed_revision: status.committed_revision, pending_commit: status.pending_commit,
            preparation_ready: status.preparation_ready, output: status.output, cancel_decision: status.cancel_decision,
            diagnostics_available: status.diagnostics_available, lua_request_notice: (&status.lua_request_notice).into(),
            lua_output_notice: (&status.lua_output_notice).into(), lua_output_trigger_notice: (&status.lua_output_trigger_notice).into(),
            tool_alerts: status.tool_alerts.len(), redraw: status.redraw.count,
            regex_timeout_notice: status.regex_timeout_notice, recovering: status.recovering, streaming: Some(status.streaming) }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Lease {
    token: String,
    revision: i64,
}

impl From<Lease> for GenerationLease {
    fn from(value: Lease) -> Self { Self { token: value.token, revision: value.revision } }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum IdState { Missing, Null, Present }

impl From<&OriginalIdState> for IdState {
    fn from(value: &OriginalIdState) -> Self {
        match value { OriginalIdState::Missing => Self::Missing, OriginalIdState::Null => Self::Null, OriginalIdState::Present => Self::Present }
    }
}

impl From<IdState> for OriginalIdState {
    fn from(value: IdState) -> Self {
        match value { IdState::Missing => Self::Missing, IdState::Null => Self::Null, IdState::Present => Self::Present }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct WitnessIdentity { store_id: String, library_epoch: String, generation: String, selection_epoch: String }

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct WitnessRow { original_index: usize, row_hash: String, id_state: IdState }

// Handed back unchanged by the caller; the store revalidates every member against its own record.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Witness {
    ticket: Ticket,
    target: Target,
    identity: WitnessIdentity,
    original_revision: i64,
    original_count: usize,
    rows: Vec<WitnessRow>,
}

impl From<NormalizationWitness> for Witness {
    fn from(value: NormalizationWitness) -> Self {
        let ProjectionIdentity { store_id, library_epoch, generation, selection_epoch } = value.identity;
        Self {
            ticket: value.ticket, target: value.target, identity: WitnessIdentity { store_id, library_epoch, generation, selection_epoch },
            original_revision: value.original_revision, original_count: value.original_count,
            rows: value.rows.iter().map(|row| WitnessRow { original_index: row.original_index, row_hash: row.row_hash.clone(), id_state: (&row.id_state).into() }).collect(),
        }
    }
}

impl From<Witness> for NormalizationWitness {
    fn from(value: Witness) -> Self {
        let WitnessIdentity { store_id, library_epoch, generation, selection_epoch } = value.identity;
        Self {
            ticket: value.ticket, target: value.target, identity: ProjectionIdentity { store_id, library_epoch, generation, selection_epoch },
            original_revision: value.original_revision, original_count: value.original_count,
            rows: value.rows.into_iter().map(|row| OriginalRowWitness { original_index: row.original_index, row_hash: row.row_hash, id_state: row.id_state.into() }).collect(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct NormalizationInput {
    witness: Witness,
    original: Lease,
    current: Lease,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NormalizationReceiptProof { request_id: String, intent_digest: String, receipt_revision: i64 }

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OutputReceiptProof { request_id: String, intent_digest: String, receipt_revision: i64, source_sequence: DecimalU64, output_hash: String }

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProofReceipts {
    pub(crate) normalization: Option<NormalizationReceiptProof>,
    pub(crate) effects: Vec<Value>,
    pub(crate) output: Option<OutputReceiptProof>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct IdDelta { original_index: usize, current_index: usize, original_row_hash: String, original_id_state: IdState, assigned_id: String }

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Proof {
    pub(crate) ticket: Ticket,
    pub(crate) revision: i64,
    pub(crate) at: &'static str,
    pub(crate) affected_unit_keys: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) output_record_keys: Vec<String>,
    pub(crate) output_message_id: Option<String>,
    pub(crate) receipts: ProofReceipts,
    pub(crate) id_deltas: Option<Vec<IdDelta>>,
    pub(crate) mapping_unavailable: bool,
    pub(crate) failed_with_output: bool,
}

// ---- Host registry ----

#[derive(Debug, Clone, PartialEq, Eq)]
struct TargetIds { character_id: String, conversation_id: String, library_identity: String }

#[derive(Debug, Clone)]
struct LiveDiagnostic {
    failure: FailureDescriptor,
    sdk_message: Option<String>,
    prefix: Option<&'static str>,
    error_info: Option<owner::ErrorInfo>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Run { Reserved, Running, Finished }

#[derive(Default, Clone)]
struct ListenerNotices {
    request: ScriptNotice,
    output: ScriptNotice,
    output_trigger: ScriptNotice,
    regex_timeout: bool,
}

/// How many different errors of start and named triggers one send shows.
const MAX_SCRIPT_ALERTS: usize = 8;

struct Operation { scope: String, ticket: Ticket, target: Option<TargetIds>, run: Run, diagnostic: Option<LiveDiagnostic>, diagnostic_ready: bool, claim_id: u64, order: u64,
    renderer_reset: Arc<AtomicBool>, emotion_view: Option<EmotionView>,
    host_port: Option<Arc<HostPort>>, preparation_host_port: Option<PreparationPort>, lua_notices: ListenerNotices, process_emotions: Vec<String>, emotions: Vec<String>,
    stream_emotions: Option<StreamEmotions>, unresolved_stream_emotions: Option<StreamEmotions>, tool_alerts: Vec<String>, redraw: Redraws, speech: Arc<Vec<RouteSpeech>>, ban_updates: Option<BanPublisher>,
    active_bans: Option<Vec<String>> }

struct BanPublisher {
    updates: Option<watch::Sender<Option<Arc<aux_request::BannedScripts>>>>,
    receiver: aux_request::BanUpdates,
    renderer_reset: Arc<AtomicBool>,
}

struct EmotionView {
    pending: Option<Box<super::emotion::Pending>>,
    port: Option<Arc<HostPort>>,
    active: Option<super::ollama_decode::Cancellation>,
    embedding: bool,
}

impl Drop for EmotionView {
    fn drop(&mut self) {
        if let Some(cancel) = &self.active { cancel.cancel(); }
        if let Some(port) = &self.port { port.close(); }
    }
}

#[derive(Clone)]
struct PreparationPort {
    port: Arc<HostPort>,
    renderer_reset: Arc<AtomicBool>,
}

impl PreparationPort {
    fn renderer_live(&self) -> bool {
        if self.renderer_reset.load(Ordering::Acquire) {
            self.port.close();
            return false;
        }
        true
    }
}

impl Operation {
    fn close_host_ports(&mut self) {
        self.ban_updates = None;
        self.active_bans = None;
        if let Some(port) = &self.host_port { port.close(); }
        if let Some(preparation) = &self.preparation_host_port { preparation.port.close(); }
    }
}

impl Drop for Operation {
    fn drop(&mut self) { self.close_host_ports(); }
}

#[derive(Default)]
struct Registry { operations: Vec<Operation>, order: u64 }

pub(super) fn shutdown_host_ports() {
    for operation in &mut registry().operations {
        operation.renderer_reset.store(true, Ordering::Release);
        operation.emotion_view = None;
        operation.close_host_ports();
    }
}

fn registry() -> MutexGuard<'static, Registry> {
    static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();
    REGISTRY.get_or_init(Mutex::default).lock().unwrap_or_else(PoisonError::into_inner)
}

impl Registry {
    fn find(&mut self, scope: &str, ticket: &Ticket) -> Option<&mut Operation> {
        self.operations.iter_mut().find(|operation| operation.scope == scope && &operation.ticket == ticket)
    }

    // Settled entries go first, then reservations that never ran; a running owner is never evicted.
    fn insert(&mut self, scope: &str, ticket: &Ticket, target: Option<TargetIds>, run: Run) -> StoreResult<&mut Operation> {
        if self.operations.len() >= MAX_OPERATIONS {
            let evicted = [Run::Finished, Run::Reserved].iter().find_map(|kind| self.operations.iter().enumerate()
                .filter(|(_, operation)| operation.run == *kind).min_by_key(|(_, operation)| operation.order).map(|(index, _)| index));
            let Some(index) = evicted else { return Err(invalid("host-limit")) };
            self.operations.remove(index);
        }
        self.order += 1;
        let index = self.operations.len();
        self.operations.push(Operation { scope: scope.to_owned(), ticket: ticket.clone(), target, run, diagnostic: None, diagnostic_ready: false, claim_id: 0,
            // A recovered ticket has no initiating document for post-commit calls.
            renderer_reset: Arc::new(AtomicBool::new(true)), emotion_view: None,
            order: self.order, host_port: None, preparation_host_port: None, lua_notices: ListenerNotices::default(), process_emotions: Vec::new(), emotions: Vec::new(),
            stream_emotions: None, unresolved_stream_emotions: None, tool_alerts: Vec::new(), redraw: Redraws::default(), speech: Arc::default(), ban_updates: None, active_bans: None });
        Ok(&mut self.operations[index])
    }
}

// Update first, then wake readers after releasing the registry lock.
fn update_operation(scope: &str, ticket: &Ticket, claim_id: u64, update: impl FnOnce(&mut Operation) -> bool) {
    let notify = {
        let mut registry = registry();
        registry.find(scope, ticket).filter(|operation| operation.claim_id == claim_id).is_some_and(update)
    };
    if notify { changed(); }
}

// The claiming job owns this guard before returning across an await. Until a begin may have started, dropping it
// returns the ticket to Reserved. Afterwards the owner or its recovery holds the ticket: a dropped claim only
// publishes, so no reader waits for a supervisor that is gone and no caller can start a second machine.
struct RunClaim { scope: String, ticket: Ticket, id: u64, durable: bool }

impl Drop for RunClaim {
    fn drop(&mut self) {
        let durable = self.durable;
        update_operation(&self.scope, &self.ticket, self.id, |operation| {
            if operation.run != Run::Running { return false; }
            if durable {
                operation.run = Run::Finished;
                operation.diagnostic_ready = true;
                operation.close_host_ports();
            } else { operation.run = Run::Reserved; }
            true
        });
    }
}

// ---- Caller handoff ----

// The supervisor prepares while the execute caller is attached and dispatches only after the caller accepts its
// ready offer. A caller dropped before accepting abandons the operation; one dropped after leaves the owner running.
enum Handoff { Attached, Offered, Accepted, Abandoned, Released(Option<StoreError>) }

struct Caller { handoff: Arc<watch::Sender<Handoff>>, detached: Arc<AtomicBool>, scope: String, ticket: Ticket }

impl Drop for Caller {
    fn drop(&mut self) {
        let abandoned = self.handoff.send_if_modified(|state| {
            if !matches!(state, Handoff::Attached | Handoff::Offered) { return false; }
            *state = Handoff::Abandoned;
            true
        });
        if abandoned {
            // Published before the live signal: a begin registered after this signal still sees the flag.
            self.detached.store(true, Ordering::SeqCst);
            // Only a lifecycle its driver still holds hears it; one already dropped is left to its recovery.
            owner::signal_live(&self.scope, &self.ticket, CancelReason::Lifecycle);
        }
    }
}

impl Caller {
    // Accepts an offer in the same step that observes it, so no await separates acceptance from disarming.
    async fn attend(&self) -> StoreResult<()> { let _span = risunest_ir::wait_span!("cmd.attend");
        let mut updates = self.handoff.subscribe();
        loop {
            #[cfg(test)]
            if matches!(*self.handoff.borrow(), Handoff::Offered) { offer_pause(&self.ticket).await; }
            let mut outcome = None;
            self.handoff.send_if_modified(|state| match state {
                Handoff::Offered => { *state = Handoff::Accepted; outcome = Some(Ok(())); true }
                Handoff::Released(error) => { outcome = Some(error.take().map_or(Ok(()), Err)); false }
                _ => false,
            });
            if let Some(outcome) = outcome { return outcome; }
            // The supervisor's own guard releases this wait if it ends without an offer.
            let _ = updates.changed().await;
        }
    }
}

// Releases a caller that is still waiting when the supervisor ends without an offer, including by panic.
struct Release(Arc<watch::Sender<Handoff>>);

impl Release {
    fn release(&self, error: Option<StoreError>) {
        self.0.send_if_modified(|state| {
            if !matches!(state, Handoff::Attached) { return false; }
            *state = Handoff::Released(error);
            true
        });
    }
}

impl Drop for Release {
    fn drop(&mut self) { self.release(None); }
}

// ---- Change notification for the status long poll ----

fn changes() -> &'static watch::Sender<u64> {
    static CHANGES: OnceLock<watch::Sender<u64>> = OnceLock::new();
    CHANGES.get_or_init(|| watch::channel(0).0)
}

pub(super) fn changed() {
    changes().send_modify(|value| *value = value.wrapping_add(1));
}

// ---- Store access ----

fn owner_host() -> &'static OnceLock<OwnerHost> {
    static HOST: OnceLock<OwnerHost> = OnceLock::new();
    &HOST
}

// Every segment is admitted on its own; nothing is held across the provider wait.
fn with_job_store<R: Runtime, T>(app: &AppHandle<R>, work: impl FnOnce(&mut PersistentStore) -> StoreResult<T>) -> StoreResult<T> { let _span = risunest_ir::span!("cmd.job-store");
    let state = app.state::<PersistentStoreState>();
    let operation = state.admit_native_job_operation()?;
    let mut store = state.open_admitted_native_job_store(&operation)?;
    let result = { let _span = risunest_ir::span!("cmd.work"); work(&mut store) };
    let _span = risunest_ir::span!("store.drop");
    drop(store);
    result
}

async fn blocking<R: Runtime, T: Send + 'static>(app: &AppHandle<R>, work: impl FnOnce(&mut PersistentStore) -> StoreResult<T> + Send + 'static) -> StoreResult<T> {
    let app = app.clone();
    let queued = std::time::Instant::now();
    tokio::task::spawn_blocking(move || { drop(risunest_ir::spans::Wait::since("queue", queued)); with_job_store(&app, work) }).await.unwrap_or_else(|_| Err(invalid("worker-stopped")))
}

// `entered` records whether any segment work ran, which is the evidence that a refused begin started nothing.
struct AdmittedStore<R: Runtime> {
    app: AppHandle<R>,
    entered: Arc<AtomicBool>,
    #[cfg(test)]
    ticket: Ticket,
}

impl<R: Runtime> OwnerStore for AdmittedStore<R> {
    fn segment(&self, work: &mut dyn FnMut(&mut PersistentStore)) -> StoreResult<()> {
        #[cfg(test)]
        let mut cut = SegmentCut::new(&self.ticket);
        let result = with_job_store(&self.app, |store| {
            self.entered.store(true, Ordering::Release);
            #[cfg(test)]
            if let Some(wrap) = cut.wrap.take() { return wrap(store, work); }
            work(store);
            Ok(())
        });
        changed();
        #[cfg(test)]
        if cut.finish() && result.is_ok() { return Err(invalid("synthetic-lost-acknowledgement")); }
        result
    }

    fn memory_cache(&self) -> StoreResult<NativeCache> {
        Ok(NativeCache::for_app(self.app.clone()))
    }
}

fn known(store: &PersistentStore, scope: &str, ticket: &Ticket, remember: bool, evidence: &OwnerStatus)
    -> StoreResult<(TargetIds, Option<LiveDiagnostic>, ListenerNotices, bool, Vec<String>, Vec<String>, Option<StreamEmotions>, Vec<String>, Redraws, Arc<Vec<RouteSpeech>>)> { let _span = risunest_ir::span!("cmd.known");
    let target = store.generation_target(ticket)?;
    let target = TargetIds { character_id: target.character_id, conversation_id: target.conversation_id, library_identity: target.library_identity };
    let mut registry = registry();
    match registry.find(scope, ticket) {
        Some(operation) => {
            operation.target = Some(target.clone());
            // A cancelled stream can have committed a closing preview with the same text as the terminal offer.
            let frozen = if evidence.status.phase == Phase::Completed && matches!(evidence.output, OutputState::Committed(_)) {
                operation.unresolved_stream_emotions.as_ref().or(operation.stream_emotions.as_ref())
            } else { operation.stream_emotions.as_ref() };
            Ok((target, operation.diagnostic.clone(), operation.lua_notices.clone(), operation.run == Run::Running && !operation.diagnostic_ready,
                operation.process_emotions.clone(), operation.emotions.clone(), frozen.cloned(),
                operation.tool_alerts.clone(), operation.redraw.clone(), operation.speech.clone()))
        }
        None => {
            if remember { registry.insert(scope, ticket, Some(target.clone()), Run::Reserved)?; }
            Ok((target, None, ListenerNotices::default(), false, Vec::new(), Vec::new(), None, Vec::new(), Redraws::default(), Arc::default()))
        }
    }
}

// ---- DTO conversion ----

fn simple(category: &str) -> RouteFailure {
    RouteFailure { category: category.into(), field: None, stage: None, http_status: None, sdk_message: None, prefix: None }
}

fn preparation_failure(error: &PreparationError, live: Option<&LiveDiagnostic>) -> RouteFailure {
    let (category, field) = match error {
        PreparationError::Unsupported(field) => ("unsupported", Some(field.clone())),
        PreparationError::Inlay(_) => ("inlay", None),
        PreparationError::Invalid(field) if field == "inlay-read" => ("inlay", None),
        PreparationError::Trigger { cause, .. } => ("sdk", Some(cause.clone())),
        PreparationError::Invalid(field) if [PreparationError::TRIGGER_LLM, PreparationError::TRIGGER_ERROR].contains(&field.as_str()) =>
            ("sdk", Some(field.clone())),
        PreparationError::Invalid(field) => ("invalid", Some(field.clone())),
        PreparationError::Tokenizer(field) => ("tokenizer", Some(field.clone())),
        PreparationError::ContextLimit => ("context-limit", None),
        PreparationError::Memory(_) | PreparationError::MemoryFailed => ("memory", None),
        PreparationError::Plugin { cause, .. } | PreparationError::PluginFailed(cause) => ("plugin", Some(cause.clone())),
    };
    let sdk_message = live.filter(|live| matches!(category, "memory" | "plugin" | "inlay" | "sdk") && live.failure.category == category)
        .and_then(|live| live.sdk_message.clone());
    RouteFailure { field, stage: Some("preparation".into()), sdk_message, ..simple(category) }
}

fn preparation_live_diagnostic(error: Option<PreparationError>) -> Option<LiveDiagnostic> {
    let (category, detail, message) = match error? {
        PreparationError::Inlay(message) => ("inlay", None, message),
        PreparationError::Trigger { cause, message } => ("sdk", Some(cause), message),
        PreparationError::Memory(message) => ("memory", None, message),
        PreparationError::Plugin { cause, message: Some(message) } => ("plugin", Some(cause), message),
        _ => return None,
    };
    Some(LiveDiagnostic {
        failure: FailureDescriptor { category: category.into(), detail, stage: Some("preparation".into()), http_status: None },
        sdk_message: Some(message),
        prefix: None,
        error_info: None,
    })
}

// `sdkMessage` is what the TS route shows for the same outcome. The live message stays in the registry.
fn route_failure(status: &Status, descriptor: Option<&FailureDescriptor>, live: Option<&LiveDiagnostic>) -> Option<RouteFailure> {
    if let Some(descriptor) = descriptor {
        let live = live.filter(|live| &live.failure == descriptor);
        let prefix = live.and_then(|live| live.prefix);
        let sdk_message = match descriptor.category.as_str() {
            "network" if live.is_some_and(|live| live.prefix.is_some() || live.sdk_message.is_some()) =>
                live.and_then(|live| live.sdk_message.clone()),
            "inlay" if descriptor.detail.as_deref() == Some("banned-after-image") =>
                Some("The reply contains banned characters. The generated image was saved to the Gallery.".to_owned()),
            "invalid" if descriptor.detail.as_deref() == Some("igp.chatML") =>
                Some("The IGP prompt must use ChatML after parsing.".to_owned()),
            "network" => Some(NETWORK_MESSAGE.to_owned()),
            "http" | "sdk" | "decode" | "plugin" => live.and_then(|live| live.sdk_message.clone()),
            "type" => live.and_then(|live| live.sdk_message.clone()).or_else(|| {
                match descriptor.detail.as_deref() {
                    Some("trim") if descriptor.stage.as_deref() == Some("output") => Some("data.trim is not a function"),
                    Some("replace") => Some("text.replace is not a function"),
                    Some("indexOf") => Some("text.indexOf is not a function"),
                    Some("substring") => Some("text.substring is not a function"),
                    Some("message-get") => Some("Cannot read properties of null (reading 'message')"),
                    Some("object-to-primitive") => Some("Cannot convert object to primitive value"),
                    _ => None,
                }.map(str::to_owned)
            }),
            _ => None,
        };
        return Some(RouteFailure { category: descriptor.category.clone(), field: descriptor.detail.clone(), stage: descriptor.stage.clone(),
            http_status: descriptor.http_status, sdk_message, prefix });
    }
    match (&status.phase, &status.preparation_error) {
        (Phase::Failed, Some(error)) => Some(preparation_failure(error, live)),
        (Phase::Stale, _) => Some(simple("stale")),
        (Phase::Interrupted, _) => Some(simple("interrupted")),
        _ => None,
    }
}

// The delivery mode survives stream teardown. A streamed Continue keeps the original row even in the terminal proof.
fn streamed_tail_id(status: &Status) -> Option<&str> {
    status.continued_message_id.as_deref().filter(|_| status.streaming)
}

fn route_status(evidence: OwnerStatus, execution: Option<&Execution>, target: TargetIds, live: Option<&LiveDiagnostic>, streaming: bool,
    lua_notices: ListenerNotices, process_emotions: Vec<String>, emotions: Vec<String>, stream_emotions: Option<StreamEmotions>,
    tool_alerts: Vec<String>, redraw: Redraws, speech: Arc<Vec<RouteSpeech>>) -> RouteStatus {
    let OwnerStatus { status, dispatch, output, cancel_decision, failure, .. } = evidence;
    let speech = if matches!(&output, OutputState::Committed(_)) { Arc::unwrap_or_clone(speech) } else { Vec::new() };
    // An owner or recovery that settled on a cancellation names its reason even when no caller decision was persisted.
    let terminal = execution.and_then(|execution| execution.terminal.as_ref());
    let cancel_decision = cancel_decision.or_else(|| match terminal {
        Some(TerminalDecision::Cancelled { reason }) => Some(*reason),
        _ => None,
    });
    let live = live.filter(|live| live.failure.category != "memory"
        || (status.phase == Phase::Failed && status.preparation_error == Some(PreparationError::MemoryFailed)));
    let error_info = live.filter(|live| status.phase == Phase::Failed && failure.as_ref() == Some(&live.failure))
        .and_then(|live| live.error_info.clone());
    let failure = route_failure(&status, failure.as_ref(), live);
    let process_emotions = if status.preparation_ready || status.phase.terminal() { process_emotions } else { Vec::new() };
    let emotions = if status.phase.terminal() && matches!(&output, OutputState::Committed(_)) { emotions } else { Vec::new() };
    // Zero choices still commit the output trigger's effects against the existing conversation.
    let resend_chat = status.phase == Phase::Completed && matches!(&output, OutputState::Committed(_) | OutputState::EmptyChoices)
        && matches!(terminal, Some(TerminalDecision::Normal { resend_chat: true, .. }));
    let message_id = streamed_tail_id(&status).map(str::to_owned).unwrap_or(status.message_id);
    RouteStatus {
        ticket: status.ticket, character_id: target.character_id, conversation_id: target.conversation_id, phase: status.phase,
        message_id, continued_message_id: status.continued_message_id, checkpoint: status.checkpoint,
        follow_up: status.follow_up.filter(|_| matches!(&output, OutputState::Committed(_))),
        resend_chat,
        committed_revision: status.committed_revision,
        pending_commit: status.pending_commit, preparation_ready: status.preparation_ready, preparation_error: status.preparation_error,
        recovering: false, reply_kept: false, reroll_pending: false, reroll_detached: false,
        stopped: status.stopped,
        dispatch: match dispatch { DispatchState::None => RouteDispatch::None, DispatchState::Issued => RouteDispatch::Issued, DispatchState::Uncertain => RouteDispatch::Uncertain },
        output_record_keys: Vec::new(),
        output: match output { OutputState::None => RouteOutput::None, OutputState::EmptyChoices => RouteOutput::EmptyChoices,
            OutputState::Committed(_) => RouteOutput::Committed, OutputState::Unavailable => RouteOutput::Unavailable },
        cancel_decision, failure, error_info, diagnostics_available: live.is_some(), lua_request_notice: lua_notices.request,
        lua_output_notice: lua_notices.output, lua_output_trigger_notice: lua_notices.output_trigger, streaming, streamed: status.streaming,
        regex_timeout_notice: lua_notices.regex_timeout,
        defer_streaming_display: streaming && status.defer_streaming_display,
        ban_characterset: Vec::new(),
        message_time: streaming.then_some(status.message_time),
        generation_info: None,
        process_emotions,
        stream_emotions,
        emotions,
        emotion_pending: false,
        emotion_local_embedding: false,
        image_view: false,
        tool_alerts,
        redraw,
        speech,
    }
}

fn report(store: &PersistentStore, ticket: &Ticket, remember: bool) -> StoreResult<(RouteStatus, bool)> {
    let scope = owner::scope(store)?;
    // A batch publishes its stream after recording its message time. Read that time after observing publication.
    let published = owner::stream_output(&scope, ticket);
    let evidence = service::owner_status(store, ticket)?;
    let execution = store.generation_execution(ticket)?;
    let (target, live, lua_notices, publishing, process_emotions, emotions, frozen, tool_alerts, redraw, speech) = known(store, &scope, ticket, remember, &evidence)?;
    let pending = publishing && evidence.status.phase.terminal();
    let current = (published.is_some() || frozen.is_some()) && store.library_identity()? == target.library_identity;
    let streaming = current && published.is_some() && !evidence.status.phase.terminal();
    let stream_emotions = if current { frozen.or_else(|| published.as_ref()?.emotions()) } else { None };
    let mut status = route_status(evidence, execution.as_ref(), target, live.as_ref(), streaming, lua_notices, process_emotions, emotions,
        stream_emotions, tool_alerts, redraw, speech);
    status.generation_info = published.filter(|_| streaming && status.continued_message_id.is_none())
        .map(|live| live.generation_info(&status.message_id));
    status.recovering = store.generation_left_open(ticket)?
        || status.pending_commit && !owner::is_live(&scope, ticket) && store.generation_given_up(ticket)?;
    status.reply_kept = status.recovering && store.generation_keeps_reply(ticket)?;
    if status.phase.terminal() && !pending && !status.pending_commit {
        status.reroll_pending = store.generation_reroll_pending(ticket)?;
        if let Some(operation) = registry().find(&scope, ticket) {
            if status.phase != Phase::Completed || status.resend_chat || operation.renderer_reset.load(Ordering::Acquire) {
                operation.emotion_view = None;
            }
            if let Some(work) = operation.emotion_view.as_ref().and_then(|view| view.pending.as_ref()) {
                if status.output == RouteOutput::Committed || !work.image() && status.output == RouteOutput::EmptyChoices {
                    status.emotion_pending = true;
                    status.emotion_local_embedding = work.local_embedding();
                    status.image_view = work.image();
                }
            }
        }
    }
    Ok((status, pending))
}

// Settles a deferred or abandoned owner first, so a waiting record progresses without HTTP; an unresolved offer stays pending.
fn read(store: &mut PersistentStore, ticket: &Ticket) -> StoreResult<(RouteStatus, bool)> { let _span = risunest_ir::span!("cmd.read");
    match service::resolve_owner(store, ticket) {
        Ok(_) => {}
        Err(error) if error.is_busy() => {}
        // The next look tries again to store what an ended process left.
        Err(error) if matches!(store.generation_left_open(ticket), Ok(true)) => {
            crate::nlog!("warn", "native generation {} of an earlier process is not settled yet: {error}", ticket.sequence.0);
        }
        Err(error) => return Err(error),
    }
    report(store, ticket, true)
}

async fn read_published<R: Runtime>(app: &AppHandle<R>, ticket: &Ticket) -> StoreResult<RouteStatus> { let _span = risunest_ir::wait_span!("cmd.read_published");
    wait_for_publication(app, ticket, read).await
}

// A terminal store write precedes the owner result. Publish it only with its live diagnostic.
async fn wait_for_publication<R: Runtime>(
    app: &AppHandle<R>,
    ticket: &Ticket,
    load: impl Fn(&mut PersistentStore, &Ticket) -> StoreResult<(RouteStatus, bool)> + Clone + Send + 'static,
) -> StoreResult<RouteStatus> {
    let mut updates = changes().subscribe();
    loop {
        let requested = ticket.clone();
        let load = load.clone();
        let (status, publishing) = blocking(app, move |store| load(store, &requested)).await?;
        if !publishing { return Ok(status); }
        #[cfg(test)]
        publication_observed(ticket);
        let _ = updates.changed().await;
    }
}

fn phase_name(phase: &Phase) -> &'static str {
    match phase {
        Phase::Reserved => "reserved", Phase::Running => "running", Phase::Completed => "completed", Phase::Cancelled => "cancelled",
        Phase::Stale => "stale", Phase::Interrupted => "interrupted", Phase::Failed => "failed",
    }
}

// ---- Operations ----

// The first valid value is kept for the process; later documents send the same navigator value. The process's Lua
// thread starts with the first one.
pub(crate) fn host_init(user_agent: &str) -> StoreResult<()> {
    let host = OwnerHost::new(user_agent)?;
    let _ = owner_host().set(host);
    super::lua_admission::start();
    Ok(())
}

fn reservation_error(error: GenerationError) -> StoreResult<Reservation> {
    match error {
        GenerationError::Preparation(PreparationError::Unsupported(field)) => Ok(Reservation::Unsupported { unsupported: field }),
        GenerationError::Preparation(PreparationError::Invalid(field)) => Err(invalid(&format!("invalid:{field}"))),
        GenerationError::Preparation(PreparationError::Tokenizer(field)) => Err(invalid(&format!("tokenizer:{field}"))),
        GenerationError::Preparation(PreparationError::Trigger { cause, .. }) => Err(invalid(&cause)),
        GenerationError::Preparation(PreparationError::ContextLimit) => Err(invalid("context-limit")),
        GenerationError::Preparation(PreparationError::Inlay(_)) => Err(invalid("inlay-read")),
        GenerationError::Preparation(PreparationError::Memory(_) | PreparationError::MemoryFailed) => Err(invalid("memory")),
        GenerationError::Preparation(PreparationError::Plugin { .. } | PreparationError::PluginFailed(_)) => Err(invalid("plugin")),
        GenerationError::Store(error) => Err(error.or_busy()),
    }
}

pub(crate) async fn reserve<R: Runtime>(app: AppHandle<R>, request: ReserveRequest) -> StoreResult<Reservation> { let _span = risunest_ir::wait_span!("cmd.reserve");
    let mode = match send_mode::from_intent(request.intent.as_ref()) {
        Ok(mode) => mode,
        Err(error) => return reservation_error(error.into()),
    };
    let parent_ticket = request.intent.as_ref().and_then(|intent| intent.parent_ticket.clone());
    let renderer_reset = Arc::new(AtomicBool::new(false));
    let request_hooks = request.host.as_ref().is_some_and(|host| host.has_before_request() || host.has_after_request(false));
    // Preparation settings, page calls and the post-commit view belong to the reserving document.
    app.state::<PersistentStoreState>().cancel_on_renderer_maintenance(&renderer_reset)?;
    let renderer = app.clone();
    blocking(&app, move |store| {
        let document = copy_document(&renderer.state::<PersistentStoreState>())?.filter(|id| !id.is_empty());
        if request.document.is_some() && request.document != document { return Err(invalid("renderer-document")); }
        // The page takes turns with a running receive, so this one lost its connection and can outlast any wait.
        if store.generation_blocking_receive()?.is_some() { return Err(invalid("receive-pending")); }
        let ReserveRequest { character_id, conversation_id, expected_revision, library_identity, binding_authority, effective_preset_id, host, history_window, .. } = request;
        let target = TargetIds { character_id: character_id.clone(), conversation_id: conversation_id.clone(), library_identity: library_identity.clone() };
        let intent = OllamaIntent { effective_preset_id, mode, host, history_window, target: Target { character_id, conversation_id, expected_revision, library_identity, binding_authority } };
        let (ticket, streaming, inference, page_calls, remote_mcp, preparation_only_bans, ban_characterset) =
            match service::reserve_ollama_with_route(store, &intent, parent_ticket.as_ref()) {
                Ok(reservation) => reservation,
                Err(error) => return reservation_error(error),
            };
        let bound = document.map_or(Ok(()), |document| store.generation_bind_reroll(&ticket, &document))
            .and_then(|()| Ok((owner::scope(store)?, store.generation_record_units(&ticket)?)));
        let mut registry = registry();
        let inserted = match bound {
            Ok((scope, record_keys)) => registry.insert(&scope, &ticket, Some(target), Run::Reserved).map(|operation| (operation, record_keys)),
            Err(error) => Err(error),
        };
        let (operation, record_keys) = match inserted {
            Ok(inserted) => inserted,
            Err(error) => {
                let _ = store.generation_withdraw_reservation(&ticket, parent_ticket.as_ref());
                return Err(error);
            }
        };
        operation.renderer_reset = renderer_reset.clone();
        // Keep the receiver even if the reserving page leaves before the owner subscribes.
        let (updates, receiver) = watch::channel(None);
        operation.ban_updates = Some(BanPublisher { updates: Some(updates), receiver, renderer_reset: renderer_reset.clone() });
        operation.active_bans = (!preparation_only_bans).then(|| ban_characterset.clone());
        let service::ReservedInference { local_embedding, local_summary } = inference;
        // A script can add an inlay to a message after reservation.
        let serves_page = intent.host.as_ref().is_some_and(|host| host.page_calls);
        let page_calls = page_calls || serves_page;
        if page_calls || intent.host.as_ref().is_some_and(|host| host.needs_exchange(streaming)) {
            let port = if page_calls || request_hooks { HostPort::for_page(renderer_reset.clone()) } else { HostPort::default() };
            operation.host_port = Some(Arc::new(if serves_page { port.with_mcp() } else { port }));
        }
        if local_embedding.is_some() || local_summary {
            operation.preparation_host_port = Some(PreparationPort { port: Arc::new(HostPort::for_page(renderer_reset.clone())), renderer_reset });
        }
        Ok(Reservation::Ticket { ticket, local_embedding: local_embedding.is_some(), local_summary,
            finish_local_embedding_on_stop: local_embedding == Some(LocalEmbedding::FinishOnStop), page_calls, remote_mcp,
            preparation_only_bans, ban_characterset, record_keys })
    }).await
}

#[cfg(test)]
pub(crate) async fn execute<R: Runtime>(app: AppHandle<R>, ticket: Ticket) -> StoreResult<RouteStatus> {
    execute_with_progress(app, ticket, None).await
}

async fn execute_with_progress<R: Runtime>(app: AppHandle<R>, ticket: Ticket,
    progress: Option<owner::HypaProgressSink>) -> StoreResult<RouteStatus> { let _span = risunest_ir::wait_span!("cmd.execute");
    let host = owner_host().get().cloned().ok_or_else(|| invalid("host-uninitialized"))?;
    let host = if let Some(sink) = progress { host.with_hypa_progress(sink) } else { host };
    let claimed = ticket.clone();
    let claim = blocking(&app, move |store| {
        let scope = owner::scope(store)?;
        // An unknown or expired ticket, or one whose target this host cannot report, starts nothing.
        if registry().find(&scope, &claimed).is_none() { read(store, &claimed)?; }
        let mut registry = registry();
        registry.order = registry.order.wrapping_add(1);
        let claim_id = registry.order;
        match registry.find(&scope, &claimed) {
            Some(operation) if operation.run != Run::Reserved => Ok(None),
            Some(operation) => {
                operation.run = Run::Running;
                operation.diagnostic_ready = false;
                operation.claim_id = claim_id;
                Ok(Some(RunClaim { scope, ticket: claimed, id: claim_id, durable: false }))
            }
            None => Err(invalid("target-unavailable")),
        }
    }).await?;
    if let Some(claim) = claim {
        #[cfg(test)]
        preparation_pause(&ticket, false).await;
        // Installed before the supervisor can begin, which then owns the claim, preparation, maintenance and recovery.
        let handoff = Arc::new(watch::channel(Handoff::Attached).0);
        let caller = Caller { handoff: handoff.clone(), detached: Arc::default(), scope: claim.scope.clone(), ticket: ticket.clone() };
        let run = supervise(app.clone(), ticket.clone(), host, claim, handoff, caller.detached.clone());
        tokio::spawn(async move {
            run.await;
            crate::heap_trim::soon();
        });
        caller.attend().await?;
        #[cfg(test)]
        accepted_pause(&ticket).await;
    }
    read_published(&app, &ticket).await
}
