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
    send_mode::{self, SendIntentDto},
    service::{self, GenerationError, ReadyPreparation},
};
use crate::native_log::logged;
use crate::native_script::input_host;
use crate::native_script::lua_thread::{RequestListenerNotice, RequestListenerNoticeSink};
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) lua_request_notice: Option<RequestListenerNotice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) lua_output_notice: Option<RequestListenerNotice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) lua_output_trigger_notice: Option<RequestListenerNotice>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) regex_timeout_notice: bool,
    pub(crate) streaming: bool,
    /// Only the active list carries the latest accepted buffered retry rules to a new renderer.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) ban_characterset: Vec<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) defer_streaming_display: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) message_time: Option<u64>,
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
    /// The cumulative `alertError` texts, in round order, so a missed status never loses an alert.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) tool_alerts: Vec<String>,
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
    lua_request_notice: Option<RequestListenerNotice>,
    lua_output_notice: Option<RequestListenerNotice>,
    lua_output_trigger_notice: Option<RequestListenerNotice>,
    #[serde(default)]
    tool_alerts: usize,
    #[serde(default)]
    regex_timeout_notice: bool,
    streaming: Option<bool>,
}

impl From<&RouteStatus> for StatusObservation {
    fn from(status: &RouteStatus) -> Self {
        Self { phase: status.phase.clone(), dispatch: status.dispatch, continued_message_id: status.continued_message_id.clone(),
            checkpoint: status.checkpoint,
            committed_revision: status.committed_revision, pending_commit: status.pending_commit,
            preparation_ready: status.preparation_ready, output: status.output, cancel_decision: status.cancel_decision,
            diagnostics_available: status.diagnostics_available, lua_request_notice: status.lua_request_notice,
            lua_output_notice: status.lua_output_notice, lua_output_trigger_notice: status.lua_output_trigger_notice,
            tool_alerts: status.tool_alerts.len(),
            regex_timeout_notice: status.regex_timeout_notice, streaming: Some(status.streaming) }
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

#[derive(Default, Clone, Copy)]
struct ListenerNotices {
    request: Option<RequestListenerNotice>,
    output: Option<RequestListenerNotice>,
    output_trigger: Option<RequestListenerNotice>,
    regex_timeout: bool,
}

struct Operation { scope: String, ticket: Ticket, target: Option<TargetIds>, run: Run, diagnostic: Option<LiveDiagnostic>, diagnostic_ready: bool, claim_id: u64, order: u64,
    renderer_reset: Arc<AtomicBool>, emotion_view: Option<EmotionView>,
    host_port: Option<Arc<HostPort>>, preparation_host_port: Option<PreparationPort>, lua_notices: ListenerNotices, process_emotions: Vec<String>, emotions: Vec<String>,
    stream_emotions: Option<StreamEmotions>, unresolved_stream_emotions: Option<StreamEmotions>, tool_alerts: Vec<String>, speech: Arc<Vec<RouteSpeech>>, ban_updates: Option<BanPublisher>,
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
            stream_emotions: None, unresolved_stream_emotions: None, tool_alerts: Vec::new(), speech: Arc::default(), ban_updates: None, active_bans: None });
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
    async fn attend(&self) -> StoreResult<()> {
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
fn with_job_store<R: Runtime, T>(app: &AppHandle<R>, work: impl FnOnce(&mut PersistentStore) -> StoreResult<T>) -> StoreResult<T> {
    let state = app.state::<PersistentStoreState>();
    let operation = state.admit_native_job_operation()?;
    let mut store = state.open_admitted_native_job_store(&operation)?;
    work(&mut store)
}

async fn blocking<R: Runtime, T: Send + 'static>(app: &AppHandle<R>, work: impl FnOnce(&mut PersistentStore) -> StoreResult<T> + Send + 'static) -> StoreResult<T> {
    let app = app.clone();
    tokio::task::spawn_blocking(move || with_job_store(&app, work)).await.unwrap_or_else(|_| Err(invalid("worker-stopped")))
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
    -> StoreResult<(TargetIds, Option<LiveDiagnostic>, ListenerNotices, bool, Vec<String>, Vec<String>, Option<StreamEmotions>, Vec<String>, Arc<Vec<RouteSpeech>>)> {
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
            Ok((target, operation.diagnostic.clone(), operation.lua_notices, operation.run == Run::Running && !operation.diagnostic_ready,
                operation.process_emotions.clone(), operation.emotions.clone(), frozen.cloned(),
                operation.tool_alerts.clone(), operation.speech.clone()))
        }
        None => {
            if remember { registry.insert(scope, ticket, Some(target.clone()), Run::Reserved)?; }
            Ok((target, None, ListenerNotices::default(), false, Vec::new(), Vec::new(), None, Vec::new(), Arc::default()))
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
        PreparationError::TriggerLlm(_) => ("sdk", Some(PreparationError::TRIGGER_LLM.into())),
        PreparationError::Invalid(field) if field == PreparationError::TRIGGER_LLM => ("sdk", Some(field.clone())),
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
        PreparationError::TriggerLlm(message) => ("sdk", Some(PreparationError::TRIGGER_LLM.into()), message),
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
    tool_alerts: Vec<String>, speech: Arc<Vec<RouteSpeech>>) -> RouteStatus {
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
        reroll_pending: false, reroll_detached: false,
        stopped: status.stopped,
        dispatch: match dispatch { DispatchState::None => RouteDispatch::None, DispatchState::Issued => RouteDispatch::Issued, DispatchState::Uncertain => RouteDispatch::Uncertain },
        output_record_keys: Vec::new(),
        output: match output { OutputState::None => RouteOutput::None, OutputState::EmptyChoices => RouteOutput::EmptyChoices,
            OutputState::Committed(_) => RouteOutput::Committed, OutputState::Unavailable => RouteOutput::Unavailable },
        cancel_decision, failure, error_info, diagnostics_available: live.is_some(), lua_request_notice: lua_notices.request,
        lua_output_notice: lua_notices.output, lua_output_trigger_notice: lua_notices.output_trigger, streaming,
        regex_timeout_notice: lua_notices.regex_timeout,
        defer_streaming_display: streaming && status.defer_streaming_display,
        ban_characterset: Vec::new(),
        message_time: streaming.then_some(status.message_time),
        process_emotions,
        stream_emotions,
        emotions,
        emotion_pending: false,
        emotion_local_embedding: false,
        image_view: false,
        tool_alerts,
        speech,
    }
}

fn report(store: &PersistentStore, ticket: &Ticket, remember: bool) -> StoreResult<(RouteStatus, bool)> {
    let scope = owner::scope(store)?;
    // A batch publishes its stream after recording its message time. Read that time after observing publication.
    let published = owner::stream_output(&scope, ticket);
    let evidence = service::owner_status(store, ticket)?;
    let execution = store.generation_execution(ticket)?;
    let (target, live, lua_notices, publishing, process_emotions, emotions, frozen, tool_alerts, speech) = known(store, &scope, ticket, remember, &evidence)?;
    let pending = publishing && evidence.status.phase.terminal();
    let current = (published.is_some() || frozen.is_some()) && store.library_identity()? == target.library_identity;
    let streaming = current && published.is_some() && !evidence.status.phase.terminal();
    let stream_emotions = if current { frozen.or_else(|| published?.emotions()) } else { None };
    let mut status = route_status(evidence, execution.as_ref(), target, live.as_ref(), streaming, lua_notices, process_emotions, emotions,
        stream_emotions, tool_alerts, speech);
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
fn read(store: &mut PersistentStore, ticket: &Ticket) -> StoreResult<(RouteStatus, bool)> {
    match service::resolve_owner(store, ticket) {
        Ok(_) | Err(StoreError::CommitBusy) => {}
        Err(error) => return Err(error),
    }
    report(store, ticket, true)
}

async fn read_published<R: Runtime>(app: &AppHandle<R>, ticket: &Ticket) -> StoreResult<RouteStatus> {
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
        GenerationError::Preparation(PreparationError::TriggerLlm(_)) => Err(invalid(PreparationError::TRIGGER_LLM)),
        GenerationError::Preparation(PreparationError::ContextLimit) => Err(invalid("context-limit")),
        GenerationError::Preparation(PreparationError::Inlay(_)) => Err(invalid("inlay-read")),
        GenerationError::Preparation(PreparationError::Memory(_) | PreparationError::MemoryFailed) => Err(invalid("memory")),
        GenerationError::Preparation(PreparationError::Plugin { .. } | PreparationError::PluginFailed(_)) => Err(invalid("plugin")),
        GenerationError::Store(error) => Err(error),
    }
}

pub(crate) async fn reserve<R: Runtime>(app: AppHandle<R>, request: ReserveRequest) -> StoreResult<Reservation> {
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
    progress: Option<owner::HypaProgressSink>) -> StoreResult<RouteStatus> {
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
        tokio::spawn(supervise(app.clone(), ticket.clone(), host, claim, handoff, caller.detached.clone()));
        caller.attend().await?;
        #[cfg(test)]
        accepted_pause(&ticket).await;
    }
    read_published(&app, &ticket).await
}

#[cfg(test)]
pub(crate) async fn cancel<R: Runtime>(app: AppHandle<R>, ticket: Ticket, reason: CancelReason) -> StoreResult<RouteStatus> {
    cancel_with_policy(app, ticket, reason, false).await
}

pub(super) async fn cancel_with_policy<R: Runtime>(app: AppHandle<R>, ticket: Ticket, reason: CancelReason, before_reply: bool)
    -> StoreResult<RouteStatus> {
    let requested = ticket.clone();
    #[cfg(all(test, target_os = "windows"))]
    let observation = crate::ollama_ui_verification::controller::capture(&app, &ticket);
    let renderer = app.clone();
    let signalled = blocking(&app, move |store| {
        let mut request = || if before_reply && reason == CancelReason::User {
            service::cancel_before_reply(store, &requested)
        } else {
            service::cancel_generation_for(store, &requested, reason).map(Some)
        };
        #[cfg(all(test, target_os = "windows"))]
        let status = crate::ollama_ui_verification::adapters::cancel_scope(observation, &mut request)?;
        #[cfg(not(all(test, target_os = "windows")))]
        let status = request()?;
        let Some(status) = status else { return Ok(false) };
        // Stop can reach the store just after Normal, before the page has seen the terminal reply.
        if reason == CancelReason::User && status.phase.terminal() && store.generation_reroll_pending(&requested)? {
            if let Some(document) = copy_document(&renderer.state::<PersistentStoreState>())?.filter(|id| !id.is_empty()) {
                if !store.generation_reroll_detached(&requested, &document)? {
                    store.generation_finish_reroll(&requested, RerollAction::Release, &document)?;
                }
            }
        }
        if status.phase.terminal() || reason != CancelReason::User {
            let scope = owner::scope(store)?;
            if let Some(operation) = registry().find(&scope, &requested) {
                if status.phase.terminal() && operation.run == Run::Reserved { operation.close_host_ports(); }
                let finish = reason == CancelReason::User && operation.emotion_view.as_ref()
                    .is_some_and(|view| view.embedding && view.active.is_some());
                if !finish {
                    operation.renderer_reset.store(true, Ordering::Release);
                    operation.emotion_view = None;
                }
            }
        }
        Ok(true)
    }).await?;
    if !signalled {
        return wait_for_publication(&app, &ticket, |store, ticket| report(store, ticket, false)).await;
    }
    changed();
    read_published(&app, &ticket).await
}

// The primary can update the target. Pin its metadata only after verifying the committed reply.
fn image_settings(snapshot: &super::inputs::PreparationSnapshot) -> StoreResult<(String, String)> {
    let target = (&snapshot.history.character, &snapshot.history.conversation);
    Ok((super::image_view::settings(snapshot)?, risunest_sync_wire::hash(&serde_json::to_vec(&target)?)))
}

fn image_check<R: Runtime>(app: AppHandle<R>, ticket: Ticket, settings: (String, String), reset: Arc<AtomicBool>) -> super::emotion::CheckImage {
    Arc::new(move || {
        let (app, ticket, settings, reset) = (app.clone(), ticket.clone(), settings.clone(), reset.clone());
        Box::pin(async move {
            let current = blocking(&app, move |store| {
                let Some((snapshot, _)) = store.generation_image_chat(&ticket, false)? else { return Ok(false) };
                Ok(image_settings(&snapshot)? == settings)
            }).await;
            matches!(current, Ok(true)) && !reset.load(Ordering::Acquire)
        })
    })
}

struct EmotionClaim { scope: String, ticket: Ticket, id: u64 }

impl Drop for EmotionClaim {
    fn drop(&mut self) {
        update_operation(&self.scope, &self.ticket, self.id, |operation| {
            operation.emotion_view = None;
            false
        });
    }
}

// Claim before doing any work. A lost IPC reply, a later status read or another execute on this
// ticket cannot repeat an auxiliary effect. The primary journal is already settled.
pub(super) async fn emotion<R: Runtime>(app: AppHandle<R>, ticket: Ticket, recent_emotions: Option<Vec<String>>)
    -> StoreResult<super::emotion::Outcome> {
    use super::emotion::Outcome;
    let claimed = blocking(&app, move |store| {
        let scope = owner::scope(store)?;
        let library = store.library_identity()?;
        let completed = match store.generation_status(&ticket) {
            Ok(status) => status.phase == Phase::Completed && !status.pending_commit,
            Err(error) if ticket_gone(&error) => false,
            Err(error) => return Err(error),
        };
        let mut registry = registry();
        let Some(operation) = registry.find(&scope, &ticket).filter(|op| op.diagnostic_ready) else { return Ok(None) };
        let Some(view) = operation.emotion_view.as_mut().filter(|view| view.pending.is_some()) else { return Ok(None) };
        let Some(recent) = recent_emotions.filter(|_| completed && !operation.renderer_reset.load(Ordering::Acquire)
            && operation.target.as_ref().is_some_and(|target| target.library_identity == library)) else {
            operation.emotion_view = None;
            return Ok(None);
        };
        let Ok(work) = super::preparation_owner::admit(Arc::new(())) else {
            operation.emotion_view = None;
            return Err(invalid("emotion-admission"));
        };
        let mut pending = view.pending.take().expect("unclaimed emotion");
        view.active = Some(work.cancel().clone());
        let claim = EmotionClaim { scope, ticket, id: operation.claim_id };
        let reset = operation.renderer_reset.clone();
        let port = view.port.clone();
        drop(registry);
        let settings = if pending.image() {
            let Some((mut snapshot, chat)) = store.generation_image_chat(&claim.ticket, true)? else { return Ok(None) };
            let (settings, target) = image_settings(&snapshot)?;
            if !pending.set_image_chat(&mut snapshot, chat, &settings) { return Ok(None); }
            Some((settings, target))
        } else { None };
        Ok(Some((claim, pending, work, reset, port, recent, settings)))
    }).await?;
    let Some((claim, mut pending, work, reset, port, recent, settings)) = claimed else { return Ok(Outcome::cancelled()) };
    if reset.load(Ordering::Acquire) || work.cancel().is_cancelled() { return Ok(Outcome::cancelled()); }
    let check = settings.map(|settings| image_check(app.clone(), claim.ticket.clone(), settings, reset.clone()));
    if let Some(check) = &check { pending.set_image_check(check.clone()); }
    let mut running = Box::pin(pending.run(&recent, &work, NativeCache::for_app(app.clone()), port.as_deref()));
    let result = loop {
        tokio::select! {
            result = &mut running => break result,
            _ = tokio::time::sleep(MAINTENANCE_POLL) => {
                if reset.load(Ordering::Acquire) { work.cancel().cancel(); }
            }
        }
    };
    if reset.load(Ordering::Acquire) || work.cancel().is_cancelled() { return Ok(Outcome::cancelled()); }
    if let Some(check) = check {
        if !check().await || work.cancel().is_cancelled() { return Ok(Outcome::cancelled()); }
    }
    Ok(Outcome::finish(result))
}

pub(crate) async fn host_exchange<R: Runtime>(app: AppHandle<R>, ticket: Ticket, consumer: String, serve: bool,
    holding: Option<DecimalU64>, answer: Option<HostAnswerPart>, wait_ms: Option<u64>) -> StoreResult<HostExchange> {
    exchange_port(app, ticket, consumer, serve, holding, answer, wait_ms, ExchangeLane::Plugin).await
}

pub(crate) async fn request_patch<R: Runtime>(app: AppHandle<R>, ticket: Ticket, consumer: String,
    holding: DecimalU64, patch: GenerationRequestPatch) -> StoreResult<i64> {
    let consumer = host_consumer(&consumer)?;
    blocking(&app, move |store| {
        let scope = owner::scope(store)?;
        let port = registry().find(&scope, &ticket).filter(|operation| operation.run == Run::Running)
            .and_then(|operation| operation.host_port.clone()).ok_or_else(|| invalid("request-patch-call"))?;
        let execution = store.generation_execution(&ticket)?.ok_or_else(|| invalid("stale-lifecycle"))?;
        let owner = owner::request_patch_owner(&scope, &ticket, &execution.lifecycle_id)?;
        if port.authorizes_request_patch(consumer, holding.0) {
            return store.generation_request_patch(&owner, patch);
        }
        let variables = port.script_variables(consumer, holding.0).ok_or_else(|| invalid("request-patch-call"))?;
        let mut variables = variables.lock();
        store.generation_script_patch(&owner, patch, &mut variables)
    }).await
}

pub(crate) async fn preparation_host_exchange<R: Runtime>(app: AppHandle<R>, ticket: Ticket, consumer: String, serve: bool,
    holding: Option<DecimalU64>, answer: Option<HostAnswerPart>, wait_ms: Option<u64>) -> StoreResult<HostExchange> {
    exchange_port(app, ticket, consumer, serve, holding, answer, wait_ms, ExchangeLane::Preparation).await
}

pub(super) async fn emotion_host_exchange<R: Runtime>(app: AppHandle<R>, ticket: Ticket, consumer: String, serve: bool,
    holding: Option<DecimalU64>, answer: Option<HostAnswerPart>, wait_ms: Option<u64>) -> StoreResult<HostExchange> {
    exchange_port(app, ticket, consumer, serve, holding, answer, wait_ms, ExchangeLane::Emotion).await
}

pub(crate) async fn release_preparation_host<R: Runtime>(app: AppHandle<R>, ticket: Ticket, consumer: String) -> StoreResult<HostExchange> {
    exchange_port(app, ticket, consumer, false, None, None, None, ExchangeLane::ReleasePreparation).await
}

pub(crate) async fn update_preparation_bans<R: Runtime>(app: AppHandle<R>, ticket: Ticket, consumer: String, bans: Vec<String>) -> StoreResult<HostExchange> {
    exchange_bans(app, ticket, consumer, Some(bans)).await
}

pub(crate) async fn release_ban_updates<R: Runtime>(app: AppHandle<R>, ticket: Ticket, consumer: String) -> StoreResult<HostExchange> {
    exchange_bans(app, ticket, consumer, None).await
}

// This lane never claims a plugin or embedding call. Edits can arrive before execute subscribes.
async fn exchange_bans<R: Runtime>(app: AppHandle<R>, ticket: Ticket, consumer: String, bans: Option<Vec<String>>) -> StoreResult<HostExchange> {
    host_consumer(&consumer)?;
    blocking(&app, move |store| {
        let scope = owner::scope(store)?;
        let library = store.library_identity()?;
        let status = store.generation_status(&ticket)?;
        if status.phase.terminal() || status.preparation_ready { return Ok(HostExchange::Closed); }
        let compiled = bans.map(|names| aux_request::BannedScripts::from_names(&names).map(|patterns| (names, patterns)))
            .transpose().map_err(|_| invalid("banCharacterset"))?;
        #[cfg(test)]
        super::commands_tests::ban_edit_pause(&ticket);
        let mut registry = registry();
        let operation = registry.find(&scope, &ticket).ok_or_else(|| invalid("expired-ticket"))?;
        let Some(slot) = &mut operation.ban_updates else { return Ok(HostExchange::Closed) };
        let Some(updates) = &slot.updates else { return Ok(HostExchange::Closed) };
        if operation.target.as_ref().is_none_or(|target| target.library_identity != library) {
            // The old library cannot receive another edit or wait for the new page to remove a ban.
            owner::signal_preparing_page_loss(&scope, &ticket);
            slot.updates = None;
            return Ok(HostExchange::Closed);
        }
        if let Some((names, compiled)) = compiled {
            if slot.renderer_reset.load(Ordering::Acquire) { return Ok(HostExchange::Closed); }
            if let Some(active) = &mut operation.active_bans { *active = names; }
            updates.send_replace(Some(Arc::new(compiled)));
            return Ok(HostExchange::Idle);
        }
        if status.phase == Phase::Reserved {
            store.generation_cancel_for(&ticket, CancelReason::Authority)?;
        }
        // MiniLM has its own lost-host result. A settings release ends only an auxiliary call.
        slot.updates = None;
        Ok(HostExchange::Closed)
    }).await
}

fn host_consumer(consumer: &str) -> StoreResult<uuid::Uuid> {
    uuid::Uuid::parse_str(consumer).ok().filter(|_| consumer.len() == 36).ok_or_else(|| invalid("host-consumer"))
}

#[derive(Clone, Copy)]
enum ExchangeLane { Plugin, Preparation, ReleasePreparation, Emotion }

async fn exchange_port<R: Runtime>(app: AppHandle<R>, ticket: Ticket, consumer: String, serve: bool,
    holding: Option<DecimalU64>, answer: Option<HostAnswerPart>, wait_ms: Option<u64>, lane: ExchangeLane) -> StoreResult<HostExchange> {
    let consumer = host_consumer(&consumer)?;
    let port = blocking(&app, move |store| {
        let scope = owner::scope(store)?;
        let entry = registry().find(&scope, &ticket).map(|operation| {
            let port = match lane {
                ExchangeLane::Plugin => operation.host_port.as_ref(),
                ExchangeLane::Emotion => operation.emotion_view.as_ref()
                    .filter(|_| !operation.renderer_reset.load(Ordering::Acquire)).and_then(|view| view.port.as_ref()),
                ExchangeLane::Preparation | ExchangeLane::ReleasePreparation =>
                    operation.preparation_host_port.as_ref().filter(|slot| slot.renderer_live()).map(|slot| &slot.port),
            };
            port.map(|port| (port.clone(), operation.target.as_ref().map(|target| target.library_identity.clone())))
        });
        let Some(entry) = entry else {
            // A record retained solely for recovery or proof cannot start a new host exchange.
            store.generation_status(&ticket)?;
            return Err(invalid("expired-ticket"));
        };
        let Some((port, target_library)) = entry else { return Ok(None) };
        // A document following the new library cannot take the old library's pending payload.
        if target_library != Some(store.library_identity()?) {
            port.close();
            return Ok(None);
        }
        Ok(Some(port))
    }).await?;
    let Some(port) = port else { return Ok(HostExchange::Closed) };
    if matches!(lane, ExchangeLane::ReleasePreparation) {
        port.close();
        return Ok(HostExchange::Closed);
    }
    let wait = Duration::from_millis(wait_ms.unwrap_or(0).min(MAX_STATUS_WAIT_MS));
    port.exchange(consumer, serve, holding, answer, wait).await.map_err(|_| invalid("host-consumer-limit"))
}

pub(crate) async fn status<R: Runtime>(app: AppHandle<R>, ticket: Ticket, wait_ms: Option<u64>) -> StoreResult<RouteStatus> {
    status_after(app, ticket, wait_ms, None).await
}

pub(crate) struct DeliveredReply {
    pub(crate) replace_tail: bool,
    pub(crate) text: Arc<str>,
    pub(crate) time: u64,
}

pub(crate) fn delivered_reply(store: &PersistentStore, ticket: &Ticket, sequence: DecimalU64,
    character_id: &str, conversation_id: &str, chat_id: &str) -> StoreResult<Option<DeliveredReply>> {
    let scope = owner::scope(store)?;
    let Some(live) = owner::stream_output(&scope, ticket) else { return Ok(None) };
    let registered = registry().find(&scope, ticket).and_then(|operation| operation.target.clone());
    let target = match registered {
        Some(target) => target,
        None => {
            let Target { character_id, conversation_id, library_identity, .. } = store.generation_target(ticket)?;
            TargetIds { character_id, conversation_id, library_identity }
        }
    };
    if target.character_id != character_id || target.conversation_id != conversation_id
        || target.library_identity != store.library_identity()? { return Ok(None); }
    let status = store.generation_status(ticket)?;
    let tail = streamed_tail_id(&status);
    if status.phase != Phase::Running || status.defer_streaming_display || tail.unwrap_or(&status.message_id) != chat_id { return Ok(None); }
    Ok(owner::delivered_text(&scope, ticket, &live, sequence.0).map(|text| DeliveredReply {
        text, time: status.message_time, replace_tail: tail.is_some(),
    }))
}

pub(crate) async fn stream<R: Runtime>(app: AppHandle<R>, ticket: Ticket, have: Option<DecimalU64>, wait_ms: Option<u64>,
    seen_emotions: Option<u64>) -> StoreResult<StreamUpdate> {
    let selected = blocking_renderer(&app, move |store| {
        let scope = owner::scope(store)?;
        let Some(live) = owner::stream_output(&scope, &ticket) else {
            store.generation_status(&ticket)?;
            return Ok(None);
        };
        let registered = registry().find(&scope, &ticket).and_then(|operation| operation.target.as_ref())
            .map(|target| target.library_identity.clone());
        let library = match registered {
            Some(library) => library,
            None => store.generation_target(&ticket)?.library_identity,
        };
        Ok((store.library_identity()? == library).then_some((live, scope, library)))
    }).await?;
    let Some((live, scope, library)) = selected else { return Ok(StreamUpdate::closed()) };
    let wait = Duration::from_millis(wait_ms.unwrap_or(0).min(MAX_STATUS_WAIT_MS));
    let update = live.read(have.map(|value| value.0), wait, seen_emotions).await;
    // The store can be replaced after the lookup. Recheck its identity before releasing the reply.
    if !blocking_renderer(&app, move |store| Ok(owner::scope(store)? == scope && store.library_identity()? == library)).await? {
        return Ok(StreamUpdate::closed());
    }
    Ok(update)
}

pub(crate) async fn status_after<R: Runtime>(app: AppHandle<R>, ticket: Ticket, wait_ms: Option<u64>, after: Option<StatusObservation>) -> StoreResult<RouteStatus> {
    let wait = Duration::from_millis(wait_ms.unwrap_or(0).min(MAX_STATUS_WAIT_MS));
    let deadline = tokio::time::Instant::now() + wait;
    let mut updates = changes().subscribe();
    let first = read_published(&app, &ticket).await?;
    let status_changed = after.is_some_and(|after| {
        let mut observed = StatusObservation::from(&first);
        if after.streaming.is_none() { observed.streaming = None; }
        after != observed
    });
    if wait.is_zero() || first.phase.terminal() || status_changed { return Ok(first); }
    #[cfg(test)]
    status_waiting(&ticket);
    loop {
        if tokio::time::timeout_at(deadline, updates.changed()).await.is_err() {
            return read_published(&app, &ticket).await;
        }
        let latest = read_published(&app, &ticket).await?;
        if latest != first { return Ok(latest); }
    }
}

pub(crate) async fn active<R: Runtime>(app: AppHandle<R>) -> StoreResult<Vec<RouteStatus>> {
    let (records, scope, library) = blocking(&app, move |store| {
        let library = store.library_identity()?;
        let records = service::active_generations(store)?.into_iter()
            .filter(|record| record.library_identity == library && record.phase != Phase::Reserved).collect::<Vec<_>>();
        Ok((records, owner::scope(store)?, library))
    }).await?;
    let mut statuses = Vec::new();
    for record in records {
        let running = record.phase == Phase::Running;
        // The renderer installs its guard before status can turn a foreign checkpoint into a library write.
        // A lost active-list response can then be retried without losing a newly committed row.
        let renderer = app.clone();
        let result = wait_for_publication(&app, &record.ticket, move |store, ticket| {
            let (mut status, publishing) = if running || store.generation_reroll_pending(ticket)? {
                report(store, ticket, false)?
            } else { read(store, ticket)? };
            if status.reroll_pending {
                if store.generation_target(ticket)?.binding_authority != store.lww_binding_authority()? {
                    return Err(invalid("stale-reroll"));
                }
                let document = copy_document(&renderer.state::<PersistentStoreState>())?
                    .filter(|id| !id.is_empty()).ok_or_else(|| invalid("store-unavailable"))?;
                status.reroll_detached = store.generation_reroll_detached(ticket, &document)?;
            }
            if !publishing {
                // Preparation can outlive its renderer. Hold its record fields until dispatch too.
                status.output_record_keys = if status.phase == Phase::Running && status.dispatch == RouteDispatch::None {
                    store.generation_record_units(ticket)?
                } else {
                    store.generation_output_record_units(ticket)?
                };
            }
            Ok((status, publishing))
        }).await;
        match result {
            // A send that settled during the listing may have committed only effects, including a tool call.
            Ok(mut status) if status.phase == Phase::Running || status.pending_commit || status.reroll_pending
                || (running && status.committed_revision.is_some()) => {
                if status.phase == Phase::Running && !status.streaming && status.cancel_decision.is_none() && status.output == RouteOutput::None {
                    if let Some(operation) = registry().find(&scope, &status.ticket) {
                        status.ban_characterset = operation.active_bans.clone().unwrap_or_default();
                    }
                }
                statuses.push(status);
            }
            Ok(_) => {}
            Err(error) if ticket_gone(&error) || is_code(&error, "stale-reroll") => {}
            Err(error) => return Err(error),
        }
    }
    if !statuses.is_empty() && !blocking(&app, move |store| Ok(owner::scope(store)? == scope && store.library_identity()? == library)).await? {
        statuses.clear();
    }
    Ok(statuses)
}

pub(crate) async fn finish_reroll<R: Runtime>(app: AppHandle<R>, request: FinishRerollRequest) -> StoreResult<FinishRerollResult> {
    let epoch = app.state::<PersistentStoreState>().renderer_dispatch_epoch()?;
    let result = tokio::task::spawn_blocking(move || {
        let FinishRerollRequest { ticket, document, action } = request;
        let state = app.state::<PersistentStoreState>();
        let permit = state.admit_renderer_operation_dispatched_at(epoch)?;
        let mut store = state.open_admitted_native_job_store(&permit)?;
        let target = store.generation_target(&ticket)?;
        if target.library_identity != store.library_identity()? || target.binding_authority != store.lww_binding_authority()? {
            return Err(invalid("stale-target"));
        }
        if document.is_empty() || copy_document(&state)?.as_deref() != Some(document.as_str()) {
            return Err(invalid("renderer-document"));
        }
        let (revision, retained) = match store.generation_finish_reroll(&ticket, action, &document)? {
            RerollDisposition::Pending => return Ok(FinishRerollResult::Pending),
            RerollDisposition::Released => return Ok(FinishRerollResult::Released),
            RerollDisposition::Issued { .. } => return Err(StoreError::CommitBusy),
            RerollDisposition::Projected(receipt) => (receipt.revision, false),
            RerollDisposition::Retained(receipt) => (receipt.revision, true),
        };
        let Target { character_id, conversation_id, .. } = target;
        let key = |parts: &[&str]| UnitKey::new(parts).map(|key| key.as_str().to_owned()).map_err(|_| invalid("unit-key"));
        let recovery = key(&["conversation", &character_id, &conversation_id, "rerollRecovery"])?;
        if retained {
            Ok(FinishRerollResult::Retained { revision, character_id, conversation_id, affected_unit_keys: vec![recovery] })
        } else {
            let messages = key(&["messages", &character_id, &conversation_id])?;
            Ok(FinishRerollResult::Projected { revision, character_id, conversation_id, affected_unit_keys: vec![messages, recovery] })
        }
    }).await.unwrap_or_else(|_| Err(invalid("worker-stopped")));
    changed();
    result
}

// Leases belong to the renderer's own store, so the witness and the projection read that store, not a job store.
fn with_renderer_store<R: Runtime, T>(app: &AppHandle<R>, work: impl FnOnce(&PersistentStore) -> StoreResult<T>) -> StoreResult<T> {
    with_store_if_ready(&app.state::<PersistentStoreState>(), work)?.ok_or_else(|| invalid("store-unavailable"))
}

async fn blocking_renderer<R: Runtime, T: Send + 'static>(app: &AppHandle<R>, work: impl FnOnce(&PersistentStore) -> StoreResult<T> + Send + 'static) -> StoreResult<T> {
    let app = app.clone();
    tokio::task::spawn_blocking(move || with_renderer_store(&app, work)).await.unwrap_or_else(|_| Err(invalid("worker-stopped")))
}

pub(crate) async fn capture_witness<R: Runtime>(app: AppHandle<R>, ticket: Ticket, original: Lease, indices: Vec<usize>) -> StoreResult<Witness> {
    tokio::task::spawn_blocking(move || with_renderer_store(&app, |store| {
        service::capture_normalization_witness(store, &ticket, &original.into(), &indices).map(Witness::from)
    })).await.unwrap_or_else(|_| Err(invalid("worker-stopped")))
}

fn normalization_receipt_proof(receipt: &NormalizationReceipt) -> NormalizationReceiptProof {
    NormalizationReceiptProof { request_id: receipt.request_id.clone(), intent_digest: receipt.intent_digest.clone(), receipt_revision: receipt.receipt_revision }
}

fn output_receipt_proof(receipt: &OutputReceipt) -> OutputReceiptProof {
    OutputReceiptProof { request_id: receipt.request_id.clone(), intent_digest: receipt.intent_digest.clone(), receipt_revision: receipt.receipt_revision,
        source_sequence: DecimalU64(receipt.source_sequence), output_hash: receipt.output_hash.clone() }
}

fn id_delta(row: &NormalizedResidentRow) -> IdDelta {
    IdDelta { original_index: row.original_index, current_index: row.current_index, original_row_hash: row.original_row_hash.clone(),
        original_id_state: (&row.original_id_state).into(), assigned_id: row.assigned_id.clone() }
}

pub(crate) async fn proof<R: Runtime>(app: AppHandle<R>, ticket: Ticket, normalization: Option<NormalizationInput>) -> StoreResult<Proof> {
    let mut updates = changes().subscribe();
    let (status, normalization_evidence, output, effects, revision) = loop {
        let read_ticket = ticket.clone();
        let ((status, publishing), normalization, output, effects, revision) = blocking(&app, move |store| {
            let (mut status, publishing) = read(store, &read_ticket)?;
            if !status.phase.terminal() && status.dispatch == RouteDispatch::Issued {
                status.output_record_keys = store.generation_output_record_units(&read_ticket)?;
            }
            let normalization = service::resolve_normalization(store, &read_ticket)?.evidence;
            let output = service::owner_status(store, &read_ticket)?.output;
            let effects = store.generation_effects_evidence(&read_ticket)?;
            Ok(((status, publishing), normalization, output, effects, store.revision()?))
        }).await?;
        if !publishing {
            break (status, normalization, output, effects.ok_or_else(|| invalid("proof-unavailable"))?, revision);
        }
        #[cfg(test)]
        publication_observed(&ticket);
        let _ = updates.changed().await;
    };
    let at = if status.phase.terminal() { phase_name(&status.phase) }
        else if status.dispatch == RouteDispatch::Issued { "issued" }
        else { return Err(invalid("proof-unavailable")) };
    let mapping = match normalization {
        Some(NormalizationInput { witness, original, current }) => {
            let (ticket, witness) = (ticket.clone(), NormalizationWitness::from(witness));
            let app = app.clone();
            Some(tokio::task::spawn_blocking(move || with_renderer_store(&app, |store| {
                service::project_normalization(store, &ticket, &witness, &original.into(), &current.into())
            })).await.unwrap_or_else(|_| Err(invalid("worker-stopped")))?.mapping)
        }
        None => None,
    };
    let messages = UnitKey::new(&["messages", status.character_id.as_str(), status.conversation_id.as_str()]).map_err(|_| invalid("unit-key"))?.as_str().to_owned();
    let mut affected_unit_keys = effects.affected_unit_keys;
    let (normalization_receipt, id_deltas, mapping_unavailable) = match &normalization_evidence {
        NormalizationEvidence::NoIdEffects => (None, Some(Vec::new()), false),
        NormalizationEvidence::Verified(receipt) => {
            if !affected_unit_keys.contains(&messages) { affected_unit_keys.push(messages.clone()); }
            match &mapping {
                Some(NormalizationMapping::Mapped(projection)) => (Some(normalization_receipt_proof(receipt)), Some(projection.rows.iter().map(id_delta).collect()), false),
                Some(NormalizationMapping::NoIdEffects) => (Some(normalization_receipt_proof(receipt)), Some(Vec::new()), false),
                Some(NormalizationMapping::Unavailable(_)) | None => (Some(normalization_receipt_proof(receipt)), None, true),
            }
        }
        // Effects that cannot be certified here still name their unit, so adoption refreshes it.
        NormalizationEvidence::Recorded(_) | NormalizationEvidence::Pending | NormalizationEvidence::Unknown => {
            if !affected_unit_keys.contains(&messages) { affected_unit_keys.push(messages.clone()); }
            (None, None, true)
        }
    };
    let output_receipt = match &output { OutputState::Committed(receipt) => Some(output_receipt_proof(receipt)), _ => None };
    if !matches!(output, OutputState::None) {
        if !affected_unit_keys.contains(&messages) { affected_unit_keys.push(messages); }
        for field in ["scriptstate", "note"] {
            let key = UnitKey::new(&["conversation", &status.character_id, &status.conversation_id, field])
                .map_err(|_| invalid("unit-key"))?;
            if !affected_unit_keys.iter().any(|affected| affected == key.as_str()) {
                affected_unit_keys.push(key.as_str().to_owned());
            }
        }
    }
    Ok(Proof {
        ticket, revision, at, affected_unit_keys, output_record_keys: status.output_record_keys,
        output_message_id: output_receipt.as_ref().map(|_| status.message_id.clone()),
        failed_with_output: status.phase == Phase::Failed && output_receipt.is_some(),
        receipts: ProofReceipts {
            normalization: normalization_receipt,
            effects: effects.receipts.into_iter().map(|receipt| serde_json::json!({
                "requestId": receipt.request_id, "intentDigest": receipt.digest, "receiptRevision": receipt.revision,
            })).collect(),
            output: output_receipt,
        },
        id_deltas, mapping_unavailable,
    })
}

// ---- Owner supervision ----

fn finish(claim: &RunClaim, diagnostic: Option<LiveDiagnostic>) {
    update_operation(&claim.scope, &claim.ticket, claim.id, |operation| {
        operation.run = Run::Finished;
        operation.diagnostic_ready = true;
        operation.close_host_ports();
        if diagnostic.is_some() { operation.diagnostic = diagnostic; }
        true
    });
}

// Admission is closed during maintenance, so the live owner hears the signal before any store attempt and the
// decision is persisted once admission reopens.
async fn cancel_for_maintenance<R: Runtime>(app: &AppHandle<R>, scope: &str, ticket: &Ticket) {
    owner::signal(scope, ticket, CancelReason::Lifecycle);
    let ticket = ticket.clone();
    let _ = blocking(app, move |store| service::cancel_generation_for(store, &ticket, CancelReason::Lifecycle)).await;
    changed();
}

async fn settle_later<R: Runtime>(app: &AppHandle<R>, ticket: &Ticket, lifecycle: bool) {
    let mut delay = Duration::from_millis(100);
    let mut attempts = 0;
    while attempts < SETTLE_ATTEMPTS {
        let ticket = ticket.clone();
        let result = blocking(app, move |store| if lifecycle {
            service::cancel_generation_for(store, &ticket, CancelReason::Lifecycle)
        } else {
            service::resolve_owner(store, &ticket)
        }).await;
        changed();
        match result {
            Ok(status) if status.phase.terminal() => return,
            Err(error) if ticket_gone(&error) => return,
            // A receive without its connection lasts until the next one, and the reply waits for it here.
            Err(StoreError::CommitBusy) => {}
            _ => attempts += 1,
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(Duration::from_secs(5));
    }
}

// Publication precedes every terminal status a reader can observe for this claim.
async fn publish(claim: &RunClaim, diagnostic: Option<LiveDiagnostic>) {
    #[cfg(test)]
    publication_pause(&claim.ticket).await;
    update_operation(&claim.scope, &claim.ticket, claim.id, |operation| {
        operation.diagnostic = diagnostic;
        operation.diagnostic_ready = true;
        true
    });
}

// Device maintenance or an abandoning caller stops a preparation before its handoff. The live hard control hears it
// first; a signal that found no lifecycle is repeated, since begin may still be registering one. A lifecycle its
// driver already dropped is not signalled, so a stop it never heard leaves its recovery alone.
#[derive(Default)]
struct Stop { lifecycle: bool, abandoned: bool, heard: bool }

impl Stop {
    fn observe(&mut self, maintenance: &AtomicBool, handoff: &watch::Sender<Handoff>, scope: &str, ticket: &Ticket) {
        self.lifecycle |= maintenance.load(Ordering::Acquire);
        self.abandoned |= matches!(*handoff.borrow(), Handoff::Abandoned);
        if self.requested() && !self.heard {
            self.heard = owner::signal_live(scope, ticket, CancelReason::Lifecycle) != owner::Presence::Absent;
        }
    }

    fn requested(&self) -> bool { self.lifecycle || self.abandoned }
}

// A begin that never entered the store, or a record left with no owner or lifecycle once settled, started nothing.
// `None` is a read that failed, which decides nothing.
async fn absent<R: Runtime>(app: &AppHandle<R>, scope: &str, ticket: &Ticket, entered: &AtomicBool) -> Option<bool> {
    if !entered.load(Ordering::Acquire) { return Some(true); }
    let (scope, requested) = (scope.to_owned(), ticket.clone());
    let read = blocking(app, move |store| {
        #[cfg(test)]
        if absence_read_fails(&requested) { return Err(invalid("synthetic-absence-read")); }
        service::resolve_owner(store, &requested)?;
        Ok(store.generation_status(&requested)?.phase == Phase::Reserved && store.generation_preparing(&requested)?.is_none()
            && store.generation_execution(&requested)?.is_none() && !owner::registered(&scope, &requested))
    }).await;
    match read {
        Ok(absent) => Some(absent),
        // An expired journal leaves no ticket to return.
        Err(error) if ticket_gone(&error) => Some(false),
        Err(_) => None,
    }
}

// Decides an absence that a failed read left open, within the settlement bound.
async fn absent_later<R: Runtime>(app: &AppHandle<R>, scope: &str, ticket: &Ticket, entered: &AtomicBool) -> bool {
    let mut delay = Duration::from_millis(100);
    for _ in 0..SETTLE_ATTEMPTS {
        tokio::time::sleep(delay).await;
        if let Some(absent) = absent(app, scope, ticket, entered).await { return absent; }
        delay = (delay * 2).min(Duration::from_secs(5));
    }
    false
}

// Ends a preparation that may have started nothing. Only an established absence (a full owner registry, closed
// admission) returns the ticket to Reserved, before the caller hears the error, so the caller can execute again or
// cancel. A failed read keeps the claim until a later read decides, so an untouched ticket is not left finished while
// its record stays Reserved.
async fn conclude_unstarted<R: Runtime>(app: &AppHandle<R>, ticket: &Ticket, entered: &AtomicBool, mut claim: RunClaim,
    release: &Release, error: StoreError, lifecycle: bool, diagnostic: Option<LiveDiagnostic>) {
    let absence = absent(app, &claim.scope, ticket, entered).await;
    if absence == Some(true) {
        claim.durable = false;
        drop(claim);
        release.release(Some(error));
        return;
    }
    release.release(Some(error));
    publish(&claim, diagnostic).await;
    if absence.is_none() && absent_later(app, &claim.scope, ticket, entered).await {
        claim.durable = false;
        return;
    }
    settle_later(app, ticket, lifecycle).await;
    finish(&claim, None);
}

// Owns the claim from before the first owned begin: preparation, maintenance, the caller handoff, the accepted owner,
// recovery and publication. A preparation that ends without a ready offer releases the caller to the stored phase.
async fn supervise<R: Runtime>(app: AppHandle<R>, ticket: Ticket, host: OwnerHost, mut claim: RunClaim,
    handoff: Arc<watch::Sender<Handoff>>, detached: Arc<AtomicBool>) {
    // Dropped on every exit, including a panic, so an attached caller is never left waiting.
    let release = Release(handoff.clone());
    let scope = claim.scope.clone();
    // Registered before begin, so maintenance that starts while a segment is admitted still reaches this owner.
    let maintenance = Arc::new(AtomicBool::new(false));
    if let Err(error) = app.state::<PersistentStoreState>().cancel_on_device_maintenance(&maintenance) {
        // Nothing began, so the ticket returns to Reserved and the caller can execute again or cancel.
        drop(claim);
        release.release(Some(error));
        return;
    }
    let entered = Arc::new(AtomicBool::new(false));
    let access: Arc<dyn OwnerStore> = Arc::new(AdmittedStore { app: app.clone(), entered: entered.clone(), #[cfg(test)] ticket: ticket.clone() });
    // A begin may be in flight from here, so only an established absence returns the ticket to Reserved.
    claim.durable = true;
    let claim_id = claim.id;
    let listener_notice = |slot: fn(&mut ListenerNotices) -> &mut Option<RequestListenerNotice>| -> RequestListenerNoticeSink {
        let (scope, ticket) = (scope.clone(), ticket.clone());
        Arc::new(move |notice| {
            update_operation(&scope, &ticket, claim_id, |operation| {
                // The initiating renderer presents one transient notice per listener phase.
                if operation.run != Run::Running { return false; }
                let slot = slot(&mut operation.lua_notices);
                if slot.is_some() { return false; }
                *slot = Some(notice);
                true
            });
        })
    };
    let host = host.with_listener_notices(
        listener_notice(|notices| &mut notices.request),
        listener_notice(|notices| &mut notices.output),
        listener_notice(|notices| &mut notices.output_trigger),
    );
    let host = host.with_regex_notice({
        let (scope, ticket) = (scope.clone(), ticket.clone());
        Arc::new(move || update_operation(&scope, &ticket, claim_id, |operation| {
            if operation.run != Run::Running || operation.lua_notices.regex_timeout { return false; }
            operation.lua_notices.regex_timeout = true;
            true
        }))
    });
    let host = host.with_process_emotions({
        let (scope, ticket) = (scope.clone(), ticket.clone());
        Arc::new(move |names| update_operation(&scope, &ticket, claim_id, |operation| {
            if operation.run == Run::Running { operation.process_emotions = names; }
            false // The preparation or terminal status already wakes readers.
        }))
    });
    let speech = {
        let (scope, ticket) = (scope.clone(), ticket.clone());
        Arc::new(move |text: String, streamed: bool| update_operation(&scope, &ticket, claim_id, |operation| {
            // A status shows it only once the reply is committed, so readers need no wake for it.
            if operation.run == Run::Running { Arc::make_mut(&mut operation.speech).push(RouteSpeech { text, streamed }); }
            false
        }))
    };
    let mut host = host.with_speech(speech).with_inlays(app.clone()).with_inlay_writer(app.clone()).with_lua_request(app.clone());
    let (embedding, plugins, mut renderer) = registry().find(&scope, &ticket).filter(|operation| operation.claim_id == claim.id)
        .map(|operation| {
            host.ban_updates = operation.ban_updates.as_ref().map(|slot| (slot.receiver.clone(), slot.renderer_reset.clone()));
            (operation.preparation_host_port.clone(), operation.host_port.clone(),
                operation.ban_updates.as_ref().map(|slot| slot.renderer_reset.clone()))
        }).unwrap_or_default();
    let live_port = embedding.as_ref().filter(|slot| slot.renderer_live()).map(|slot| slot.port.clone());
    let preparation_started = std::time::Instant::now();
    let mut preparing = tokio::spawn(service::prepare_ready_ollama_async(ticket.clone(), host, access.clone(), detached, live_port, plugins.clone()));
    let mut updates = handoff.subscribe();
    let mut stop = Stop::default();
    let joined = loop {
        if let Some(slot) = &embedding { slot.renderer_live(); }
        if let Some(port) = &plugins { port.observe_document(); }
        if renderer.as_ref().is_some_and(|reset| reset.load(Ordering::Acquire)) {
            renderer = None;
            update_operation(&scope, &ticket, claim_id, |operation| {
                // Wake any waiting auxiliary call but keep the last accepted edit for the main request.
                if let Some(slot) = &mut operation.ban_updates { slot.updates = None; }
                false
            });
        }
        stop.observe(&maintenance, &handoff, &scope, &ticket);
        tokio::select! {
            joined = &mut preparing => break joined,
            _ = updates.changed() => {}
            _ = tokio::time::sleep(MAINTENANCE_POLL) => {
                #[cfg(test)]
                maintenance_checked(&ticket);
            }
        }
    };
    let stage1 = u64::try_from(preparation_started.elapsed().as_millis()).unwrap_or(u64::MAX);
    if !matches!(&joined, Ok(Ok(ReadyPreparation::Ready(ready))) if ready.keeps_embedding_port()) {
        if let Some(slot) = embedding { slot.port.close(); }
    }
    #[cfg(test)]
    join_pause(&ticket).await;
    stop.observe(&maintenance, &handoff, &scope, &ticket);
    let (source, joined, diagnostic) = match joined {
        Ok(Ok(ReadyPreparation::Ready(mut ready))) => {
            // An edit can read the preparing status before promotion and publish afterwards.
            // Take its final value under the same registry lock that acknowledges edits.
            update_operation(&scope, &ticket, claim_id, |operation| {
                if let Some(slot) = operation.ban_updates.take() {
                    ready.apply_ban_updates(Some(&slot.receiver));
                }
                false
            });
            // Offered only to an attached caller; nothing dispatches before it accepts.
            let offered = handoff.send_if_modified(|state| {
                if !matches!(state, Handoff::Attached) { return false; }
                *state = Handoff::Offered;
                true
            });
            let accepted = offered && loop {
                let decided = match &*updates.borrow_and_update() { Handoff::Accepted => Some(true), Handoff::Abandoned => Some(false), _ => None };
                if let Some(accepted) = decided { break accepted; }
                stop.observe(&maintenance, &handoff, &scope, &ticket);
                tokio::select! {
                    _ = updates.changed() => {}
                    _ = tokio::time::sleep(MAINTENANCE_POLL) => {}
                }
            };
            if accepted { return supervise_ready(app, ticket, ready, access, maintenance, stop.lifecycle, claim, stage1).await; }
            // An abandoned offer never dispatches; recovery settles the dropped lifecycle as a cancellation.
            stop.observe(&maintenance, &handoff, &scope, &ticket);
            drop(ready);
            publish(&claim, None).await;
            settle_later(&app, &ticket, stop.lifecycle).await;
            finish(&claim, None);
            return;
        }
        Ok(Ok(result @ (ReadyPreparation::Existing(_) | ReadyPreparation::Failed { .. }))) => {
            let (status, diagnostic) = match result {
                ReadyPreparation::Existing(status) => (status, None),
                ReadyPreparation::Failed { status, error } => (status, preparation_live_diagnostic(Some(error))),
                ReadyPreparation::Ready(_) => unreachable!(),
            };
            if status.phase == Phase::Reserved {
                // Begin found the caller gone before its lifecycle could hear the signal. A caller still attached is told
                // so, since a Reserved success would leave it waiting for a phase that never comes.
                return conclude_unstarted(&app, &ticket, &entered, claim, &release, invalid("preparation-not-started"), stop.lifecycle, None).await;
            }
            // The caller reads the stored phase, so an interrupted preparation is never reported as failed.
            release.release(None);
            publish(&claim, diagnostic).await;
            if !status.phase.terminal() || status.pending_commit { settle_later(&app, &ticket, stop.lifecycle).await; }
            finish(&claim, None);
            return;
        }
        Ok(Err(error)) => (error.source, true, preparation_live_diagnostic(error.diagnostic)),
        // A panicked driver may leave segment work behind, so its lifecycle stays a generic recovery obligation.
        Err(_) => (invalid("preparation-stopped"), false, None),
    };
    // A joined driver holds no work, so a stop its live lifecycle heard settles as that cancellation, not as a loss. Only
    // a live lifecycle is signalled, so a stop first seen once it was gone leaves the loss to recovery, and the stop
    // the lifecycle heard is already recorded for it.
    if joined && stop.requested() { owner::retain_joined_preparing_hard(&scope, &ticket); }
    #[cfg(test)]
    preparation_pause(&ticket, true).await;
    conclude_unstarted(&app, &ticket, &entered, claim, &release, source, false, diagnostic).await;
}

#[cfg(test)]
pub(super) struct OpenAiTestUrl(pub String);

async fn supervise_ready<R: Runtime>(app: AppHandle<R>, ticket: Ticket, mut ready: ReadyOllama, access: Arc<dyn OwnerStore>,
    maintenance: Arc<AtomicBool>, lifecycle: bool, claim: RunClaim, stage1: u64) {
    let scope = claim.scope.clone();
    let plugins = registry().find(&scope, &ticket).filter(|operation| operation.claim_id == claim.id)
        .and_then(|operation| operation.host_port.clone());
    ready.attach_host_port(|| plugins.clone());
    #[cfg(test)]
    if let Some(url) = app.try_state::<OpenAiTestUrl>() { ready.set_openai_direct_test_url(url.inner().0.clone()); }
    if let Some(registry) = app.try_state::<crate::native_mcp::McpOwner>() {
        ready.attach_tools(registry.inner().clone());
        let (scope, ticket, id) = (scope.clone(), ticket.clone(), claim.id);
        ready.set_tool_alert_sink(Arc::new(move |message| {
            update_operation(&scope, &ticket, id, |operation| {
                operation.tool_alerts.push(message);
                true
            });
        }));
    }
    let output_embedding = if ready.keeps_embedding_port() {
        registry().find(&scope, &ticket).filter(|operation| operation.claim_id == claim.id)
            .and_then(|operation| operation.preparation_host_port.clone())
    } else { None };
    let mut lifecycle = lifecycle || maintenance.load(Ordering::Acquire);
    if lifecycle { cancel_for_maintenance(&app, &scope, &ticket).await; }
    #[cfg(all(test, target_os = "windows"))]
    let observation = crate::ollama_ui_verification::controller::capture(&app, &ticket);
    #[cfg(not(all(test, target_os = "windows")))]
    let mut running = tokio::spawn(owner::execute_ready_ollama(ready, access, OwnerLimits::production()));
    #[cfg(all(test, target_os = "windows"))]
    let mut running = tokio::spawn(async move {
        let execution = owner::execute_ready_ollama(ready, access, OwnerLimits::production());
        crate::ollama_ui_verification::adapters::owner_scope(observation, execution).await
    });
    let mut execution = loop {
        tokio::select! {
            joined = &mut running => break joined.ok(),
            _ = tokio::time::sleep(MAINTENANCE_POLL), if !lifecycle => {
                if let Some(slot) = &output_embedding { slot.renderer_live(); }
                if let Some(port) = &plugins { port.observe_document(); }
                if maintenance.load(Ordering::Acquire) {
                    lifecycle = true;
                    cancel_for_maintenance(&app, &scope, &ticket).await;
                }
                #[cfg(test)]
                maintenance_checked(&ticket);
            }
        }
    };
    drop(maintenance);
    let pending = execution.as_ref().is_none_or(|execution| execution.result.is_err());
    // A deferred commit can still settle on this document. Only report() exposes completed work.
    let emotion_view = execution.as_mut().and_then(|execution| match &execution.result {
        Ok(status) if status.phase.terminal() && status.phase != Phase::Completed && !status.pending_commit => None,
        _ => execution.emotion_view.take(),
    });
    let emotions = execution.as_mut().filter(|execution| execution.output.is_some())
        .map(|execution| std::mem::take(&mut execution.emotions)).unwrap_or_default();
    let stream_emotions = execution.as_mut().and_then(|execution| execution.stream_emotions.take());
    let unresolved_stream_emotions = execution.as_mut().and_then(|execution| execution.unresolved_stream_emotions.take());
    // The phase decides the outcome; the diagnostic only explains a failure and carries the live SDK text.
    let diagnostic = execution.and_then(|execution| {
        let diagnostic = execution.diagnostic?;
        Some(LiveDiagnostic {
            failure: diagnostic.failure, sdk_message: diagnostic.message.map(|units| String::from_utf16_lossy(&units)),
            prefix: diagnostic.prefix, error_info: execution.error_info.map(|info| owner::ErrorInfo { stage1, ..info }),
        })
    });
    // Readers wait for publication, so the names are in place before any terminal status shows.
    if emotion_view.is_some() || !emotions.is_empty() || stream_emotions.is_some() || unresolved_stream_emotions.is_some() {
        update_operation(&claim.scope, &claim.ticket, claim.id, |operation| {
            if let Some(pending) = emotion_view.filter(|_| !operation.renderer_reset.load(Ordering::Acquire)) {
                let port = pending.local_embedding().then(|| Arc::new(HostPort::for_page(operation.renderer_reset.clone())));
                operation.emotion_view = Some(EmotionView { port, embedding: pending.embedding(), pending: Some(pending), active: None });
            }
            operation.emotions = emotions;
            operation.stream_emotions = stream_emotions;
            operation.unresolved_stream_emotions = unresolved_stream_emotions;
            false
        });
    }
    publish(&claim, diagnostic.clone()).await;
    if pending || lifecycle {
        settle_later(&app, &ticket, lifecycle).await;
    }
    finish(&claim, diagnostic);
}

#[cfg(test)]
#[derive(Default)]
pub(super) struct PreparationGate {
    pub(super) reached: tokio::sync::Notify,
    pub(super) release: tokio::sync::Notify,
    pub(super) failed: tokio::sync::Notify,
    pub(super) release_failure: tokio::sync::Notify,
}

#[cfg(test)]
fn preparation_gates() -> &'static Mutex<Vec<(Ticket, Arc<PreparationGate>)>> {
    static GATES: OnceLock<Mutex<Vec<(Ticket, Arc<PreparationGate>)>>> = OnceLock::new();
    GATES.get_or_init(Mutex::default)
}

#[cfg(test)]
pub(super) fn hold_preparation(ticket: &Ticket) -> Arc<PreparationGate> {
    let gate = Arc::new(PreparationGate::default());
    preparation_gates().lock().unwrap().push((ticket.clone(), gate.clone()));
    gate
}

#[cfg(test)]
async fn preparation_pause(ticket: &Ticket, failed: bool) {
    let gate = preparation_gates().lock().unwrap().iter().find(|(entry, _)| entry == ticket).map(|(_, gate)| gate.clone());
    if let Some(gate) = gate {
        if failed {
            gate.failed.notify_one();
            gate.release_failure.notified().await;
            preparation_gates().lock().unwrap().retain(|(entry, _)| entry != ticket);
        } else {
            gate.reached.notify_one();
            gate.release.notified().await;
        }
    }
}

#[cfg(test)]
fn status_wait_observers() -> &'static Mutex<Vec<(Ticket, Arc<tokio::sync::Notify>)>> {
    static OBSERVERS: OnceLock<Mutex<Vec<(Ticket, Arc<tokio::sync::Notify>)>>> = OnceLock::new();
    OBSERVERS.get_or_init(Mutex::default)
}

#[cfg(test)]
pub(super) fn observe_status_wait(ticket: &Ticket) -> Arc<tokio::sync::Notify> {
    let observer = Arc::new(tokio::sync::Notify::new());
    status_wait_observers().lock().unwrap().push((ticket.clone(), observer.clone()));
    observer
}

#[cfg(test)]
fn status_waiting(ticket: &Ticket) {
    let mut observers = status_wait_observers().lock().unwrap();
    if let Some(index) = observers.iter().position(|(entry, _)| entry == ticket) {
        observers.remove(index).1.notify_one();
    }
}

#[cfg(test)]
fn maintenance_check_counts() -> MutexGuard<'static, Vec<(Ticket, usize)>> {
    static CHECKS: OnceLock<Mutex<Vec<(Ticket, usize)>>> = OnceLock::new();
    CHECKS.get_or_init(Mutex::default).lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
fn maintenance_checked(ticket: &Ticket) {
    let mut checks = maintenance_check_counts();
    match checks.iter_mut().find(|(entry, _)| entry == ticket) {
        Some((_, count)) => *count += 1,
        None => checks.push((ticket.clone(), 1)),
    }
}

// The maintenance polls the supervisors of `ticket` ran, so a test waits on its own owner's poll.
#[cfg(test)]
pub(super) fn maintenance_checks(ticket: &Ticket) -> usize {
    maintenance_check_counts().iter().find(|(entry, _)| entry == ticket).map_or(0, |(_, count)| *count)
}

#[cfg(test)]
fn absence_faults() -> MutexGuard<'static, Vec<Ticket>> {
    static FAULTS: OnceLock<Mutex<Vec<Ticket>>> = OnceLock::new();
    FAULTS.get_or_init(Mutex::default).lock().unwrap_or_else(PoisonError::into_inner)
}

// Fails the next read of whether the begin of `ticket` started anything, as closed admission or a store error would.
#[cfg(test)]
pub(super) fn fail_absence_read(ticket: &Ticket) { absence_faults().push(ticket.clone()); }

#[cfg(test)]
fn absence_read_fails(ticket: &Ticket) -> bool {
    let mut faults = absence_faults();
    faults.iter().position(|entry| entry == ticket).map(|index| faults.remove(index)).is_some()
}

#[cfg(test)]
#[derive(Default)]
pub(super) struct PublicationGate {
    pub(super) reached: tokio::sync::Notify,
    pub(super) observed: tokio::sync::Notify,
    pub(super) release: tokio::sync::Notify,
}

#[cfg(test)]
fn publication_gates() -> &'static Mutex<Vec<(Ticket, Arc<PublicationGate>)>> {
    static GATES: OnceLock<Mutex<Vec<(Ticket, Arc<PublicationGate>)>>> = OnceLock::new();
    GATES.get_or_init(Mutex::default)
}

#[cfg(test)]
pub(super) fn hold_publication(ticket: &Ticket) -> Arc<PublicationGate> {
    let gate = Arc::new(PublicationGate::default());
    publication_gates().lock().unwrap().push((ticket.clone(), gate.clone()));
    gate
}

#[cfg(test)]
fn publication_observed(ticket: &Ticket) {
    if let Some((_, gate)) = publication_gates().lock().unwrap().iter().find(|(entry, _)| entry == ticket) {
        gate.observed.notify_one();
    }
}

#[cfg(test)]
async fn publication_pause(ticket: &Ticket) {
    let gate = publication_gates().lock().unwrap().iter().find(|(entry, _)| entry == ticket).map(|(_, gate)| gate.clone());
    if let Some(gate) = gate {
        gate.reached.notify_one();
        gate.release.notified().await;
        publication_gates().lock().unwrap().retain(|(entry, _)| entry != ticket);
    }
}

// Holds one admitted segment of a ticket, counted from its first segment, before admission or after its work ran.
#[cfg(test)]
#[derive(Default)]
pub(super) struct SegmentGate {
    pub(super) reached: tokio::sync::Notify,
    released: Mutex<Option<bool>>,
    resumed: std::sync::Condvar,
}

#[cfg(test)]
impl SegmentGate {
    // `lose` drops the acknowledgement of work that ran, as a lost reply would.
    pub(super) fn release(&self, lose: bool) {
        *self.released.lock().unwrap() = Some(lose);
        self.resumed.notify_all();
    }

    pub(super) fn hold(&self) -> bool {
        self.reached.notify_one();
        let released = self.released.lock().unwrap();
        let (released, waited) = self.resumed.wait_timeout_while(released, Duration::from_secs(60), |released| released.is_none()).unwrap();
        assert!(!waited.timed_out(), "segment gate was not released");
        released.unwrap()
    }
}

#[cfg(test)]
#[derive(Default)]
struct SegmentCuts { counts: Vec<(Ticket, usize)>, cuts: Vec<(Ticket, usize, bool, Arc<SegmentGate>)>, wraps: Vec<(Ticket, usize, SegmentWrap)> }

// Runs one admitted segment of a ticket, counted as `hold_segment` counts, in place of its plain work: the wrapper gets
// the admitted store and the work, and its result is the segment's.
#[cfg(test)]
pub(super) type SegmentWrap = Box<dyn FnOnce(&mut PersistentStore, &mut dyn FnMut(&mut PersistentStore)) -> StoreResult<()> + Send>;

#[cfg(test)]
pub(super) fn wrap_segment(ticket: &Ticket, index: usize, wrap: SegmentWrap) {
    segment_cuts().wraps.push((ticket.clone(), index, wrap));
}

#[cfg(test)]
fn segment_cuts() -> MutexGuard<'static, SegmentCuts> {
    static CUTS: OnceLock<Mutex<SegmentCuts>> = OnceLock::new();
    CUTS.get_or_init(Mutex::default).lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
pub(super) fn hold_segment(ticket: &Ticket, index: usize, after: bool) -> Arc<SegmentGate> {
    let gate = Arc::new(SegmentGate::default());
    segment_cuts().cuts.push((ticket.clone(), index, after, gate.clone()));
    gate
}

#[cfg(test)]
struct SegmentCut { after: bool, gate: Option<Arc<SegmentGate>>, lose: bool, wrap: Option<SegmentWrap> }

#[cfg(test)]
impl SegmentCut {
    fn new(ticket: &Ticket) -> Self {
        let mut cuts = segment_cuts();
        let index = match cuts.counts.iter_mut().find(|(entry, _)| entry == ticket) {
            Some((_, count)) => { *count += 1; *count - 1 }
            None => { cuts.counts.push((ticket.clone(), 1)); 0 }
        };
        let position = cuts.cuts.iter().position(|(entry, at, _, _)| entry == ticket && *at == index);
        let (after, gate) = position.map_or((false, None), |position| { let (_, _, after, gate) = cuts.cuts.remove(position); (after, Some(gate)) });
        let wrap = cuts.wraps.iter().position(|(entry, at, _)| entry == ticket && *at == index).map(|position| cuts.wraps.remove(position).2);
        drop(cuts);
        let mut cut = Self { after, gate, lose: false, wrap };
        if !cut.after { cut.lose = cut.gate.as_ref().is_some_and(|gate| gate.hold()); }
        cut
    }

    fn finish(&self) -> bool {
        if self.after { self.gate.as_ref().is_some_and(|gate| gate.hold()) } else { self.lose }
    }
}

#[cfg(test)]
#[derive(Default)]
pub(super) struct HandoffGate {
    pub(super) reached: tokio::sync::Notify,
    pub(super) release: tokio::sync::Notify,
}

#[cfg(test)]
fn handoff_gates() -> &'static Mutex<Vec<(Ticket, bool, Arc<HandoffGate>)>> {
    static GATES: OnceLock<Mutex<Vec<(Ticket, bool, Arc<HandoffGate>)>>> = OnceLock::new();
    GATES.get_or_init(Mutex::default)
}

// Holds the execute caller once, either at an offer it has not yet accepted or right after it accepted one.
#[cfg(test)]
pub(super) fn hold_handoff(ticket: &Ticket, accepted: bool) -> Arc<HandoffGate> {
    let gate = Arc::new(HandoffGate::default());
    handoff_gates().lock().unwrap().push((ticket.clone(), accepted, gate.clone()));
    gate
}

#[cfg(test)]
async fn handoff_pause(ticket: &Ticket, accepted: bool) {
    let gate = {
        let mut gates = handoff_gates().lock().unwrap();
        gates.iter().position(|(entry, at, _)| entry == ticket && *at == accepted).map(|index| gates.remove(index).2)
    };
    if let Some(gate) = gate {
        gate.reached.notify_one();
        gate.release.notified().await;
    }
}

#[cfg(test)]
fn join_gates() -> &'static Mutex<Vec<(Ticket, Arc<HandoffGate>)>> {
    static GATES: OnceLock<Mutex<Vec<(Ticket, Arc<HandoffGate>)>>> = OnceLock::new();
    GATES.get_or_init(Mutex::default)
}

// Holds the supervisor once, after its preparation joined and before it looks for a stop again.
#[cfg(test)]
pub(super) fn hold_join(ticket: &Ticket) -> Arc<HandoffGate> {
    let gate = Arc::new(HandoffGate::default());
    join_gates().lock().unwrap().push((ticket.clone(), gate.clone()));
    gate
}

#[cfg(test)]
async fn join_pause(ticket: &Ticket) {
    let gate = {
        let mut gates = join_gates().lock().unwrap();
        gates.iter().position(|(entry, _)| entry == ticket).map(|index| gates.remove(index).1)
    };
    if let Some(gate) = gate {
        gate.reached.notify_one();
        gate.release.notified().await;
    }
}

#[cfg(test)]
async fn offer_pause(ticket: &Ticket) { handoff_pause(ticket, false).await }

#[cfg(test)]
async fn accepted_pause(ticket: &Ticket) { handoff_pause(ticket, true).await }

#[cfg(test)]
pub(super) fn attach_test_host_port(ticket: &Ticket) -> Arc<HostPort> {
    let mut registry = registry();
    let operation = registry.operations.iter_mut().find(|operation| &operation.ticket == ticket).unwrap();
    operation.host_port.get_or_insert_with(Arc::default).clone()
}

#[cfg(test)]
pub(super) fn forget_host(ticket: &Ticket) {
    registry().operations.retain(|operation| &operation.ticket != ticket);
}

#[cfg(test)]
pub(super) fn finished(ticket: &Ticket) -> bool {
    registry().operations.iter().any(|operation| &operation.ticket == ticket && operation.run == Run::Finished)
}

// Whether the host would let another execute claim this ticket.
#[cfg(test)]
pub(super) fn reserved(ticket: &Ticket) -> bool {
    registry().operations.iter().any(|operation| &operation.ticket == ticket && operation.run == Run::Reserved)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ChainPreset { id: Option<String>, name: Option<String> }

#[derive(Serialize)]
pub(crate) struct ChainSelection { id: Option<String>, missing: Option<String> }

// ---- Tauri commands ----

#[tauri::command]
pub(crate) async fn native_generation_preset_chain(chain: String, presets: Vec<ChainPreset>) -> Result<ChainSelection, StoreError> {
    use risunest_records::preset::{choose_chain, ChainChoice};
    let catalog = presets.iter().filter_map(|preset| Some((preset.name.as_deref()?, preset.id.as_deref())));
    let choice = choose_chain(&chain, catalog, &mut risunest_ir::rng::OsEntropy)
        .map_err(|_| invalid("preset-chain-draw"));
    logged("native_generation_preset_chain", choice.map(|choice| match choice {
        ChainChoice::Unset => ChainSelection { id: None, missing: None },
        ChainChoice::Matched(id) => ChainSelection { id: Some(id.to_owned()), missing: None },
        ChainChoice::Missing(name) => ChainSelection { id: None, missing: Some(name.to_owned()) },
    }))
}

#[tauri::command]
pub(crate) async fn native_generation_host_init(user_agent: String) -> Result<(), StoreError> {
    logged("native_generation_host_init", host_init(&user_agent))
}

#[tauri::command]
pub(crate) async fn native_generation_reserve_ollama(app: AppHandle, request: ReserveRequest) -> Result<Reservation, StoreError> {
    crate::native_tokenizer::initialize_generation_models(&app);
    logged("native_generation_reserve_ollama", Box::pin(reserve(app, request)).await)
}

#[tauri::command]
pub(crate) async fn native_generation_execute(app: AppHandle, ticket: Ticket, webview: tauri::Webview,
    hypa_progress: Option<tauri::ipc::JavaScriptChannelId>) -> Result<RouteStatus, StoreError> {
    crate::native_tokenizer::initialize_generation_models(&app);
    let progress = hypa_progress.map(|id| {
        let channel: tauri::ipc::Channel<Option<owner::HypaProgress>> = id.channel_on(webview);
        Arc::new(move |queued| { let _ = channel.send(queued); }) as owner::HypaProgressSink
    });
    logged("native_generation_execute", Box::pin(execute_with_progress(app, ticket, progress)).await)
}

#[tauri::command]
pub(crate) async fn native_generation_emotion(webview: tauri::Webview, ticket: Ticket, recent_emotions: Option<Vec<String>>)
    -> Result<super::emotion::Outcome, StoreError> {
    if webview.label() != "main" { return Err(invalid("emotion-access-denied")); }
    logged("native_generation_emotion", Box::pin(emotion(webview.app_handle().clone(), ticket, recent_emotions)).await)
}

#[tauri::command]
pub(crate) async fn native_generation_cancel(app: AppHandle, ticket: Ticket, reason: CancelReason, before_reply: Option<bool>)
    -> Result<RouteStatus, StoreError> {
    logged("native_generation_cancel", Box::pin(cancel_with_policy(app, ticket, reason, before_reply.unwrap_or(false))).await)
}

#[tauri::command]
pub(crate) async fn native_generation_status(app: AppHandle, ticket: Ticket, wait_ms: Option<u64>, after: Option<StatusObservation>) -> Result<RouteStatus, StoreError> {
    logged("native_generation_status", Box::pin(status_after(app, ticket, wait_ms, after)).await)
}

#[tauri::command]
pub(crate) async fn native_generation_stream(webview: tauri::Webview, ticket: Ticket, have: Option<DecimalU64>, wait_ms: Option<u64>,
    seen_emotions: Option<u64>) -> Result<StreamUpdate, StoreError> {
    if webview.label() != "main" { return Err(invalid("stream-access-denied")); }
    logged("native_generation_stream", Box::pin(stream(webview.app_handle().clone(), ticket, have, wait_ms, seen_emotions)).await)
}

#[tauri::command]
pub(crate) async fn native_generation_host_exchange(webview: tauri::Webview, ticket: Ticket, consumer: String, serve: bool,
    holding: Option<DecimalU64>, answer: Option<HostAnswerPart>, wait_ms: Option<u64>, preparation: Option<bool>,
    release_preparation: Option<bool>, ban_characterset: Option<Vec<String>>, release_ban_updates: Option<bool>,
    emotion: Option<bool>) -> Result<HostExchange, StoreError> {
    let app = webview.app_handle().clone();
    let preparation = preparation.unwrap_or(false);
    let release = release_preparation.unwrap_or(false);
    if preparation && webview.label() != "main" { return Err(invalid("preparation-host-access-denied")); }
    let exchange = if emotion.unwrap_or(false) {
        if webview.label() != "main" || release || preparation || ban_characterset.is_some() || release_ban_updates == Some(true) {
            return Err(invalid("emotion-host-access-denied"));
        }
        Box::pin(emotion_host_exchange(app, ticket, consumer, serve, holding, answer, wait_ms)).await
    } else if ban_characterset.is_some() || release_ban_updates == Some(true) {
        if !preparation || release || serve || holding.is_some() || answer.is_some() || wait_ms.unwrap_or(0) != 0
            || (ban_characterset.is_some() && release_ban_updates == Some(true)) { return Err(invalid("preparation-ban-update")); }
        if let Some(bans) = ban_characterset {
            Box::pin(update_preparation_bans(app, ticket, consumer, bans)).await
        } else {
            Box::pin(self::release_ban_updates(app, ticket, consumer)).await
        }
    } else if release {
        if !preparation || serve || holding.is_some() || answer.is_some() { return Err(invalid("preparation-host-release")); }
        Box::pin(release_preparation_host(app, ticket, consumer)).await
    } else if preparation {
        Box::pin(preparation_host_exchange(app, ticket, consumer, serve, holding, answer, wait_ms)).await
    } else {
        Box::pin(host_exchange(app, ticket, consumer, serve, holding, answer, wait_ms)).await
    };
    logged("native_generation_host_exchange", exchange)
}

#[tauri::command]
pub(crate) async fn native_generation_request_patch(webview: tauri::Webview, ticket: Ticket, consumer: String,
    holding: DecimalU64, patch: GenerationRequestPatch) -> Result<i64, StoreError> {
    if webview.label() != "main" { return Err(invalid("request-patch-access-denied")); }
    logged("native_generation_request_patch", Box::pin(request_patch(webview.app_handle().clone(), ticket, consumer, holding, patch)).await)
}

#[tauri::command]
pub(crate) async fn native_generation_active(app: AppHandle) -> Result<Vec<RouteStatus>, StoreError> {
    logged("native_generation_active", Box::pin(active(app)).await)
}

#[tauri::command]
pub(crate) async fn native_generation_finish_reroll(webview: tauri::Webview, request: FinishRerollRequest) -> Result<FinishRerollResult, StoreError> {
    if webview.label() != "main" { return Err(invalid("reroll-access-denied")); }
    logged("native_generation_finish_reroll", Box::pin(finish_reroll(webview.app_handle().clone(), request)).await)
}

#[tauri::command]
pub(crate) async fn native_generation_capture_witness(app: AppHandle, ticket: Ticket, original: Lease, indices: Vec<usize>) -> Result<Witness, StoreError> {
    logged("native_generation_capture_witness", Box::pin(capture_witness(app, ticket, original, indices)).await)
}

#[tauri::command]
pub(crate) async fn native_generation_proof(app: AppHandle, ticket: Ticket, normalization: Option<NormalizationInput>) -> Result<Proof, StoreError> {
    logged("native_generation_proof", Box::pin(proof(app, ticket, normalization)).await)
}

// ---- Previews ----

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PreviewRequest {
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
    operation: Option<String>,
    kind: super::preview::PreviewKind,
}

/// A body preview holds the provider key as the TS preview does, so the reply has no `Debug` and is never logged.
#[derive(Serialize)]
#[serde(untagged)]
pub(crate) enum Preview {
    Prompt {
        prompt: Box<serde_json::value::RawValue>,
        #[serde(rename = "processEmotions", skip_serializing_if = "Vec::is_empty")]
        process_emotions: Vec<String>,
    },
    Body {
        body: String,
        #[serde(rename = "processEmotions", skip_serializing_if = "Vec::is_empty")]
        process_emotions: Vec<String>,
    },
    BodyHandled {
        #[serde(rename = "bodyHandled")]
        body_handled: bool,
    },
    Stopped {
        stopped: bool,
        #[serde(rename = "processEmotions", skip_serializing_if = "Vec::is_empty")]
        process_emotions: Vec<String>,
    },
    Failure {
        failure: RouteFailure,
        #[serde(rename = "processEmotions", skip_serializing_if = "Vec::is_empty")]
        process_emotions: Vec<String>,
    },
    Unsupported { unsupported: String },
}

// The failure an owned run reports for the same request diagnostic.
fn preview_failure(diagnostic: owner::Diagnostic) -> RouteFailure {
    let live = LiveDiagnostic { failure: diagnostic.failure, sdk_message: diagnostic.message.map(|units| String::from_utf16_lossy(&units)),
        prefix: diagnostic.prefix, error_info: None };
    let status = Status { ticket: Ticket { epoch: String::new(), sequence: 0u64.into() }, phase: Phase::Failed, message_id: String::new(),
        continued_message_id: None, streaming: false, follow_up: None, checkpoint: 0u64.into(), committed_revision: None, pending_commit: false,
        preparation_ready: false, preparation_error: None, stopped: false, defer_streaming_display: false, message_time: 0 };
    route_failure(&status, Some(&live.failure), Some(&live)).unwrap_or_else(|| simple("failed"))
}

/// Prepares the send a reservation of the same inputs would make and returns its prompt or request body. It takes no
/// ticket and commits no send effects. A static refusal answers `unsupported`, so the WebView previews instead.
pub(crate) async fn preview<R: Runtime>(app: AppHandle<R>, request: PreviewRequest) -> StoreResult<Preview> {
    preview_limited(app, request, owner::MAX_REQUEST_BYTES).await
}

pub(super) async fn preview_limited<R: Runtime>(app: AppHandle<R>, request: PreviewRequest, max_bytes: usize) -> StoreResult<Preview> {
    use super::preview::Outcome;
    let refused = |error: GenerationError| reservation_error(error).map(|reservation| match reservation {
        Reservation::Unsupported { unsupported } => Preview::Unsupported { unsupported },
        Reservation::Ticket { .. } => unreachable!("a refusal reserves nothing"),
    });
    let mode = match send_mode::from_intent(request.intent.as_ref()) {
        Ok(_) if request.intent.as_ref().is_some_and(|intent| intent.parent_ticket.is_some()) =>
            return refused(PreparationError::Invalid("intent".into()).into()),
        Ok(mode) => mode,
        Err(error) => return refused(error.into()),
    };
    let host = owner_host().get().cloned().ok_or_else(|| invalid("host-uninitialized"))?;
    let PreviewRequest { character_id, conversation_id, expected_revision, library_identity, binding_authority, effective_preset_id, host: capture, kind, .. } = request;
    let session = request.operation.as_deref().map(begin_preview).transpose()?;
    let maintenance = Arc::new(AtomicBool::new(false));
    app.state::<PersistentStoreState>().cancel_on_renderer_maintenance(&maintenance)?;
    let port = session.as_ref().map(|guard| guard.port());
    let ensure_live = || {
        if maintenance.load(Ordering::Acquire) || port.as_ref().is_some_and(|port| port.is_closed()) {
            return Err(invalid("preview-cancelled"));
        }
        Ok(())
    };
    // The preview port serves media reads, captured hooks and local embeddings.
    let capture = capture.map(|mut capture| {
        capture.page_calls = false;
        capture.local_mini_lm &= session.is_some();
        capture.local_distil_bart = false;
        capture.emotion_mini_lm = false;
        capture.image_view = false;
        capture.finish_local_embedding_on_stop = false;
        capture
    });
    let intent = OllamaIntent { effective_preset_id, mode, host: capture, history_window: None,
        target: Target { character_id, conversation_id, expected_revision, library_identity, binding_authority } };
    let body = kind == super::preview::PreviewKind::Body;
    let (snapshot, target) = blocking(&app, move |store| Ok((store.generation_preview_snapshot(&intent, body), intent.target))).await?;
    ensure_live()?;
    let snapshot = match snapshot {
        Ok(snapshot) => snapshot,
        Err(error) => return refused(error),
    };
    if let Err(error) = super::preview::admit(&snapshot, kind, session.is_some()) { return refused(error.into()); }
    let over = |bytes: usize| if bytes > max_bytes { Err(invalid("preview-limit")) } else { Ok(()) };
    let emotions = Arc::new(Mutex::new(Vec::new()));
    let host = host.with_inlays(app.clone()).with_process_emotions({
        let emotions = emotions.clone();
        Arc::new(move |names| { *emotions.lock().unwrap_or_else(PoisonError::into_inner) = names; })
    });
    // Preview hooks can save directly through the renderer without a generation ticket.
    let read_variables = |revision: i64| {
        let target = target.clone();
        blocking_renderer(&app, move |store| {
            if store.library_identity()? != target.library_identity || store.lww_binding_authority()? != target.binding_authority {
                return Err(invalid("stale-target"));
            }
            if store.revision()? == revision { return Ok(None); }
            let mut metadata = store.read_conversation_metadata(&target.character_id, &target.conversation_id, None)?
                .ok_or_else(|| invalid("missing-conversation"))?;
            Ok(Some((metadata.revision, metadata.value.conversation["scriptstate"].take())))
        })
    };
    let prepared = super::preview::prepare(snapshot, kind, &host, port.clone(), NativeCache::for_app(app.clone()),
        max_bytes, &emotions, read_variables);
    tokio::pin!(prepared);
    let outcome = loop {
        tokio::select! {
            result = &mut prepared => break result,
            _ = tokio::time::sleep(MAINTENANCE_POLL) => {
                if maintenance.load(Ordering::Acquire) {
                    if let Some(session) = &session {
                        session.port().close();
                        prepared.await;
                    }
                    return Err(invalid("preview-cancelled"));
                }
            }
        }
    };
    ensure_live()?;
    let process_emotions = std::mem::take(&mut *emotions.lock().unwrap_or_else(PoisonError::into_inner));
    Ok(match outcome {
        Outcome::Prompt(prompt) => {
            over(prompt.len())?;
            Preview::Prompt { prompt: serde_json::value::RawValue::from_string(prompt).map_err(|_| invalid("preview-prompt"))?, process_emotions }
        }
        Outcome::Body(body) => { over(body.len())?; Preview::Body { body, process_emotions } }
        Outcome::BodyHandled => Preview::BodyHandled { body_handled: true },
        Outcome::Limit => return Err(invalid("preview-limit")),
        Outcome::Stopped => Preview::Stopped { stopped: true, process_emotions },
        Outcome::Preparation(error) => Preview::Failure { process_emotions, failure: preparation_failure(&error, preparation_live_diagnostic(Some(error.clone())).as_ref()) },
        Outcome::Request(diagnostic) => Preview::Failure { process_emotions, failure: preview_failure(diagnostic) },
    })
}

pub(super) async fn auxiliary<R: Runtime>(app: AppHandle<R>, request: aux_request::Request) -> StoreResult<aux_request::Response> {
    let registration = aux_request::Registration::start(&request.request_id, request.needs_host())?;
    // The answer belongs to the page that asked. Without it, nothing else would stop a retry that has no limit.
    app.state::<PersistentStoreState>().cancel_on_renderer_maintenance(&registration.cancel.flag())?;
    if registration.cancel.is_cancelled() { return Ok(aux_request::Response::aborted()); }
    let host = owner_host().get().cloned().ok_or_else(|| invalid("host-uninitialized"))?;
    let prepared = blocking(&app, move |store| request.capture(store, host.user_agent())).await?;
    if registration.cancel.is_cancelled() { return Ok(aux_request::Response::aborted()); }
    let request = match prepared { Ok(request) => request, Err(refusal) => return Ok(refusal) };
    let mut executing = Box::pin(request.execute(&registration.cancel, registration.plugin_port.clone()));
    // A renderer reset sets the cancellation flag without waking a pending reply, retry wait or plugin answer.
    loop {
        tokio::select! {
            reply = &mut executing => return Ok(reply),
            _ = tokio::time::sleep(MAINTENANCE_POLL) => {
                if registration.cancel.is_cancelled() { return Ok(aux_request::Response::aborted()); }
            }
        }
    }
}

pub(super) async fn auxiliary_host_exchange(request_id: String, consumer: String, serve: bool, holding: Option<DecimalU64>,
    answer: Option<HostAnswerPart>, wait_ms: Option<u64>) -> StoreResult<HostExchange> {
    let consumer = host_consumer(&consumer)?;
    let wait = Duration::from_millis(wait_ms.unwrap_or(0).min(MAX_STATUS_WAIT_MS));
    let Some(port) = aux_request::Registration::port(&request_id) else {
        // IPC can deliver the first poll before the request. Only an initial poll can precede registration.
        if !serve || holding.is_some() || answer.is_some() { return Ok(HostExchange::Closed); }
        tokio::time::sleep(wait.min(Duration::from_millis(25))).await;
        return Ok(HostExchange::Idle);
    };
    port.exchange(consumer, serve, holding, answer, wait).await.map_err(|_| invalid("host-consumer-limit"))
}

#[tauri::command]
pub(crate) async fn native_generation_aux_host_exchange(webview: tauri::Webview, request_id: String, consumer: String, serve: bool,
    holding: Option<DecimalU64>, answer: Option<HostAnswerPart>, wait_ms: Option<u64>) -> Result<HostExchange, StoreError> {
    if webview.label() != "main" { return Err(invalid("aux-host-access-denied")); }
    logged("native_generation_aux_host_exchange", Box::pin(auxiliary_host_exchange(request_id, consumer, serve, holding, answer, wait_ms)).await)
}

#[tauri::command]
pub(crate) async fn native_generation_aux_request(webview: tauri::Webview, request: aux_request::Request,
    progress: Option<tauri::ipc::JavaScriptChannelId>) -> Result<aux_request::Response, StoreError> {
    if request.needs_host() && webview.label() != "main" { return Err(invalid("aux-host-access-denied")); }
    let app = webview.app_handle().clone();
    let mut request = request;
    request.progress = progress.map(|id| {
        let channel: tauri::ipc::Channel<String> = id.channel_on(webview);
        Arc::new(move |text| { let _ = channel.send(text); }) as aux_request::Progress
    });
    logged("native_generation_aux_request", Box::pin(auxiliary(app, request)).await)
}

#[tauri::command]
pub(crate) async fn native_generation_aux_cancel(request_id: String) {
    aux_request::cancel(request_id);
}

pub(super) fn previews() -> &'static Mutex<input_host::Operations> {
    static PREVIEWS: OnceLock<Mutex<input_host::Operations>> = OnceLock::new();
    PREVIEWS.get_or_init(Default::default)
}

pub(crate) fn reset_previews() {
    previews().lock().unwrap_or_else(PoisonError::into_inner).reset();
}

fn preview_id(operation: &str) -> StoreResult<&str> {
    if operation.len() != 36 || uuid::Uuid::parse_str(operation).is_err() { return Err(invalid("preview-id")); }
    Ok(operation)
}

fn begin_preview(operation: &str) -> StoreResult<input_host::Finish> {
    input_host::begin(previews(), preview_id(operation)?)
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn native_generation_preview_host_exchange(webview: tauri::Webview, operation: String, consumer: String, serve: bool,
    holding: Option<DecimalU64>, answer: Option<HostAnswerPart>, wait_ms: Option<u64>, close: Option<bool>) -> StoreResult<HostExchange> {
    if webview.label() != "main" { return Err(invalid("preview-host-access")); }
    let end = close.unwrap_or(false).then_some(input_host::HostEnd::Close);
    Box::pin(input_host::exchange(previews(), preview_id(&operation)?, &consumer, serve, holding, answer, wait_ms, end)).await
}

#[tauri::command]
pub(crate) async fn native_generation_preview(app: AppHandle, request: PreviewRequest) -> Result<Preview, StoreError> {
    crate::native_tokenizer::initialize_generation_models(&app);
    logged("native_generation_preview", Box::pin(preview(app, request)).await)
}
