use super::{
    anthropic_transport::{self, AnthropicConfig},
    aux_request::{BannedScripts, BufferedAttempts},
    cohere_transport::{self, CohereConfig},
    plugin_transport::{self, PluginConfig},
    gemini_transport::{self, GeminiConfig},
    host_port::{HostAnswer, HostCall, HostPort},
    live_output::LiveOutput,
    mistral_transport::{self, MistralConfig},
    ollama_decode::{CancelOrigin, Cancellation, Coding, DecodeError, DecodeLimits},
    ollama_transport::{self as transport, BodyFailure, CapturedOllamaConfig, CloudRequest, ConsumerStop, Failure, OfferResult, OutputSink, Settlement, Snapshot, Stage, Think, TransportContext, TransportLimits},
    openai_transport::{self, OpenAiConfig},
    text_template_transport::{self, TextTemplateConfig},
    echo_transport::{self, EchoConfig},
    legacy_instruct_transport::{self, LegacyInstructConfig},
    novelai_transport::{self, NovelAiConfig},
    novellist_transport::{self, NovelListConfig},
    operation::{Checkpoint, FollowUp, Owner, Phase, Status, Ticket},
    owner_response::{self, descriptor, Refusal, StreamPreview},
    preparation_effects::PreparedVariablePlan,
    prepare::{unescape_text, PreparedOllamaTurn, RequestSchema},
    tool_driver::{FollowUps, ToolCallRecords, ToolSession},
    tools::{self, Tools},
};
use crate::native_mcp::McpOwner;
use crate::persistent_store::{
    commands::hypa::native_cache::NativeCache,
    generation::{CancelReason, CheckpointRows, DispatchClaim, FailureDescriptor, OutputInfo, OutputReceipt, OutputResolution, StreamClosing, TerminalDecision},
    PersistentStore, StoreError, StoreResult,
};
use crate::native_script::lua_thread::RequestListenerNoticeSink;
use async_trait::async_trait;
use risunest_ir::{self as ir, chat::PromptMessage, Budget, Error as CompatError, Text};
use risunest_providers::common::attempts::Next;
use std::{sync::{atomic::AtomicBool, Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak}, time::{Duration, Instant}};
use tokio::task::JoinHandle;

// Production bounds for the local route. There is no timeout, as in the local TS route.
pub(crate) const MAX_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const MAX_REQUEST_BYTES: usize = 64 * 1024 * 1024;
pub(crate) const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const OLLAMA_MODEL_LABEL_PREFIX: &str = "Ollama Local ";
pub(crate) const MAX_DECODED_BYTES: u64 = 32 * 1024 * 1024;
pub(crate) const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const MAX_OUTPUT_VALUE_UNITS: usize = 4 * 1024 * 1024;
pub(crate) const MAX_URL_BYTES: usize = 8 * 1024;
pub(crate) const MAX_USER_AGENT_BYTES: usize = 1024;
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_WINDOW_SUM: u64 = 64 * 1024 * 1024;
const ZSTD_WINDOW_LOG_MAX: u32 = 23;
// A request can coexist with the inline messages, an interceptor value and the serialized wire copies.
const MAX_OWNED_BYTES: usize = 8 * MAX_REQUEST_BYTES;
const MAX_TEXT_UNITS: usize = 16 * 1024 * 1024;
const MAX_VALUES: usize = 4 * 1024 * 1024;
const MAX_WORK: usize = 1 << 30;
const MAX_RESPONSE_OWNED_BYTES: usize = 64 * 1024 * 1024;
// Per device store: one per active-or-unresolved record (16 per journal) with room for records of a replaced journal.
const MAX_LIFECYCLES: usize = 64;
const MAX_RECONCILED: usize = 16;
const MAX_DIAGNOSTIC_UNITS: usize = 4096;
const STREAM_IDLE_INTERVAL: Duration = Duration::from_secs(2);
const STREAM_CHECKPOINT_INTERVAL: Duration = Duration::from_secs(2);
const STREAM_DISPLAY_INTERVAL: Duration = Duration::from_millis(125);

fn invalid(code: &str) -> StoreError {
    StoreError::Validation { message: format!("native-generation:{code}") }
}

fn is_code(error: &StoreError, code: &str) -> bool {
    matches!(error, StoreError::Validation { message } if message.strip_prefix("native-generation:") == Some(code))
}

#[derive(Clone, Copy)]
pub(crate) struct OwnerLimits {
    pub(crate) transport: TransportLimits,
    pub(super) compat: ir::Limits,
    // Response application work and the storage copy, separate from the transport's operation budget.
    pub(super) response: ir::Limits,
    pub(super) stream_checkpoint_interval: Duration,
}

impl OwnerLimits {
    pub(crate) fn production() -> Self {
        Self {
            transport: TransportLimits {
                decode: DecodeLimits { input_quantum: 64 * 1024, output_quantum: 64 * 1024, max_encoded_bytes: MAX_BODY_BYTES as u64,
                    max_layer_decoded_bytes: MAX_DECODED_BYTES, max_total_decoded_bytes: MAX_DECODED_BYTES, max_layers: 4,
                    max_header_bytes: MAX_HEADER_BYTES, max_window_sum: MAX_WINDOW_SUM, zstd_window_log_max: ZSTD_WINDOW_LOG_MAX },
                max_request_bytes: MAX_REQUEST_BYTES, max_url_bytes: MAX_URL_BYTES, max_user_agent_bytes: MAX_USER_AGENT_BYTES,
                max_buffered_bytes: MAX_BODY_BYTES, max_line_bytes: MAX_LINE_BYTES, max_output_bytes: MAX_OUTPUT_BYTES,
                max_output_value_units: MAX_OUTPUT_VALUE_UNITS,
            },
            compat: ir::Limits { max_owned_bytes: MAX_OWNED_BYTES, max_json_bytes: MAX_REQUEST_BYTES, max_text_units: MAX_REQUEST_BYTES,
                max_values: MAX_VALUES, max_depth: 128, max_work: MAX_WORK },
            response: ir::Limits { max_owned_bytes: MAX_RESPONSE_OWNED_BYTES, max_json_bytes: MAX_BODY_BYTES, max_text_units: MAX_TEXT_UNITS,
                max_values: MAX_VALUES, max_depth: 128, max_work: MAX_WORK },
            stream_checkpoint_interval: STREAM_CHECKPOINT_INTERVAL,
        }
    }
}

// Raw navigator metadata captured once at native host initialization.
#[derive(Clone)]
pub(crate) struct OwnerHost {
    pub(super) inlays: Option<super::inlay_read::Reader>,
    pub(super) inlay_encoder: Option<super::gemini_images::Encoder>,
    pub(super) ban_updates: Option<(super::aux_request::BanUpdates, Arc<AtomicBool>)>,
    user_agent: Arc<str>,
    request_listener_notice: Option<RequestListenerNoticeSink>,
    output_listener_notice: Option<RequestListenerNoticeSink>,
    output_trigger_notice: Option<RequestListenerNoticeSink>,
    speech: Option<owner_response::SpeechSink>,
    regex_notice: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl OwnerHost {
    pub(super) fn user_agent(&self) -> &str { &self.user_agent }
    pub(super) fn request_listener_notice(&self) -> Option<RequestListenerNoticeSink> { self.request_listener_notice.clone() }
    pub(super) fn with_listener_notices(mut self, request: RequestListenerNoticeSink, output: RequestListenerNoticeSink,
        output_trigger: RequestListenerNoticeSink) -> Self {
        self.request_listener_notice = Some(request);
        self.output_listener_notice = Some(output);
        self.output_trigger_notice = Some(output_trigger);
        self
    }

    pub(super) fn with_inlays<R: tauri::Runtime>(mut self, app: tauri::AppHandle<R>) -> Self {
        self.inlays = Some(super::inlay_read::reader(app, MAX_REQUEST_BYTES));
        self
    }

    pub(super) fn with_regex_notice(mut self, notice: Arc<dyn Fn() + Send + Sync>) -> Self {
        self.regex_notice = Some(notice);
        self
    }

    pub(super) fn with_inlay_writer<R: tauri::Runtime>(mut self, app: tauri::AppHandle<R>) -> Self {
        self.inlay_encoder = super::gemini_images::encoder(app);
        self
    }

    pub(super) fn with_speech(mut self, speech: owner_response::SpeechSink) -> Self {
        self.speech = Some(speech);
        self
    }

    pub(crate) fn new(user_agent: &str) -> StoreResult<Self> {
        if user_agent.len() > MAX_USER_AGENT_BYTES || reqwest::header::HeaderValue::from_str(user_agent).is_err() {
            return Err(invalid("user-agent"));
        }
        Ok(Self { user_agent: user_agent.into(), request_listener_notice: None, output_listener_notice: None, output_trigger_notice: None,
            speech: None, regex_notice: None, inlays: None, inlay_encoder: None, ban_updates: None })
    }
}

pub(crate) struct ReadyOllamaConfig {
    host: String,
    cloud: Option<CloudRequest>,
    model: String,
    streaming: bool,
    think: Option<Think>,
    model_label: String,
    additional: Option<ir::Value>,
    user_agent: Arc<str>,
}

impl ReadyOllamaConfig {
    pub(super) fn new(host: String, cloud: Option<CloudRequest>, model: String, streaming: bool, think: Option<Think>, model_label: String,
        additional: Option<ir::Value>, owner: &OwnerHost) -> Self {
        Self { host, cloud, model, streaming, think, model_label, additional, user_agent: owner.user_agent.clone() }
    }
    pub(crate) fn model_label(&self) -> &str { &self.model_label }
    pub(crate) fn captured(&self) -> CapturedOllamaConfig<'_> {
        CapturedOllamaConfig {
            host: &self.host, model: &self.model, streaming: self.streaming, think: self.think, browser_user_agent: &self.user_agent,
            additional: self.additional.as_ref(),
        }
    }
    pub(super) fn cloud(&self) -> Option<&CloudRequest> { self.cloud.as_ref() }
}

// The admitted store access. Each call runs on a blocking thread and holds nothing across HTTP.
pub(crate) trait OwnerStore: Send + Sync + 'static {
    fn segment(&self, work: &mut dyn FnMut(&mut PersistentStore)) -> StoreResult<()>;
    fn memory_cache(&self) -> StoreResult<NativeCache>;
}

pub(super) fn segment<T: Send + 'static>(access: &Arc<dyn OwnerStore>, work: impl FnOnce(&mut PersistentStore) -> StoreResult<T> + Send + 'static) -> JoinHandle<StoreResult<T>> {
    let access = Arc::clone(access);
    tokio::task::spawn_blocking(move || run_segment(&*access, work))
}

fn run_segment<T>(access: &dyn OwnerStore, work: impl FnOnce(&mut PersistentStore) -> StoreResult<T>) -> StoreResult<T> {
    let mut work = Some(work);
    let mut output = None;
    access.segment(&mut |store| if let Some(work) = work.take() { output = Some(work(store)); })?;
    output.unwrap_or_else(|| Err(invalid("segment-skipped")))
}

pub(super) async fn joined<T>(handle: JoinHandle<StoreResult<T>>) -> StoreResult<T> {
    handle.await.unwrap_or_else(|_| Err(invalid("segment-failed")))
}

#[derive(Clone)]
enum Pending {
    PreparingHard,
    Decision(TerminalDecision),
    StreamDecision { decision: TerminalDecision, closing: StreamClosing },
    // An offered output whose commit is unknown; recovery resolves it before choosing the decision.
    Offer { sequence: u64, output_hash: String, committed: TerminalDecision, uncommitted: TerminalDecision, stream: Option<StreamClosing> },
}

impl Pending {
    fn stream_closing(&self) -> Option<&StreamClosing> {
        match self {
            Self::StreamDecision { closing, .. } | Self::Offer { stream: Some(closing), .. } => Some(closing),
            _ => None,
        }
    }
}

#[derive(Clone)]
enum LifecyclePhase {
    Preparing { hard: Cancellation, user_stop: Cancellation },
    Ready,
}

struct Entry {
    scope: String,
    owner: Owner,
    lifecycle_id: String,
    // A liveness witness, not a strong reference that would keep an abandoned capability alive.
    live: Weak<()>,
    cancel: Cancellation,
    reason: Option<CancelReason>,
    phase: LifecyclePhase,
    output_lua: bool,
    stream: Option<Arc<LiveOutput>>,
    batch: bool,
    // Kept until the output is proved or a rowless settlement succeeds, including a deferred settlement.
    tool_calls: Option<Arc<ToolCallRecords>>,
    requested_hard: Option<CancelReason>,
    pending: Option<Pending>,
}

// Entries rotate: a failed resolution moves to the back. A slot is capacity reserved before preparation starts.
#[derive(Default)]
struct Registry { entries: Vec<Entry>, slots: Vec<String> }

fn registry() -> MutexGuard<'static, Registry> {
    static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(Registry::default())).lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Debug, Clone, Copy)]
pub(super) struct RegistryLimits { pub(super) capacity: usize, pub(super) pass: usize }

impl RegistryLimits {
    pub(super) const PRODUCTION: Self = Self { capacity: MAX_LIFECYCLES, pass: MAX_RECONCILED };
}

#[cfg(test)]
pub(super) fn preparation_control(scope: &str, ticket: &Ticket) -> Option<(Weak<()>, Cancellation)> {
    registry().entries.iter().find(|entry| entry.scope == scope && &entry.owner.ticket == ticket).map(|entry| {
        let control = match &entry.phase { LifecyclePhase::Preparing { hard, .. } => hard.clone(), LifecyclePhase::Ready => entry.cancel.clone() };
        (entry.live.clone(), control)
    })
}

pub(super) fn registered(scope: &str, ticket: &Ticket) -> bool {
    registry().entries.iter().any(|entry| entry.scope == scope && &entry.owner.ticket == ticket)
}

// The command saw this dropped preparing lifecycle's driver join after a hard stop the lifecycle heard while live, so
// recovery settles that stop instead of a loss. A live or already settled entry keeps its own state.
pub(super) fn retain_joined_preparing_hard(scope: &str, ticket: &Ticket) {
    if let Some(entry) = registry().entries.iter_mut().find(|entry| entry.scope == scope && &entry.owner.ticket == ticket) {
        if entry.live.strong_count() == 0 && entry.requested_hard.is_some() && matches!(entry.phase, LifecyclePhase::Preparing { .. }) {
            entry.pending.get_or_insert(Pending::PreparingHard);
        }
    }
}

// Capacity for one lifecycle; dropping it unused returns the capacity.
pub(super) struct Slot { scope: Option<String> }

impl Drop for Slot {
    fn drop(&mut self) {
        let Some(scope) = self.scope.take() else { return };
        let mut registry = registry();
        if let Some(index) = registry.slots.iter().position(|value| *value == scope) { registry.slots.remove(index); }
    }
}

// A full registry first settles every abandoned entry of this store; still full, it refuses before any record changes.
pub(super) fn admit(store: &mut PersistentStore, capacity: usize) -> StoreResult<Slot> {
    let scope = scope(store)?;
    for full_pass in [false, true] {
        if full_pass { reconcile_limited(store, usize::MAX, &mut resolve_owner)?; }
        let mut registry = registry();
        let used = registry.entries.iter().filter(|entry| entry.scope == scope).count()
            + registry.slots.iter().filter(|value| **value == scope).count();
        if used < capacity {
            registry.slots.push(scope.clone());
            return Ok(Slot { scope: Some(scope) });
        }
    }
    Err(invalid("lifecycle-limit"))
}

// Tickets are unique per journal, and a journal belongs to one device store.
pub(crate) fn scope(store: &PersistentStore) -> StoreResult<String> {
    Ok(store.device_store()?.connection().path().unwrap_or_default().to_owned())
}

pub(crate) struct Lifecycle { scope: String, ticket: Ticket, id: String, live: Option<Arc<()>>, cancel: Cancellation }

impl Lifecycle {
    // Registered before ReadyOwned is persisted, so a lost acknowledgement still leaves a recovery entry.
    #[cfg(test)]
    pub(super) fn register(slot: Slot, owner: &Owner) -> StoreResult<Self> {
        Self::register_with(slot, owner, Arc::new(()), LifecyclePhase::Ready)
    }
    pub(super) fn register_preparing(slot: Slot, owner: &Owner, live: Arc<()>, hard: Cancellation) -> StoreResult<Self> {
        Self::register_with(slot, owner, live, LifecyclePhase::Preparing { hard, user_stop: Cancellation::new() })
    }
    fn register_with(mut slot: Slot, owner: &Owner, live: Arc<()>, phase: LifecyclePhase) -> StoreResult<Self> {
        let scope = slot.scope.take().ok_or_else(|| invalid("lifecycle-slot"))?;
        let mut registry = registry();
        if let Some(index) = registry.slots.iter().position(|value| *value == scope) { registry.slots.remove(index); }
        if registry.entries.iter().any(|entry| entry.scope == scope && entry.owner.ticket == owner.ticket) { return Err(invalid("lifecycle-registered")); }
        let cancel = Cancellation::new();
        let id = uuid::Uuid::new_v4().to_string();
        registry.entries.push(Entry { scope: scope.clone(), owner: owner.clone(), lifecycle_id: id.clone(), live: Arc::downgrade(&live),
            cancel: cancel.clone(), reason: None, phase, output_lua: false, stream: None, batch: false, tool_calls: None, requested_hard: None, pending: None });
        Ok(Self { scope, ticket: owner.ticket.clone(), id, live: Some(live), cancel })
    }
    pub(super) fn observe_execution(&self, store: &PersistentStore) -> StoreResult<bool> {
        let owned = store.generation_execution(&self.ticket)?.is_some_and(|execution| execution.lifecycle_id == self.id);
        if owned {
            if let Some(entry) = registry().entries.iter_mut().find(|entry| self.owns(entry)) { entry.phase = LifecyclePhase::Ready; }
        }
        Ok(owned)
    }
    pub(super) fn flush_preparing(&self, store: &mut PersistentStore) -> StoreResult<Option<crate::persistent_store::generation::PreparingOwnership>> {
        flush_preparing(store, &self.scope, &self.ticket, &self.id)
    }
    pub(super) fn preparing_guard(&self) -> Arc<AtomicBool> { self.cancel.flag() }
    pub(super) fn preparing_cancel(&self) -> Cancellation { self.cancel.clone() }
    pub(super) fn preparing_user_stop(&self) -> Option<Cancellation> {
        let registry = registry();
        match &registry.entries.iter().find(|entry| self.owns(entry))?.phase {
            LifecyclePhase::Preparing { user_stop, .. } => Some(user_stop.clone()),
            LifecyclePhase::Ready => None,
        }
    }
    pub(super) fn id(&self) -> &str { &self.id }
    fn owns(&self, entry: &Entry) -> bool { entry.scope == self.scope && entry.owner.ticket == self.ticket && entry.lifecycle_id == self.id }
    fn retain_tool_calls(&self, records: Option<Arc<ToolCallRecords>>) {
        if let Some(entry) = registry().entries.iter_mut().find(|entry| self.owns(entry)) { entry.tool_calls = records; }
    }
    fn start_stream(&self, info: OutputInfo, batch: bool) -> Arc<LiveOutput> {
        let mut registry = registry();
        let entry = registry.entries.iter_mut().find(|entry| self.owns(entry)).expect("live owner registered");
        entry.batch = batch;
        let output = entry.stream.get_or_insert_with(|| Arc::new(LiveOutput::new(info)));
        if entry.cancel.is_cancelled() { output.freeze(); }
        output.clone()
    }
    fn reason(&self) -> CancelReason {
        registry().entries.iter().find(|entry| self.owns(entry)).and_then(|entry| entry.reason)
            .unwrap_or(match self.cancel.origin() { CancelOrigin::Owner => CancelReason::Lifecycle, CancelOrigin::Caller => CancelReason::User })
    }
    pub(super) fn release(mut self) {
        self.live = None;
        let mut registry = registry();
        if let Some(index) = registry.entries.iter().position(|entry| self.owns(entry)) {
            if let Some(stream) = registry.entries.remove(index).stream { stream.close(); }
        }
    }
    pub(super) fn retain_joined_preparing_hard(&self) {
        if let Some(entry) = registry().entries.iter_mut().find(|entry| self.owns(entry)) {
            if let Some(reason) = entry.requested_hard {
                let pending = match entry.phase {
                    LifecyclePhase::Preparing { .. } => Pending::PreparingHard,
                    LifecyclePhase::Ready => Pending::Decision(TerminalDecision::Cancelled { reason }),
                };
                entry.pending.get_or_insert(pending);
            }
        }
    }
    pub(super) fn defer_preparing_hard(self) { self.defer(Pending::PreparingHard); }
    pub(super) fn defer_decision(self, decision: TerminalDecision) { self.defer(Pending::Decision(decision)); }
    /// Stops this lifecycle hard for `reason` while its driver holds it, as a caller's cancellation does.
    pub(super) fn hard_stopper(&self, reason: CancelReason) -> impl Fn() + Send + Sync + 'static {
        let (scope, ticket) = (self.scope.clone(), self.ticket.clone());
        move || { signal_live(&scope, &ticket, reason); }
    }
    fn defer(mut self, pending: Pending) {
        if let Some(entry) = registry().entries.iter_mut().find(|entry| self.owns(entry)) {
            entry.pending = Some(pending);
            if let Some(stream) = entry.stream.take() { stream.close(); }
        }
        self.live = None;
    }
}

impl Drop for Lifecycle {
    // Losing the capability only marks it abandoned; recovery settles it later without HTTP.
    fn drop(&mut self) {
        if self.live.take().is_some() {
            if let Some(entry) = registry().entries.iter_mut().find(|entry| self.owns(entry)) {
                if let Some(stream) = &entry.stream { stream.close(); }
                if let LifecyclePhase::Preparing { hard, .. } = &entry.phase { hard.cancel_as(CancelOrigin::Owner); }
            }
            self.cancel.cancel_as(CancelOrigin::Owner);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Presence { Live, Abandoned, Absent }

// Signals the live transport first; the store decision and settlement follow.
pub(crate) fn signal(scope: &str, ticket: &Ticket, reason: CancelReason) -> Presence {
    signal_with_output(scope, ticket, reason).0
}

pub(super) fn signal_with_output(scope: &str, ticket: &Ticket, reason: CancelReason) -> (Presence, Option<(Owner, StreamClosing)>) {
    signal_from(scope, ticket, reason, SignalTarget::Any)
}

// Signals only a lifecycle its driver still holds. A dropped one is left to its recovery, which a stop it never heard
// does not decide.
pub(crate) fn signal_live(scope: &str, ticket: &Ticket, reason: CancelReason) -> Presence {
    signal_from(scope, ticket, reason, SignalTarget::Live).0
}

// A delayed page release must never cancel a primary that has already taken ownership.
pub(super) fn signal_preparing_page_loss(scope: &str, ticket: &Ticket) {
    signal_from(scope, ticket, CancelReason::Authority, SignalTarget::Preparing);
}

enum SignalTarget { Any, Live, Preparing }

fn signal_from(scope: &str, ticket: &Ticket, reason: CancelReason, target: SignalTarget) -> (Presence, Option<(Owner, StreamClosing)>) {
    let mut registry = registry();
    let Some(entry) = registry.entries.iter_mut().find(|entry| entry.scope == scope && &entry.owner.ticket == ticket) else { return (Presence::Absent, None) };
    let live = entry.live.strong_count() != 0;
    if !matches!(target, SignalTarget::Any) && !live { return (Presence::Abandoned, None); }
    if matches!(target, SignalTarget::Preparing) && matches!(entry.phase, LifecyclePhase::Ready) { return (Presence::Absent, None); }
    let closing = entry.stream.as_ref().map(|stream| StreamClosing { output: stream.freeze() })
        .or_else(|| entry.pending.as_ref().and_then(Pending::stream_closing).cloned())
        .map(|stream| (entry.owner.clone(), stream));
    entry.reason.get_or_insert(reason);
    let origin = if reason == CancelReason::Lifecycle { CancelOrigin::Owner } else { CancelOrigin::Caller };
    match &mut entry.phase {
        LifecyclePhase::Preparing { hard, .. } if reason != CancelReason::User => {
            entry.requested_hard.get_or_insert(reason);
            hard.cancel_as(origin);
            entry.cancel.cancel_as(origin);
        }
        LifecyclePhase::Preparing { .. } => {}
        LifecyclePhase::Ready if reason == CancelReason::User && entry.output_lua => {}
        LifecyclePhase::Ready => entry.cancel.cancel_as(origin),
    }
    (if live { Presence::Live } else { Presence::Abandoned }, closing)
}

// Delivery races every output offer against cancellation. Let a running buffered Lua handler
// finish on a user Stop, including its open questions. A hard stop still wins immediately.
pub(super) struct OutputLua<'a>(&'a Cancellation);

impl<'a> OutputLua<'a> {
    pub(super) fn begin(cancel: &'a Cancellation) -> Self {
        if let Some(entry) = registry().entries.iter_mut().find(|entry| Arc::ptr_eq(&entry.cancel.flag(), &cancel.flag())) {
            entry.output_lua = true;
        }
        Self(cancel)
    }

    pub(super) fn lost(&self) {
        if let Some(entry) = registry().entries.iter_mut().find(|entry| Arc::ptr_eq(&entry.cancel.flag(), &self.0.flag())) {
            entry.reason.get_or_insert(CancelReason::Authority);
            entry.cancel.cancel();
        }
    }
}

impl Drop for OutputLua<'_> {
    fn drop(&mut self) {
        if let Some(entry) = registry().entries.iter_mut().find(|entry| Arc::ptr_eq(&entry.cancel.flag(), &self.0.flag())) {
            entry.output_lua = false;
            if entry.reason == Some(CancelReason::User) { entry.cancel.cancel(); }
        }
    }
}

// A soft signal follows the durable User decision, so the driver can commit partial preparation.
pub(super) fn signal_preparing_user_stop(scope: &str, ticket: &Ticket) {
    let registry = registry();
    if let Some(Entry { phase: LifecyclePhase::Preparing { user_stop, .. }, .. }) =
        registry.entries.iter().find(|entry| entry.scope == scope && &entry.owner.ticket == ticket) {
        user_stop.cancel();
    }
}

fn flush_preparing(store: &mut PersistentStore, scope: &str, ticket: &Ticket, id: &str)
    -> StoreResult<Option<crate::persistent_store::generation::PreparingOwnership>> {
    let pending_hard = registry().entries.iter().find(|entry| entry.scope == scope && &entry.owner.ticket == ticket && entry.lifecycle_id == id)
        .and_then(|entry| entry.requested_hard);
    let mut preparing = store.generation_preparing(ticket)?;
    if let (Some(reason), Some(current)) = (pending_hard, &preparing) {
        if current.lifecycle_id == id && !current.hard_cancel {
            store.generation_cancel_for(ticket, reason)?;
            preparing = store.generation_preparing(ticket)?;
        }
    }
    if preparing.is_none() {
        if let Some(execution) = store.generation_execution(ticket)? {
            if execution.lifecycle_id == id {
                if let Some(reason) = pending_hard { store.generation_cancel_for(ticket, reason)?; }
                let durable = store.generation_execution(ticket)?.and_then(|execution| execution.cancel);
                if let Some(entry) = registry().entries.iter_mut().find(|entry| entry.scope == scope && &entry.owner.ticket == ticket && entry.lifecycle_id == id) {
                    if let Some(reason) = durable { entry.reason = Some(reason); }
                }
            }
        }
    }
    if let Some(current) = &preparing {
        if current.lifecycle_id == id {
            if let Some(entry) = registry().entries.iter_mut().find(|entry| entry.scope == scope && &entry.owner.ticket == ticket && entry.lifecycle_id == id) {
                entry.reason = current.cancel;
                if current.hard_cancel {
                    if let LifecyclePhase::Preparing { hard, .. } = &entry.phase { hard.cancel_as(CancelOrigin::Caller); }
                    entry.cancel.cancel_as(CancelOrigin::Caller);
                }
            }
        }
    }
    Ok(preparing)
}

pub(super) enum ReadyConfig {
    Ollama(ReadyOllamaConfig),
    Compatible { provider: CompatibleProvider, messages: Vec<PromptMessage>, before_request: bool, base_label: Option<String>, first_system: bool },
}

fn schema_failure(error: ir::stage::StageError) -> Failure {
    use ir::stage::StageError;
    let message = match error {
        StageError::Cancelled => return Failure::Cancelled,
        StageError::Limit(std::borrow::Cow::Borrowed(kind)) => return Failure::Limit(kind),
        StageError::Invalid(message) => message.encode_utf16().take(MAX_DIAGNOSTIC_UNITS).collect(),
        _ => "Could not evaluate JSON schema".encode_utf16().collect(),
    };
    super::provider_http::diagnostic("type", Stage::Request, Some("json-schema"), None, Some(message))
}

pub(super) enum CompatibleProvider {
    OpenAiCompatible(Box<OpenAiConfig>),
    Anthropic(Box<AnthropicConfig>),
    Gemini(Box<GeminiConfig>),
    Mistral(Box<MistralConfig>),
    TextTemplate(Box<TextTemplateConfig>),
    NovelAi(Box<NovelAiConfig>),
    NovelList(Box<NovelListConfig>),
    LegacyInstruct(Box<LegacyInstructConfig>),
    Echo(Box<EchoConfig>),
    Cohere(Box<CohereConfig>),
    Plugin(Box<PluginConfig>),
}

impl CompatibleProvider {
    pub(super) fn apply_schema(&mut self, schema: Option<&mut RequestSchema>, preview: bool, budget: &Budget) -> Result<(), Failure> {
        let Some(schema) = schema else { return Ok(()) };
        let send_schema = match self {
            Self::OpenAiCompatible(config) => config.sends_schema(),
            Self::Gemini(config) if !config.has_retry_request() => true,
            Self::Anthropic(config) if !preview && !config.is_streaming() => false,
            _ => return Ok(()),
        };
        let (schema, extract) = schema.resolve(send_schema, preview, budget).map_err(schema_failure)?;
        match self {
            Self::OpenAiCompatible(config) => config.set_schema(schema, extract),
            Self::Gemini(config) => config.set_schema(schema, extract),
            Self::Anthropic(config) => { config.set_extract_json(extract); }
            _ => unreachable!(),
        }
        Ok(())
    }

    pub(super) fn attempts(&self) -> BufferedAttempts {
        match self {
            Self::OpenAiCompatible(config) => BufferedAttempts::OpenAi { remaining: config.retry_count() },
            Self::Mistral(config) => BufferedAttempts::OpenAi { remaining: config.retry_count() },
            Self::TextTemplate(config) => BufferedAttempts::OpenAi { remaining: config.retry_count() },
            Self::NovelAi(config) => BufferedAttempts::OpenAi { remaining: config.retry_count() },
            Self::NovelList(config) => BufferedAttempts::OpenAi { remaining: config.retry_count() },
            Self::LegacyInstruct(config) => BufferedAttempts::OpenAi { remaining: config.retry_count() },
            // `requestEcho` always succeeds, and a stopped wait is not retried.
            Self::Echo(_) => BufferedAttempts::OpenAi { remaining: 0 },
            Self::Anthropic(config) => BufferedAttempts::Anthropic { rule: config.attempt_rule(), tries: 0.0 },
            Self::Gemini(config) if config.is_vertex() => BufferedAttempts::Vertex { rule: config.attempt_rule(), tries: 0.0 },
            Self::Gemini(config) => BufferedAttempts::Gemini { rule: config.attempt_rule(), tries: 0.0 },
            Self::Plugin(config) => BufferedAttempts::OpenAi { remaining: config.retry_count() },
            Self::Cohere(config) => BufferedAttempts::OpenAi { remaining: config.retry_count() },
        }
    }

    pub(super) async fn generate(&mut self, prompt: Vec<PromptMessage>, limits: TransportLimits, context: &TransportContext,
        sink: &mut dyn OutputSink) -> (transport::Outcome, bool, bool) {
        self.generate_with_tools(prompt, None, None, limits, context, sink).await
    }

    async fn generate_with_tools(&mut self, prompt: Vec<PromptMessage>, tools: Option<&mut ToolSession>, schema: Option<&mut RequestSchema>,
        limits: TransportLimits, context: &TransportContext, sink: &mut dyn OutputSink) -> (transport::Outcome, bool, bool) {
        if let Self::OpenAiCompatible(config) = self {
            // The catalog runs on each attempt. A failed lookup throws before a provider reply or fallback.
            if let Err(failure) = Box::pin(config.resolve_openrouter(limits, context)).await {
                return (transport::Delivery::new(context, sink).settle(Err(failure)), false, false);
            }
        }
        if let Err(failure) = self.apply_schema(schema, false, &context.budget) {
            return (transport::Delivery::new(context, sink).settle(Err(failure)), false, false);
        }
        match self {
            Self::OpenAiCompatible(config) => {
                if config.is_streaming() {
                    let (outcome, allow_retry) = Box::pin(openai_transport::generate_streamed(prompt, config, limits, context, sink)).await;
                    (outcome, false, allow_retry)
                } else {
                    (Box::pin(openai_transport::generate_with_tools(prompt, config, tools, limits, context, sink)).await, false, true)
                }
            }
            Self::Gemini(config) => Box::pin(gemini_transport::generate(prompt, config, limits, context, sink)).await,
            Self::Anthropic(config) if config.is_streaming() =>
                Box::pin(anthropic_transport::generate_streamed(prompt, config, limits, context, sink)).await,
            Self::Anthropic(config) => {
                let (outcome, overloaded) = Box::pin(anthropic_transport::generate(prompt, config, limits, context, sink)).await;
                (outcome, overloaded, true)
            }
            Self::Mistral(config) => (Box::pin(mistral_transport::generate(prompt, config, limits, context, sink)).await, false, true),
            Self::TextTemplate(config) => Box::pin(text_template_transport::generate(prompt, config, limits, context, sink)).await,
            Self::NovelAi(config) => (Box::pin(novelai_transport::generate(prompt, config, limits, context, sink)).await, false, true),
            Self::NovelList(config) => (Box::pin(novellist_transport::generate(prompt, config, limits, context, sink)).await, false, true),
            Self::LegacyInstruct(config) =>
                (Box::pin(legacy_instruct_transport::generate(prompt, config, limits, context, sink)).await, false, true),
            Self::Echo(config) => (Box::pin(echo_transport::generate(config, limits, context, sink)).await, false, false),
            Self::Plugin(_) => unreachable!("plugin providers dispatch through the host port"),
            Self::Cohere(config) => (Box::pin(cohere_transport::generate(prompt, config, limits, context, sink)).await, false, true),
        }
    }
}

impl ReadyConfig {
    fn is_streaming(&self) -> bool {
        match self {
            Self::Ollama(config) => config.streaming,
            Self::Compatible { provider: CompatibleProvider::OpenAiCompatible(config), .. } => config.is_streaming(),
            Self::Compatible { provider: CompatibleProvider::Anthropic(config), .. } => config.is_streaming(),
            Self::Compatible { provider: CompatibleProvider::Gemini(config), .. } => config.is_streaming(),
            Self::Compatible { provider: CompatibleProvider::Mistral(_), .. } => false,
            Self::Compatible { provider: CompatibleProvider::TextTemplate(_), .. } => false,
            Self::Compatible { provider: CompatibleProvider::NovelAi(_) | CompatibleProvider::NovelList(_)
                | CompatibleProvider::LegacyInstruct(_) | CompatibleProvider::Echo(_), .. } =>
                false,
            Self::Compatible { provider: CompatibleProvider::Cohere(_) | CompatibleProvider::Plugin(_), .. } => false,
        }
    }

    fn label(&self) -> String {
        match self {
            Self::Ollama(config) => {
                let prefix = if config.cloud.is_some() { "Ollama Cloud " } else { OLLAMA_MODEL_LABEL_PREFIX };
                format!("{prefix}{}", config.model_label())
            }
            Self::Compatible { base_label: Some(label), .. } => label.clone(),
            Self::Compatible { provider, .. } => match provider {
                CompatibleProvider::OpenAiCompatible(config) => config.model_label(),
                CompatibleProvider::Anthropic(config) => config.model_label(),
                CompatibleProvider::Gemini(config) => config.model_label(),
                CompatibleProvider::Mistral(config) => config.model_label(),
                CompatibleProvider::TextTemplate(config) => config.model_label(),
                CompatibleProvider::NovelAi(config) => config.model_label(),
                CompatibleProvider::NovelList(config) => config.model_label(),
                CompatibleProvider::LegacyInstruct(config) => config.model_label(),
                CompatibleProvider::Echo(config) => config.model_label(),
                CompatibleProvider::Cohere(config) => config.model_label(),
                CompatibleProvider::Plugin(config) => config.model_label(),
            },
        }
    }
}

pub(crate) struct ReadyOllama {
    variables: super::preparation_effects::PreparedVariablePlan,
    owner: Owner,
    lifecycle: Lifecycle,
    prepared: PreparedOllamaTurn,
    config: ReadyConfig,
    status: Status,
    response: owner_response::Response,
    after_request: bool,
    preparation_only_bans: bool,
    preparation_retention: Option<super::preparation_owner::PreparationRetention>,
    host_port: Option<Arc<HostPort>>,
    edit_output: bool,
    body_intercepters: bool,
    tools: Option<SendTools>,
}

/// What a send lists and calls its tools with: the MCP owner and the `Math.random` of `internal:dice`.
pub(super) struct SendTools {
    registry: McpOwner,
    rng: Box<dyn ir::rng::Rng + Send>,
    alerts: Option<Arc<dyn Fn(String) + Send + Sync>>,
}

impl std::fmt::Debug for ReadyOllama {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("ReadyOllama").field("status", &self.status).finish_non_exhaustive()
    }
}

impl ReadyOllama {
    pub(super) fn set_output_notice(&mut self, host: &OwnerHost) {
        self.response.set_output_notices(host.output_listener_notice.clone(), host.output_trigger_notice.clone());
        if let Some(notice) = &host.regex_notice { self.response.set_regex_notice(notice.clone()); }
        self.response.set_speech(host.speech.clone());
        self.response.user_agent = host.user_agent.clone();
        self.apply_ban_updates(host.ban_updates.as_ref().map(|(updates, _)| updates));
    }

    pub(super) fn apply_ban_updates(&mut self, updates: Option<&super::aux_request::BanUpdates>) {
        if self.preparation_only_bans {
            if !self.prepared.banned.is_empty() { self.prepared.banned = Default::default(); }
        } else if let Some(banned) = updates.and_then(|updates| updates.borrow().clone()) {
            self.prepared.banned = banned;
        }
    }

    pub(super) fn new(owner: Owner, lifecycle: Lifecycle, prepared: PreparedOllamaTurn, config: ReadyConfig, status: Status,
        snapshot: super::inputs::PreparationSnapshot, variables: super::preparation_effects::PreparedVariablePlan) -> Self {
        let streaming = config.is_streaming();
        let preparation_only_bans = streaming || matches!(&config, ReadyConfig::Compatible { provider: CompatibleProvider::NovelList(_), .. })
            || super::profile::multi_gen(&snapshot);
        let after_request = snapshot.host.as_ref().is_some_and(|host| host.has_after_request(streaming));
        let body_intercepters = snapshot.host.as_ref().is_some_and(|host| host.has_body_intercepters());
        let response = owner_response::Response::new(snapshot, status.message_id.clone());
        let edit_output = response.has_edit_output();
        Self { variables, owner, lifecycle, prepared, config, status, response, after_request, preparation_retention: None, host_port: None,
            edit_output, body_intercepters, preparation_only_bans, tools: None }
    }
    /// Lists the send's tools through `registry` once its request is claimed.
    pub(super) fn attach_tools(&mut self, registry: McpOwner) {
        self.tools = Some(SendTools { registry, rng: Box::new(ir::rng::OsEntropy), alerts: None });
    }
    pub(super) fn set_tool_alert_sink(&mut self, sink: Arc<dyn Fn(String) + Send + Sync>) {
        if let Some(tools) = &mut self.tools { tools.alerts = Some(sink); }
    }
    #[cfg(test)]
    pub(super) fn attach_tools_with(&mut self, registry: McpOwner, rng: Box<dyn ir::rng::Rng + Send>) {
        self.tools = Some(SendTools { registry, rng, alerts: None });
    }
    #[cfg(test)]
    pub(super) fn pin_response_entropy(&mut self, entropy: super::cbs::Entropy) { self.response.pin_entropy(entropy); }
    #[cfg(test)]
    pub(super) fn set_prepared_variables(&mut self, variables: super::preparation_effects::PreparedVariablePlan) { self.variables = variables; }
    pub(super) fn attach_host_port(&mut self, port: impl FnOnce() -> Option<Arc<HostPort>>) {
        if self.response.answers_page_calls() || self.after_request || self.prepared.before_request.is_some()
            || matches!(self.config, ReadyConfig::Compatible { provider: CompatibleProvider::Plugin(_), .. })
            || matches!(self.config, ReadyConfig::Compatible { before_request: true, .. }) || self.edit_output || self.body_intercepters {
            self.host_port = port();
        }
    }
    pub(super) fn attach_lua_search(&mut self, cache: Option<NativeCache>, embedding: Option<Arc<HostPort>>) {
        self.response.lua_cache = cache;
        self.response.lua_embedding = embedding;
    }
    pub(super) fn keeps_embedding_port(&self) -> bool { self.response.lua_embedding.is_some() }
    pub(super) fn retain_preparation(&mut self, retention: super::preparation_owner::PreparationRetention) {
        self.preparation_retention = Some(retention);
    }
    #[cfg(test)]
    pub(super) fn preparation_budget(&self) -> Option<Budget> { self.preparation_retention.as_ref().map(|retention| retention.budget()) }
    pub(crate) fn ticket(&self) -> &Ticket { &self.owner.ticket }
    pub(crate) fn status(&self) -> &Status { &self.status }
    #[cfg(test)]
    pub(crate) fn config(&self) -> &ReadyOllamaConfig {
        match &self.config {
            ReadyConfig::Ollama(config) => config,
            ReadyConfig::Compatible { .. } => panic!("expected Ollama configuration"),
        }
    }
    #[cfg(test)]
    pub(super) fn set_openai_direct_test_url(&mut self, url: String) {
        let ReadyConfig::Compatible { provider: CompatibleProvider::OpenAiCompatible(config), .. } = &mut self.config else {
            panic!("expected the stored preset to select OpenAI Chat Completions");
        };
        config.set_direct_test_url(url);
    }

    #[cfg(test)]
    pub(super) fn set_openrouter_test_origin(&mut self, origin: &str) {
        self.set_openai_direct_test_url(format!("{origin}/api/v1/chat/completions"));
    }

    #[cfg(test)]
    pub(super) fn set_nanogpt_test_origin(&mut self, origin: &str) {
        let ReadyConfig::Compatible { provider: CompatibleProvider::OpenAiCompatible(config), .. } = &mut self.config else {
            panic!("expected the stored preset to select NanoGPT Chat Completions");
        };
        config.set_nanogpt_test_origin(origin);
    }

    #[cfg(test)]
    pub(super) fn set_deepseek_test_origin(&mut self, origin: &str) {
        self.set_openai_direct_test_url(format!("{origin}/beta/chat/completions"));
    }

    #[cfg(test)]
    pub(super) fn set_deepinfra_test_origin(&mut self, origin: &str) {
        self.set_openai_direct_test_url(format!("{origin}/v1/openai/chat/completions"));
    }

    #[cfg(test)]
    pub(super) fn set_anthropic_test_url(&mut self, url: String) {
        let ReadyConfig::Compatible { provider: CompatibleProvider::Anthropic(config), .. } = &mut self.config else {
            panic!("expected the stored preset to select Anthropic");
        };
        config.set_direct_test_url(url);
    }

    #[cfg(test)]
    pub(super) fn set_anthropic_batch_test_timing(&mut self, wait_ms: u64, elapsed_ms: i64, cancel_timeout_ms: u64) {
        let ReadyConfig::Compatible { provider: CompatibleProvider::Anthropic(config), .. } = &mut self.config else {
            panic!("expected the stored preset to select Anthropic");
        };
        config.set_batch_test_timing(wait_ms, elapsed_ms);
        config.set_batch_cancel_timeout(cancel_timeout_ms);
    }

    #[cfg(test)]
    pub(super) fn set_bedrock_test_origin(&mut self, origin: &str, now_ms: i64) {
        let ReadyConfig::Compatible { provider: CompatibleProvider::Anthropic(config), .. } = &mut self.config else {
            panic!("expected the stored preset to select Bedrock Claude");
        };
        config.set_bedrock_test_origin(origin, now_ms);
    }

    #[cfg(test)]
    pub(super) fn set_gemini_test_origin(&mut self, origin: &str) {
        let ReadyConfig::Compatible { provider: CompatibleProvider::Gemini(config), .. } = &mut self.config else {
            panic!("expected the stored preset to select Gemini");
        };
        config.set_test_origin(origin);
    }

    #[cfg(test)]
    pub(super) fn set_vertex_test_origin(&mut self, origin: &str, now_ms: i64) {
        let ReadyConfig::Compatible { provider: CompatibleProvider::Gemini(config), .. } = &mut self.config else {
            panic!("expected the stored preset to select Vertex");
        };
        assert!(config.is_vertex());
        config.set_test_origin(origin);
        config.set_test_time_ms(now_ms);
    }

    #[cfg(test)]
    pub(super) fn set_google_count_test_origin(&mut self, origin: &str) {
        self.response.set_count_origin(url::Url::parse(origin).unwrap());
    }

    #[cfg(test)]
    pub(super) fn set_mistral_test_origin(&mut self, origin: &str) {
        let ReadyConfig::Compatible { provider: CompatibleProvider::Mistral(config), .. } = &mut self.config else {
            panic!("expected the stored preset to select Mistral");
        };
        config.set_test_origin(origin);
    }

    #[cfg(test)]
    pub(super) fn pin_template_clock(&mut self, now: f64) {
        let ReadyConfig::Compatible { provider: CompatibleProvider::TextTemplate(config), .. } = &mut self.config else {
            panic!("expected the stored preset to select a text template");
        };
        config.clock = Box::new(ir::clock::Fixed(now));
    }

    #[cfg(test)]
    pub(super) fn set_horde_test_origin(&mut self, origin: &str) -> Arc<tokio::sync::Notify> {
        let ReadyConfig::Compatible { provider: CompatibleProvider::TextTemplate(config), .. } = &mut self.config else {
            panic!("expected the stored preset to select a text template");
        };
        let waiting = Arc::new(tokio::sync::Notify::new());
        config.horde_loopback = Some(super::horde_transport::Loopback::new(origin, waiting.clone()));
        waiting
    }

    #[cfg(test)]
    pub(super) fn set_novelai_test_origin(&mut self, origin: &str) {
        let ReadyConfig::Compatible { provider: CompatibleProvider::NovelAi(config), .. } = &mut self.config else {
            panic!("expected the stored preset to select NovelAI");
        };
        config.set_test_origin(origin);
    }

    #[cfg(test)]
    pub(super) fn set_novellist_test_origin(&mut self, origin: &str) {
        let ReadyConfig::Compatible { provider: CompatibleProvider::NovelList(config), .. } = &mut self.config else {
            panic!("expected the stored preset to select NovelList");
        };
        config.set_test_origin(origin);
    }

    #[cfg(test)]
    pub(super) fn set_legacy_instruct_test_origin(&mut self, origin: &str) {
        let ReadyConfig::Compatible { provider: CompatibleProvider::LegacyInstruct(config), .. } = &mut self.config else {
            panic!("expected the stored preset to select OpenAI legacy instruct");
        };
        config.set_test_origin(origin);
    }

    #[cfg(test)]
    pub(super) fn set_cohere_test_origin(&mut self, origin: &str) {
        let ReadyConfig::Compatible { provider: CompatibleProvider::Cohere(config), .. } = &mut self.config else {
            panic!("expected the stored preset to select Cohere");
        };
        config.set_test_origin(origin);
    }

    #[cfg(test)]
    pub(super) fn set_streaming(&mut self) {
        let ReadyConfig::Ollama(config) = &mut self.config else { panic!("expected Ollama configuration"); };
        config.streaming = true;
    }

    #[cfg(test)]
    pub(super) fn set_cloud_test_origin(&mut self, origin: &str) {
        let config = match &mut self.config {
            ReadyConfig::Ollama(config) => config,
            ReadyConfig::Compatible { provider: CompatibleProvider::Anthropic(config), .. } => return config.set_cloud_test_origin(origin),
            ReadyConfig::Compatible { provider: CompatibleProvider::OpenAiCompatible(config), .. } => return config.set_cloud_test_origin(origin),
            ReadyConfig::Compatible { .. } => panic!("expected an Ollama Cloud configuration"),
        };
        config.cloud.as_mut().expect("expected captured Cloud configuration").use_loopback(origin, None);
        config.host = origin.to_owned();
    }

    #[cfg(test)]
    pub(super) fn set_openai_config(&mut self, config: OpenAiConfig, messages: Vec<ir::chat::PromptMessage>) {
        self.set_buffered_config(CompatibleProvider::OpenAiCompatible(Box::new(config)), messages);
    }

    #[cfg(test)]
    pub(super) fn set_buffered_config(&mut self, provider: CompatibleProvider, messages: Vec<PromptMessage>) {
        let before_request = self.prepared.before_request.take().is_some();
        self.config = ReadyConfig::Compatible { provider, messages, before_request, base_label: None, first_system: false };
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Diagnostic {
    pub(crate) failure: FailureDescriptor,
    // Bounded diagnostic text as UTF-16 units; response bodies are never retained here.
    pub(crate) message: Option<Vec<u16>>,
    pub(crate) prefix: Option<&'static str>,
}

#[derive(Debug)]
pub(crate) struct OwnerExecution {
    // An error leaves the recovery obligation in the lifecycle registry for `resolve_owner`.
    pub(crate) result: StoreResult<Status>,
    pub(crate) dispatch_id: Option<String>,
    pub(crate) output: Option<OutputReceipt>,
    pub(crate) diagnostic: Option<Diagnostic>,
    // The `@@emo` names of the committed reply, for the WebView's `CharEmotion`; never journaled.
    pub(crate) emotions: Vec<String>,
    // The `alertError` texts of the tool rounds, for the WebView to show; never journaled.
    pub(crate) tool_alerts: Vec<String>,
}

fn token(value: &str) -> Option<String> {
    (!value.is_empty() && value.len() <= 64 && value.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')))
        .then(|| value.to_owned())
}

fn stage_token(stage: Stage) -> &'static str {
    match stage {
        Stage::Request => "request", Stage::Headers => "headers", Stage::Body => "body", Stage::BufferedJson => "buffered-json",
        Stage::StreamJson => "stream-json", Stage::SdkIterator => "sdk-iterator", Stage::Transform => "transform",
        Stage::Credit => "credit", Stage::Offer => "offer",
    }
}

fn compat_detail(error: &CompatError) -> &'static str {
    match error {
        CompatError::Syntax { .. } => "syntax", CompatError::Type { operation } => *operation, CompatError::Limit(kind) => *kind,
        CompatError::Cancelled => "cancelled", CompatError::Allocation => "allocation", CompatError::IsolatedUtf16 => "isolated-utf16",
        CompatError::DecoderFinished => "decoder-finished", CompatError::Invariant(kind) => *kind,
    }
}

fn decode_detail(error: &DecodeError) -> &'static str {
    match error {
        DecodeError::Cancelled => "cancelled", DecodeError::Limit(kind) => *kind, DecodeError::Allocation => "allocation",
        DecodeError::Compat(error) => compat_detail(error), DecodeError::Reader(_) => "reader", DecodeError::InvalidLimits => "invalid-limits",
        DecodeError::Codec { coding, .. } | DecodeError::NoProgress(coding) => match coding {
            Coding::Gzip => "gzip", Coding::Deflate => "deflate", Coding::Brotli => "br", Coding::Zstd => "zstd" },
    }
}

pub(super) fn units(text: &Text) -> Vec<u16> { text.units().take(MAX_DIAGNOSTIC_UNITS).collect() }

// The journal keeps the typed class; the live message stays in this result only.
pub(super) fn transport_failure(failure: &Failure) -> Diagnostic {
    let classified = |category: &str, detail: Option<&str>, stage: Option<Stage>| FailureDescriptor {
        category: category.into(), detail: detail.and_then(token), stage: stage.map(|stage| stage_token(stage).into()), http_status: None };
    if let Failure::Provider { category, stage, detail, status, message, prefix } = failure {
        let mut failure = classified(category, *detail, Some(*stage));
        failure.http_status = status.filter(|code| (100..=599).contains(code));
        return Diagnostic { failure, message: message.clone(), prefix: *prefix };
    }
    let (failure, message) = match failure {
        Failure::Limit(kind) => (classified("limit", Some(*kind), None), None),
        Failure::Allocation => (classified("limit", Some("allocation"), None), None),
        Failure::Compat { stage, error: CompatError::Syntax { byte } } => (
            classified("decode", Some("syntax"), Some(*stage)),
            Some(format!("Invalid JSON at byte {byte}").encode_utf16().take(MAX_DIAGNOSTIC_UNITS).collect()),
        ),
        Failure::Compat { stage, error } => (classified("compat", Some(compat_detail(error)), Some(*stage)), None),
        Failure::Decode(error) => (
            classified("decode", Some(decode_detail(error)), Some(Stage::Body)),
            Some(format!("Response decoding failed ({})", decode_detail(error)).encode_utf16().take(MAX_DIAGNOSTIC_UNITS).collect()),
        ),
        Failure::Provider { .. } => unreachable!(),
        Failure::Network { stage } => (classified("network", None, Some(*stage)), None),
        Failure::Type { stage, operation } => (classified("type", Some(*operation), Some(*stage)), None),
        Failure::Sdk { stage, message } => (classified("sdk", None, Some(*stage)), Some(units(message))),
        Failure::Http { status_code, message, body_failure, .. } => {
            let detail = body_failure.map(|value| match value { BodyFailure::Reader => "reader", BodyFailure::Codec => "codec", BodyFailure::Json => "json", BodyFailure::Property => "property" });
            let mut failure = classified("http", detail, None);
            failure.http_status = (100..=599).contains(status_code).then_some(*status_code);
            (failure, Some(units(message)))
        }
        Failure::Consumer { stage } => (classified("consumer", None, Some(*stage)), None),
        Failure::DeliveryUnknown => (classified("consumer", Some("delivery-unknown"), Some(Stage::Offer)), None),
        Failure::InvalidHost => (classified("type", Some("invalid-host"), Some(Stage::Request)), None),
        Failure::Userinfo => (classified("type", Some("userinfo"), Some(Stage::Request)), None),
        Failure::Cancelled | Failure::ConsumerCancelled => (classified("consumer", Some("cancelled"), None), None),
    };
    Diagnostic { failure, message, prefix: None }
}

enum Offered { Committed(OutputReceipt), Uncommitted { closed: bool }, Unresolved }

struct PendingOffer { sequence: u64, output_hash: String, failure: Option<FailureDescriptor>, handle: JoinHandle<StoreResult<Offered>> }

enum OfferState {
    Idle,
    Pending(PendingOffer),
    Committed { sequence: u64, output_hash: String, receipt: OutputReceipt, failure: Option<FailureDescriptor> },
    Uncommitted,
    Unresolved { sequence: u64, output_hash: String, failure: Option<FailureDescriptor> },
}

// One segment admits the checkpoint and resolves its exact receipt; the store gate is its linearization point.
fn offer_segment(store: &mut PersistentStore, owner: &Owner, checkpoint: &Checkpoint, output_hash: &str,
    effects: &PreparedVariablePlan, info: &OutputInfo, streaming: bool, rows: CheckpointRows, inlays: &[String]) -> StoreResult<Offered> {
    let (resolution, closed) = if streaming {
        let Some(resolution) = store.generation_offer_stream_output(owner, checkpoint, output_hash, effects, info)? else {
            return Ok(Offered::Uncommitted { closed: true });
        };
        (resolution, false)
    } else {
        let written = store.generation_output_commit_with_inlays(owner, checkpoint, effects, info, rows, inlays);
        let closed = matches!(&written, Err(error) if is_code(error, "execution-closed"));
        (store.generation_resolve_output(owner, checkpoint.sequence, output_hash)?, closed)
    };
    Ok(match resolution {
        OutputResolution::Committed(receipt) => Offered::Committed(receipt),
        OutputResolution::Uncommitted => Offered::Uncommitted { closed },
        OutputResolution::Unresolved => Offered::Unresolved,
    })
}

// The first choice must be durable before the next host call. Resolve a lost acknowledgement by
// its exact receipt without replaying the write. Neither outcome decides terminal delivery.
fn offer_first_choice(access: &dyn OwnerStore, owner: &Owner, info: &OutputInfo, role: ir::chat::MessageRole, text: &str)
    -> Result<OutputReceipt, Refusal> {
    let checkpoint = Checkpoint { sequence: 1, text: text.to_owned() };
    let rows = CheckpointRows::FirstChoice { role };
    let hash = rows.hash(text);
    let offered = run_segment(access, |store| offer_segment(store, owner, &checkpoint, &hash,
        &PreparedVariablePlan::default(), info, false, rows, &[]));
    match offered {
        Ok(Offered::Committed(receipt)) => Ok(receipt),
        Ok(Offered::Uncommitted { closed: true }) => Err(Refusal::Cancelled),
        Ok(Offered::Uncommitted { closed: false }) => Err(Refusal::Failed(descriptor("consumer", None, Some("offer")))),
        Ok(Offered::Unresolved) | Err(_) => match run_segment(access, |store| store.generation_resolve_output(owner, checkpoint.sequence, &hash)) {
            Ok(OutputResolution::Committed(receipt)) => Ok(receipt),
            _ => Err(Refusal::Failed(descriptor("consumer", Some("delivery-unknown"), Some("offer")))),
        },
    }
}

// The store segment handle lives here, not in the offer future, so a dropped offer is still joined.
struct CheckpointSink {
    access: Arc<dyn OwnerStore>,
    owner: Owner,
    budget: Budget,
    cancel: Cancellation,
    response: Option<Arc<owner_response::Response>>,
    igp: Option<Arc<owner_response::Response>>,
    stream: Option<StreamingOutput>,
    max_output_bytes: usize,
    state: OfferState,
    // The first choice can survive cancellation of the response worker. It cannot complete the send.
    first_choice: Option<Arc<OnceLock<OutputReceipt>>>,
    live: Arc<()>,
    worker_done: Option<tokio::sync::oneshot::Receiver<()>>,
    follow_up: Option<FollowUp>,
    resend_chat: bool,
    refusal: Option<Diagnostic>,
    after_request: bool,
    banned: Arc<BannedScripts>,
    retry_banned: bool,
    host_port: Option<Arc<HostPort>>,
    transport: TransportLimits,
    // The row's generation metadata; stage 3 runs from the dispatch claim to each offer.
    info: OutputInfo,
    dispatched: Instant,
    emotions: Vec<String>,
    // The plugin message of a committed fallback row's failure.
    failure_message: Option<Vec<u16>>,
    // The send's tool-call records, which the output row writes.
    tool_calls: Option<Arc<ToolCallRecords>>,
    images: Option<Arc<super::gemini_images::Writer>>,
}

struct StreamingOutput {
    lifecycle_id: String,
    latest: Arc<LiveOutput>,
    preview: Option<StreamPreview>,
    // When the next snapshot is processed while a display read waits for it.
    ready_at: tokio::time::Instant,
    // When it is processed without one. A send with `editoutput` handlers processes partial text only on demand.
    idle_at: Option<tokio::time::Instant>,
}

async fn checkpoint_stream(access: Arc<dyn OwnerStore>, owner: Owner, lifecycle_id: String,
    latest: Arc<LiveOutput>, interval: Duration) {
    let mut handled = 0;
    let mut due = None;
    while latest.wait_for_publication(handled).await {
        let deadline = due.unwrap_or_else(|| tokio::time::Instant::now() + interval);
        tokio::select! { biased;
            _ = latest.wait_closed() => return,
            _ = tokio::time::sleep_until(deadline) => {}
        }
        let (owner, lifecycle_id, latest) = (owner.clone(), lifecycle_id.clone(), latest.clone());
        let result = joined(segment(&access, move |store| {
            // Coalesce through store admission, which may lag behind the checkpoint deadline.
            let Some((sequence, output)) = latest.checkpoint_snapshot() else { return Ok(None); };
            store.generation_save_stream_partial(&owner, &lifecycle_id, sequence, &output)?;
            Ok(Some(sequence))
        })).await;
        due = Some(tokio::time::Instant::now() + interval);
        match result {
            Ok(Some(sequence)) => handled = sequence,
            Ok(None) => return,
            // Keep the dirty sequence eligible after a busy store or a lost acknowledgement.
            Err(_) => {}
        }
    }
}

pub(super) fn stream_output(scope: &str, ticket: &Ticket) -> Option<Arc<LiveOutput>> {
    let registry = registry();
    let entry = registry.entries.iter().find(|entry| entry.scope == scope && &entry.owner.ticket == ticket)?;
    // A rejected create has no stream. Expose a batch only after its initial row and timestamp are ready.
    entry.stream.clone().filter(|stream| !entry.batch || stream.newest().is_some())
}

fn response_context(result: StoreResult<Option<(super::inputs::PreparationSnapshot, u64)>>)
    -> Result<(super::inputs::PreparationSnapshot, u64), Refusal> {
    match result {
        Ok(Some(context)) => Ok(context),
        // The store read uses the same owner and target fences as the terminal segment.
        Ok(None) => Err(Refusal::Cancelled),
        Err(_) => Err(Refusal::Failed(descriptor("store", Some("response-context"), Some("output")))),
    }
}

impl CheckpointSink {
    // The regex and CBS passes can recurse independently of the async transport stack.
    async fn response_worker<T: Send + 'static>(&mut self, work: impl FnOnce() -> Result<T, Refusal> + Send + 'static)
        -> Result<T, Refusal> {
        let fault = || Refusal::Failed(descriptor("stage", Some("response-worker"), Some("output")));
        let (sender, result) = tokio::sync::oneshot::channel();
        let worker_guard = (self.stream.is_some() || self.first_choice.is_some()).then(|| {
            let (done, wait) = tokio::sync::oneshot::channel::<()>();
            self.worker_done = Some(wait);
            // A dropped driver keeps its slot until the worker can no longer publish or checkpoint.
            (self.live.clone(), done)
        });
        let runtime = tokio::runtime::Handle::current();
        std::thread::Builder::new().name("risunest-response".into()).stack_size(8 * 1024 * 1024)
            .spawn(move || {
                let _entered = runtime.enter();
                let _ = sender.send(work());
                drop(worker_guard);
            }).map_err(|_| fault())?;
        result.await.map_err(|_| fault())?
    }

    fn refuse(&mut self, error: Refusal) -> OfferResult {
        match error {
            Refusal::Cancelled => OfferResult::Rejected(ConsumerStop::Cancelled),
            Refusal::Failed(failure) => {
                // A failed plugin call leaves what the route shows for it.
                self.refusal = Some(Diagnostic { failure, message: self.failure_message.take(), prefix: None });
                OfferResult::Rejected(ConsumerStop::Failed)
            }
        }
    }

    async fn observe(&mut self, snapshot: Arc<Snapshot>) -> Result<(), Refusal> {
        let start = tokio::time::Instant::now();
        let stream = self.stream.as_mut().expect("stream pacing requires live output");
        let preview = stream.preview.take();
        let (cancel, limits, maximum) = (self.cancel.clone(), *self.budget.limits(), self.max_output_bytes);
        let setup = preview.is_none().then(|| {
            let response = self.response.as_ref().expect("stream owner retains its response context").clone();
            (response, self.access.clone(), self.owner.clone(), self.host_port.clone())
        });
        let (mut preview, text) = self.response_worker(move || {
            let mut preview = match setup {
                Some((response, access, owner, port)) => {
                    let (current, _) = response_context(run_segment(&*access, move |store| store.generation_owned_response_snapshot(&owner)))?;
                    response.preview(current, limits, &cancel, port)?
                }
                None => preview.expect("initialized preview"),
            };
            let text = preview.process(&snapshot.value, maximum);
            Ok((preview, text))
        }).await?;
        let text = match text {
            Ok(text) => text,
            Err(error) => {
                self.failure_message = preview.take_message();
                return Err(error);
            }
        };
        if self.cancel.is_cancelled() { return Err(Refusal::Cancelled); }
        let stream = self.stream.as_mut().expect("stream remained live during its preview");
        if !stream.latest.publish(text) { return Err(Refusal::Cancelled); }
        stream.preview = Some(preview);
        let cost = start.elapsed().saturating_mul(2);
        stream.ready_at = start + STREAM_DISPLAY_INTERVAL.max(cost);
        stream.idle_at = stream.idle_at.map(|_| start + STREAM_IDLE_INTERVAL.max(cost));
        Ok(())
    }

    async fn resolve_pending(&mut self) -> OfferResult {
        let OfferState::Pending(pending) = &mut self.state else { return OfferResult::Unknown };
        let joined = joined_ref(&mut pending.handle).await;
        let OfferState::Pending(PendingOffer { sequence, output_hash, failure, .. }) = std::mem::replace(&mut self.state, OfferState::Idle) else {
            return OfferResult::Unknown;
        };
        match joined {
            Ok(Offered::Committed(receipt)) => {
                self.state = OfferState::Committed { sequence, output_hash, receipt, failure };
                OfferResult::Accepted
            }
            Ok(Offered::Uncommitted { closed }) => {
                self.state = OfferState::Uncommitted;
                OfferResult::Rejected(if closed { ConsumerStop::Cancelled } else { ConsumerStop::Failed })
            }
            Ok(Offered::Unresolved) | Err(_) => {
                self.state = OfferState::Unresolved { sequence, output_hash, failure };
                OfferResult::Unknown
            }
        }
    }

    // Run outside the transport offer: the primary must have its durable receipt and no pending retry.
    async fn run_igp(&mut self) -> Result<(), Refusal> {
        if self.follow_up.is_some() || self.cancel.is_cancelled() { return Ok(()); }
        let Some(response) = self.igp.take() else { return Ok(()) };
        let OfferState::Committed { receipt, output_hash, failure: None, .. } = &self.state else { return Ok(()) };
        let receipt = receipt.clone();
        let sequence = receipt.source_sequence.checked_add(1)
            .ok_or_else(|| Refusal::Failed(descriptor("limit", Some("checkpoint-sequence"), Some("igp"))))?;
        // The initiating page speaks and runs chatOutput before IGP, outside any storage segment.
        if let Some(port) = self.host_port.as_ref().filter(|_| response.answers_page_calls()) {
            let call = response.igp_primary_call(output_hash, &self.budget)?;
            match port.call(call, &self.cancel, &self.budget).await {
                HostAnswer::Unchanged => {}
                HostAnswer::Cancelled => return Ok(()),
                HostAnswer::Lost => return Err(Refusal::Failed(descriptor("interrupted", Some("renderer"), Some("igp")))),
                _ => return Err(Refusal::Failed(descriptor("plugin", Some("primary-output"), Some("igp")))),
            }
        }
        let (access, owner, budget) = (self.access.clone(), self.owner.clone(), self.budget.clone());
        let prepared = self.response_worker(move || {
            let (mut current, _) = response_context(run_segment(&*access, |store| store.generation_owned_response_snapshot(&owner)))?;
            response.refresh_host(&mut current)?;
            let Some(request) = super::igp::prepare(&current, &budget, &response.draws(), &response.user_agent)?
                else { return Ok(None); };
            let primary = current.history.messages.last_mut().and_then(|row| row.get_mut("data")).map(serde_json::Value::take);
            let Some(serde_json::Value::String(primary)) = primary else {
                return Err(Refusal::Failed(descriptor("store", Some("missing-output"), Some("igp"))));
            };
            if risunest_sync_wire::hash(primary.as_bytes()) != receipt.output_hash {
                return Err(Refusal::Failed(descriptor("store", Some("output-evidence-unavailable"), Some("igp"))));
            }
            let claimed = run_segment(&*access, |store| store.generation_claim_igp(&owner, &receipt))
                .map_err(|_| Refusal::Failed(descriptor("store", Some("igp-claim"), Some("igp"))))?;
            Ok(claimed.then_some((request, primary)))
        }).await?;
        let Some((request, mut primary)) = prepared else { return Ok(()); };
        let Some(suffix) = request.send(self.transport, &self.budget, &self.cancel).await else { return Ok(()); };
        if primary.len().saturating_add(suffix.len()) > self.max_output_bytes {
            return Err(Refusal::Failed(descriptor("limit", Some("output-bytes"), Some("igp"))));
        }
        primary.push_str(&suffix);
        let checkpoint = Checkpoint { sequence, text: primary };
        let output_hash = risunest_sync_wire::hash(checkpoint.text.as_bytes());
        let (owner, hash, cancel) = (self.owner.clone(), output_hash.clone(), self.cancel.clone());
        let handle = segment(&self.access, move |store| {
            if cancel.is_cancelled() { return Ok(Offered::Uncommitted { closed: true }); }
            // Update the same message, retaining its metadata, without repeating output effects or tool records.
            let written = store.generation_append_igp(&owner, &checkpoint);
            let closed = matches!(&written, Err(error) if is_code(error, "execution-closed"));
            Ok(match store.generation_resolve_output(&owner, checkpoint.sequence, &hash)? {
                OutputResolution::Committed(receipt) => Offered::Committed(receipt),
                OutputResolution::Uncommitted => Offered::Uncommitted { closed },
                OutputResolution::Unresolved => Offered::Unresolved,
            })
        });
        let original = std::mem::replace(&mut self.state, OfferState::Pending(PendingOffer { sequence, output_hash, failure: None, handle }));
        self.join().await;
        if matches!(self.state, OfferState::Uncommitted) {
            self.state = original;
            if !self.cancel.is_cancelled() {
                return Err(Refusal::Failed(descriptor("store", Some("igp-append"), Some("igp"))));
            }
        }
        Ok(())
    }

    // Joins a segment left by a dropped offer, then retries an unknown outcome once by exact resolution.
    async fn join(&mut self) {
        if let Some(done) = self.worker_done.take() {
            let _ = done.await;
        }
        if matches!(self.state, OfferState::Pending(_)) { self.resolve_pending().await; }
        let OfferState::Unresolved { sequence, output_hash, .. } = &self.state else { return };
        let (owner, sequence, hash) = (self.owner.clone(), *sequence, output_hash.clone());
        let streaming = self.stream.is_some();
        let resolved = joined(segment(&self.access, move |store| resolve_offer(store, &owner, sequence, &hash, streaming))).await;
        let OfferState::Unresolved { sequence, output_hash, failure } = std::mem::replace(&mut self.state, OfferState::Idle) else { return };
        self.state = match resolved {
            Ok(Some(OutputResolution::Committed(receipt))) => OfferState::Committed { sequence, output_hash, receipt, failure },
            Ok(Some(OutputResolution::Uncommitted) | None) => OfferState::Uncommitted,
            Ok(Some(OutputResolution::Unresolved)) | Err(_) => OfferState::Unresolved { sequence, output_hash, failure },
        };
    }
}

async fn joined_ref<T>(handle: &mut JoinHandle<StoreResult<T>>) -> StoreResult<T> {
    handle.await.unwrap_or_else(|_| Err(invalid("segment-failed")))
}

#[async_trait]
impl OutputSink for CheckpointSink {
    async fn batch_created(&mut self) -> Result<(), ConsumerStop> {
        let stream = self.stream.as_ref().ok_or(ConsumerStop::Failed)?;
        let (latest, id) = (stream.latest.clone(), stream.lifecycle_id.clone());
        let (owner, info) = (self.owner.clone(), self.info.clone());
        // The empty row exists before the first poll. Do not run output scripts until the stream supplies a snapshot.
        match joined(segment(&self.access, move |store| {
            let saved = store.generation_begin_batch_stream(&owner, &id, &info)?;
            Ok(saved && latest.publish(String::new()))
        })).await {
            Ok(true) => Ok(()),
            Ok(false) => Err(ConsumerStop::Cancelled),
            Err(_) => Err(ConsumerStop::Failed),
        }
    }

    fn stream_ready_at(&self) -> Option<tokio::time::Instant> { self.stream.as_ref().map(|stream| stream.ready_at) }

    fn stream_ready(&self) -> Option<transport::StreamReady> {
        let stream = self.stream.as_ref()?;
        let (latest, ready_at, idle_at) = (stream.latest.clone(), stream.ready_at, stream.idle_at);
        Some(Box::pin(async move { latest.ready(ready_at, idle_at).await }) as transport::StreamReady)
    }

    async fn credit(&mut self) -> Result<(), ConsumerStop> {
        if self.refusal.is_some() || matches!(self.state, OfferState::Pending(_) | OfferState::Unresolved { .. }) { return Err(ConsumerStop::Failed); }
        Ok(())
    }

    async fn offer(&mut self, snapshot: Arc<Snapshot>) -> OfferResult {
        if matches!(self.state, OfferState::Pending(_) | OfferState::Unresolved { .. }) { return OfferResult::Unknown; }
        if !snapshot.terminal {
            return match self.observe(snapshot).await {
                Ok(()) => OfferResult::Observed,
                Err(error) => self.refuse(error),
            };
        }
        let Some(response) = self.response.take() else { return OfferResult::Rejected(ConsumerStop::Failed) };
        let multiline_role = snapshot.multiline_role;
        let escaped = if snapshot.buffered && multiline_role.is_none() {
            match response.escape_reply(&snapshot.value, &self.budget) {
                Ok(escaped) => escaped,
                Err(error) => return self.refuse(error),
            }
        } else { None };
        let replacement = if snapshot.buffered && multiline_role.is_none() && self.after_request {
            match replace_after_request(escaped.as_ref().unwrap_or(&snapshot.value), self.host_port.as_deref(), &self.cancel, &self.budget).await {
                Ok(replacement) => replacement,
                Err(ReplacerFailure::Cancelled) => return OfferResult::Rejected(ConsumerStop::Cancelled),
                Err(ReplacerFailure::Failed { detail, message }) => {
                    self.refusal = Some(replacer_diagnostic("replacer-after", detail, message));
                    return OfferResult::Rejected(ConsumerStop::Failed);
                }
            }
        } else { AfterRequest::Unchanged };
        if snapshot.buffered && multiline_role.is_none() && !self.banned.is_empty() {
            let coerced;
            let text = match &replacement {
                AfterRequest::Replace(text) | AfterRequest::Fallback(text) => text,
                AfterRequest::Unchanged => match escaped.as_ref().unwrap_or(&snapshot.value) {
                    ir::Value::Text(text) => text,
                    value => {
                        coerced = match value.to_text(&self.budget) {
                            Ok(text) => text,
                            Err(error) => return self.refuse(owner_response::stage_error(error.into())),
                        };
                        &coerced
                    }
                },
            };
            match self.banned.matches(text, &self.budget) {
                Ok(true) => {
                    // A published image remains in the Gallery even when this reply is rejected.
                    if self.images.as_ref().is_some_and(|writer| !writer.ids.lock().unwrap_or_else(PoisonError::into_inner).is_empty()) {
                        return self.refuse(Refusal::Failed(descriptor("inlay", Some("banned-after-image"), Some("offer"))));
                    }
                    // Reject before output scripts, page calls or a durable offer consume this response.
                    self.response = Some(response);
                    self.retry_banned = true;
                    return OfferResult::Rejected(ConsumerStop::Failed);
                }
                Ok(false) => {}
                Err(error) => return self.refuse(owner_response::stage_error(error)),
            }
        }
        let igp = response.clone();
        let sequence = snapshot.sequence;
        let (budget, cancel, maximum) = (self.budget.clone(), self.cancel.clone(), self.max_output_bytes);
        let stream_previous = self.stream.as_mut().map(|stream| {
            // Final processing starts from the current fenced store snapshot and its own CBS state.
            stream.preview = None;
            stream.latest.newest()
        });
        let (access, owner, port) = (self.access.clone(), self.owner.clone(), self.host_port.clone());
        let later_hooks = multiline_role.is_some() && response.has_edit_output()
            && snapshot.value.array().is_some_and(|choices| choices.len() > 1);
        self.first_choice = later_hooks.then(|| Arc::new(OnceLock::new()));
        let choice = self.first_choice.as_ref().map(|first| (first.clone(), self.info.clone()));
        let storage = self.response_worker(move || {
            let (current, time) = response_context(run_segment(&*access, |store| store.generation_owned_response_snapshot(&owner)))?;
            if let Some(previous) = stream_previous {
                let mut shown = None;
                let storage = response.apply_stream(current, time, &snapshot.value, previous.as_deref().unwrap_or_default(), &budget, maximum,
                    &cancel, port.as_deref(), &mut shown);
                return Ok((storage, shown));
            }
            if let Some(role) = multiline_role {
                let checkpoint = |text: &str| {
                    let (first, info) = choice.as_ref().expect("only a later editoutput hook checkpoints");
                    let receipt = offer_first_choice(&*access, &owner, info, role, text)?;
                    first.set(receipt).expect("first choice offered once");
                    Ok(())
                };
                return Ok((response.apply_multiline(current, time, role, &snapshot.value, &budget, &cancel, maximum, port.as_deref(), checkpoint), None));
            }
            Ok((match replacement {
                AfterRequest::Unchanged => response.apply(current, time, escaped.as_ref().unwrap_or(&snapshot.value), &budget, &cancel, maximum, port.as_deref()),
                AfterRequest::Replace(text) => response.apply(current, time, &ir::Value::Text(text), &budget, &cancel, maximum, port.as_deref()),
                AfterRequest::Fallback(text) => response.apply_after_request_fallback(current, text, &budget, &cancel, maximum),
            }, None))
        }).await;
        let mut storage = match storage {
            Ok((Ok(storage), _)) => storage,
            Ok((Err(error), shown)) => {
                self.failure_message = shown;
                return self.refuse(error);
            }
            Err(error) => return self.refuse(error),
        };
        if storage.igp { self.igp = Some(igp); }
        self.follow_up = storage.follow_up;
        self.resend_chat = storage.resend_chat;
        self.emotions = storage.emotions;
        self.failure_message = storage.message;
        if self.stream.is_some() && self.cancel.is_cancelled() {
            return OfferResult::Rejected(ConsumerStop::Cancelled);
        }
        if let Some(count) = storage.count.take() {
            storage.failure = super::output_count::send(count, self.transport, &self.cancel).await.err();
        }
        #[cfg(all(test, target_os = "windows"))]
        crate::ollama_ui_verification::adapters::observe(crate::ollama_ui_verification::controller::Kind::StoragePolicyApplied);
        let role = multiline_role.unwrap_or(ir::chat::MessageRole::Char);
        let (sequence, rows) = if let Some(first) = self.first_choice.as_ref().and_then(|choice| choice.get()) {
            (2, CheckpointRows::FinalChoices { first: first.clone(), role, variants: storage.variants })
        } else if storage.text.is_some() {
            (sequence, CheckpointRows::Reply { role, variants: storage.variants })
        } else {
            (sequence, CheckpointRows::EmptyChoices)
        };
        let checkpoint = Checkpoint { sequence, text: storage.text.unwrap_or_default() };
        let output_hash = rows.hash(&checkpoint.text);
        let effects = storage.effects;
        let (owner, hash) = (self.owner.clone(), output_hash.clone());
        // A fallback-error row never reaches TS completion timing updates.
        let info = OutputInfo { stage3: if storage.failure.is_none() { u64::try_from(self.dispatched.elapsed().as_millis()).unwrap_or(u64::MAX) } else { 0 },
            stage4_started: storage.failure.is_none().then(Instant::now),
            tool_calls: self.tool_calls.as_ref().map(|records| records.snapshot()).unwrap_or_default(), ..self.info.clone() };
        let sequence = checkpoint.sequence;
        let streaming = self.stream.is_some();
        let inlays = self.images.take().map(|writer| writer.take_ids()).unwrap_or_default();
        #[cfg(not(all(test, target_os = "windows")))]
        let handle = segment(&self.access, move |store| offer_segment(store, &owner, &checkpoint, &hash, &effects, &info, streaming, rows, &inlays));
        #[cfg(all(test, target_os = "windows"))]
        let handle = {
            use crate::ollama_ui_verification::{adapters, controller::{Kind, ResultKind}};
            let observation = adapters::current();
            let access = adapters::output_store(Arc::clone(&self.access), observation.as_ref());
            segment(&access, move |store| {
                let result = offer_segment(store, &owner, &checkpoint, &hash, &effects, &info, streaming, rows, &inlays);
                if let Some(session) = observation {
                    session.record(Kind::OutputResolved, Some(match &result {
                        Ok(Offered::Committed(_)) => ResultKind::Committed,
                        Ok(Offered::Uncommitted { .. }) => ResultKind::Uncommitted,
                        Ok(Offered::Unresolved) => ResultKind::Unresolved,
                        Err(_) => ResultKind::Error,
                    }));
                }
                result
            })
        };
        self.state = OfferState::Pending(PendingOffer { sequence, output_hash, failure: storage.failure, handle });
        self.resolve_pending().await
    }
}

// The persisted caller reason names a cancellation over the provisional one.
fn resolve_offer(store: &mut PersistentStore, owner: &Owner, sequence: u64, output_hash: &str, streaming: bool)
    -> StoreResult<Option<OutputResolution>> {
    if streaming { store.generation_resolve_stream_output(owner, sequence, output_hash) }
    else { store.generation_resolve_output(owner, sequence, output_hash).map(Some) }
}

fn settle(store: &mut PersistentStore, owner: &Owner, decision: TerminalDecision, records: Option<&ToolCallRecords>) -> StoreResult<Status> {
    let decision = match decision {
        TerminalDecision::Cancelled { reason } => TerminalDecision::Cancelled {
            reason: store.generation_execution(&owner.ticket)?.and_then(|execution| execution.cancel).unwrap_or(reason) },
        decision => decision,
    };
    match records {
        Some(records) => store.generation_settle_owned_with_tools(owner, decision, &records.snapshot()),
        None => store.generation_settle_owned(owner, decision),
    }
}

async fn settle_now(access: &Arc<dyn OwnerStore>, owner: &Owner, lifecycle: Lifecycle, decision: TerminalDecision) -> StoreResult<Status> {
    let (owner, retained) = (owner.clone(), decision.clone());
    let records = registry().entries.iter().find(|entry| lifecycle.owns(entry)).and_then(|entry| entry.tool_calls.clone());
    let result = joined(segment(access, move |store| settle(store, &owner, decision, records.as_deref()))).await;
    match &result {
        Ok(_) => lifecycle.release(),
        Err(_) => lifecycle.defer(Pending::Decision(retained)),
    }
    result
}

impl StreamClosing {
    fn settle(&self, store: &mut PersistentStore, owner: &Owner, decision: TerminalDecision) -> StoreResult<Status> {
        store.generation_settle_stream_owned(owner, decision, self.output.as_ref())
    }
}

async fn settle_stream_now(access: &Arc<dyn OwnerStore>, owner: &Owner, lifecycle: Lifecycle, decision: TerminalDecision,
    closing: StreamClosing) -> StoreResult<(Status, Option<OutputReceipt>)> {
    let (owner, proposed, candidate) = (owner.clone(), decision.clone(), closing.clone());
    let result = joined(segment(access, move |store| {
        let status = candidate.settle(store, &owner, proposed)?;
        let output = if status.pending_commit { None }
            else { store.generation_execution(&owner.ticket)?.and_then(|execution| execution.output_receipt) };
        Ok((status, output))
    })).await;
    match &result {
        Ok(_) => lifecycle.release(),
        Err(_) => lifecycle.defer(Pending::StreamDecision { decision, closing }),
    }
    result
}

fn preflight(limits: &OwnerLimits, config: &ReadyConfig, cancel: &Cancellation) -> Result<(TransportContext, Budget), FailureDescriptor> {
    let limit = |detail| descriptor("limit", Some(detail), Some("preflight"));
    let transport = &limits.transport;
    if transport.decode.validate().is_err() { return Err(limit("invalid-decode-limits")); }
    if [transport.max_request_bytes, transport.max_url_bytes, transport.max_user_agent_bytes, transport.max_buffered_bytes,
        transport.max_line_bytes, transport.max_output_bytes, transport.max_output_value_units].contains(&0)
        || transport.max_output_bytes > MAX_OUTPUT_BYTES {
        return Err(limit("invalid-transport-limits"));
    }
    if let ReadyConfig::Ollama(config) = config {
        if config.host.len() > transport.max_url_bytes { return Err(limit("url-bytes")); }
        if config.user_agent.len() > transport.max_user_agent_bytes { return Err(limit("user-agent-bytes")); }
        // Check the Ollama URL before a claim. Cancellation is decided by the lifecycle.
        let scratch = Budget::new(limits.compat, Arc::new(AtomicBool::new(false))).map_err(|_| limit("invalid-compat-limits"))?;
        if let Err(error) = transport::endpoint(&config.host, *transport, &scratch) {
            let mut failure = transport_failure(&error).failure;
            failure.stage = Some("preflight".into());
            return Err(failure);
        }
    }
    let context = TransportContext::new(limits.compat, cancel.clone()).map_err(|_| limit("invalid-compat-limits"))?;
    let budget = Budget::new(limits.response, cancel.flag()).map_err(|_| limit("invalid-response-limits"))?;
    Ok((context, budget))
}

// Drives the one admitted dispatch. Normal is decided only after the exact output receipt was accepted.
pub(crate) async fn execute_ready_ollama(ready: ReadyOllama, access: Arc<dyn OwnerStore>, limits: OwnerLimits) -> OwnerExecution {
    // The capability, prompt and sink live on the heap so a caller can await this without a large frame.
    let mut execution = Box::pin(drive(ready, access, limits)).await;
    // A diagnostic explains only a Failed outcome; a record that ended Stale or Cancelled carries none.
    if matches!(&execution.result, Ok(status) if status.phase != Phase::Failed) { execution.diagnostic = None; }
    execution
}

struct PreparedData {
    variables: super::preparation_effects::PreparedVariablePlan,
    prepared: PreparedOllamaTurn,
    config: ReadyConfig,
    response: owner_response::Response,
    retention: Option<super::preparation_owner::PreparationRetention>,
}

// Every access outcome returns the same owned data. A detached task/output destroys data before its lease.
async fn retained_segment<T: Send + 'static>(access: &Arc<dyn OwnerStore>, data: PreparedData,
    work: impl FnOnce(&mut PersistentStore, &PreparedData) -> StoreResult<T> + Send + 'static)
    -> (Option<PreparedData>, StoreResult<T>) {
    let access = access.clone();
    let handle = tokio::task::spawn_blocking(move || {
        let mut work = Some(work);
        let mut output = None;
        let access_result = access.segment(&mut |store| {
            if let Some(work) = work.take() { output = Some(work(store, &data)); }
        });
        let result = access_result.and_then(|()| output.unwrap_or_else(|| Err(invalid("segment-skipped"))));
        (data, result)
    });
    match handle.await {
        Ok((data, result)) => (Some(data), result),
        Err(_) => (None, Err(invalid("segment-failed"))),
    }
}

pub(super) enum ReplacerFailure {
    Cancelled,
    Failed { detail: &'static str, message: Option<Vec<u16>> },
}

impl From<CompatError> for ReplacerFailure {
    fn from(error: CompatError) -> Self {
        match error {
            CompatError::Cancelled => Self::Cancelled,
            CompatError::Limit(_) | CompatError::Allocation => Self::Failed { detail: "limit", message: None },
            _ => Self::Failed { detail: "result", message: None },
        }
    }
}

impl ReplacerFailure {
    pub(super) fn diagnostic(self, stage: &str) -> Diagnostic {
        match self {
            Self::Cancelled => transport_failure(&Failure::Cancelled),
            Self::Failed { detail, message } => replacer_diagnostic(stage, detail, message),
        }
    }

    fn decision(self, lifecycle: &Lifecycle, diagnostic: &mut Option<Diagnostic>) -> TerminalDecision {
        match self {
            Self::Cancelled => TerminalDecision::Cancelled { reason: lifecycle.reason() },
            failure => {
                let value = failure.diagnostic("replacer-before");
                let failure = value.failure.clone();
                *diagnostic = Some(value);
                TerminalDecision::Failed { failure }
            }
        }
    }
}

fn replacer_diagnostic(stage: &str, detail: &str, message: Option<Vec<u16>>) -> Diagnostic {
    let failure = descriptor("plugin", Some(detail), Some(stage));
    Diagnostic { failure, message, prefix: None }
}

fn hook_messages(messages: &mut [PromptMessage], budget: &Budget, first: bool) -> Result<ir::Value, CompatError> {
    let mut payload = ir::OwnedVec::new(budget)?;
    for message in messages {
        if first { message.content = unescape_text(&message.content, budget)?; }
        payload.push(message.to_value(budget)?)?;
    }
    Ok(ir::Value::Array(payload))
}

async fn ask_replacer(call: HostCall, port: Option<&HostPort>, cancel: &Cancellation, budget: &Budget)
    -> Result<HostAnswer, ReplacerFailure> {
    let reply = match port { Some(port) => port.call(call, cancel, budget).await, None => HostAnswer::Lost };
    budget.check()?;
    Ok(reply)
}

fn replacer_result(reply: HostAnswer) -> Result<Option<ir::Value>, ReplacerFailure> {
    match reply {
        HostAnswer::Unchanged => Ok(None),
        HostAnswer::Value(value) => Ok(Some(value)),
        HostAnswer::Failed { message } => Err(ReplacerFailure::Failed { detail: "thrown", message: Some(units(&message)) }),
        HostAnswer::Lost => Err(ReplacerFailure::Failed { detail: "lost",
            message: Some("Plugin sandbox terminated".encode_utf16().collect()) }),
        HostAnswer::Cancelled => Err(ReplacerFailure::Cancelled),
        HostAnswer::Limit => Err(ReplacerFailure::Failed { detail: "limit", message: None }),
        HostAnswer::Invalid | HostAnswer::Fallback { .. } => Err(ReplacerFailure::Failed { detail: "result", message: None }),
    }
}

async fn ask_before_request(messages: ir::Value, port: Option<&HostPort>, context: &TransportContext, mode: &str)
    -> Result<Option<ir::Value>, ReplacerFailure> {
    let budget = &context.budget;
    let call = HostCall::ReplacerBefore { mode: Text::from_str(mode, budget)?, messages };
    match replacer_result(ask_replacer(call, port, &context.cancel, budget).await?)? {
        Some(value) if !matches!(value, ir::Value::Array(_)) => Err(ReplacerFailure::Failed { detail: "result", message: None }),
        result => Ok(result),
    }
}

pub(super) enum AfterRequest {
    Unchanged,
    Replace(Text),
    // Ordinary Send stores the text of an invalid primitive and still ends with the callback result error.
    Fallback(Text),
}

async fn replace_after_request(value: &ir::Value, port: Option<&HostPort>, cancel: &Cancellation, budget: &Budget)
    -> Result<AfterRequest, ReplacerFailure> {
    let ir::Value::Text(text) = value else { return Err(ReplacerFailure::Failed { detail: "input", message: None }) };
    replace_after_text(text, "model", port, cancel, budget).await
}

pub(super) async fn replace_after_text(text: &Text, mode: &str, port: Option<&HostPort>, cancel: &Cancellation, budget: &Budget)
    -> Result<AfterRequest, ReplacerFailure> {
    let call = HostCall::ReplacerAfter { mode: Text::from_str(mode, budget)?, text: text.copy(budget)? };
    let answer = ask_replacer(call, port, cancel, budget).await?;
    if let HostAnswer::Fallback { text } = answer { return Ok(AfterRequest::Fallback(text)); }
    match replacer_result(answer)? {
        Some(ir::Value::Text(text)) => Ok(AfterRequest::Replace(text)),
        None => Ok(AfterRequest::Unchanged),
        Some(_) => Err(ReplacerFailure::Failed { detail: "result", message: None }),
    }
}

fn read_replacer_messages(value: ir::Value, budget: &Budget) -> Result<Vec<PromptMessage>, CompatError> {
    let ir::Value::Array(mut values) = value else { return Err(CompatError::Type { operation: "prompt-messages" }) };
    values.as_mut_slice().iter_mut().map(|value| PromptMessage::from_value(
        std::mem::replace(value, ir::Value::Undefined), budget)).collect()
}

pub(super) fn check_first_system(first_system: bool, messages: &[PromptMessage]) -> Result<(), Failure> {
    if first_system {
        risunest_providers::common::reformat::first_system_prefix(messages).map_err(|message| {
            super::provider_http::diagnostic("type", Stage::Request, Some("reformat"), None, Some(message.encode_utf16().collect()))
        })?;
    }
    Ok(())
}

pub(super) async fn replace_before_request(mut messages: Vec<PromptMessage>, port: Option<&HostPort>, context: &TransportContext)
    -> Result<Vec<PromptMessage>, ReplacerFailure> {
    let budget = &context.budget;
    let payload = hook_messages(&mut messages, budget, true)?;
    if let Some(replaced) = ask_before_request(payload, port, context, "model").await? {
        drop(messages);
        return Ok(read_replacer_messages(replaced, budget)?);
    }
    Ok(messages)
}

pub(super) fn copy_attempt_messages(messages: &[PromptMessage], budget: &Budget) -> Result<Vec<PromptMessage>, CompatError> {
    // Formatting owns and can mutate its input.
    messages.iter().map(|message| PromptMessage::from_value(message.to_value(budget)?, budget)).collect()
}

pub(super) async fn buffered_hook_attempt(messages: &mut Vec<PromptMessage>, previous: &mut Option<Text>, port: Option<&HostPort>,
    context: &TransportContext, first: bool, retry_available: bool, mode: &str) -> Result<Vec<PromptMessage>, ReplacerFailure> {
    let budget = &context.budget;
    let payload = match previous {
        Some(previous) => ir::json::parse_json_text(previous, budget)?,
        None => hook_messages(messages, budget, first)?,
    };
    let replaced = ask_before_request(payload, port, context, mode).await?;
    if let Some(replaced) = replaced {
        messages.clear();
        // Keep the returned JSON shape for the next callback. The provider reader can normalize optional fields.
        if retry_available { *previous = ir::json::stringify(&replaced, budget)?; }
        return Ok(read_replacer_messages(replaced, budget)?);
    }
    if let Some(previous) = previous {
        return Ok(read_replacer_messages(ir::json::parse_json_text(previous, budget)?, budget)?);
    }
    Ok(if retry_available { copy_attempt_messages(messages, budget)? } else { std::mem::take(messages) })
}

async fn wait_for_retry(cancel: &Cancellation, wait_ms: u32) -> Result<(), Failure> {
    tokio::select! { biased;
        _ = cancel.cancelled() => Err(Failure::Cancelled),
        _ = tokio::time::sleep(Duration::from_millis(u64::from(wait_ms))) => Ok(()),
    }
}

async fn drive(ready: ReadyOllama, access: Arc<dyn OwnerStore>, limits: OwnerLimits) -> OwnerExecution {
    let ReadyOllama { variables, owner, lifecycle, prepared, config, response, after_request, preparation_retention, host_port, edit_output,
        body_intercepters, tools, .. } = ready;
    let data = PreparedData { variables, prepared, config, response, retention: preparation_retention };
    let mut execution = OwnerExecution { result: Err(invalid("unsettled")), dispatch_id: None, output: None, diagnostic: None, emotions: Vec::new(),
        tool_alerts: Vec::new() };
    // Validation has no send effects. Consume its result after the prepared variable and memory effects.
    let checked = preflight(&limits, &data.config, &lifecycle.cancel);
    let can_dispatch = checked.is_ok();
    let (data, variables_result) = {
        let (owner, id) = (owner.clone(), lifecycle.id.clone());
        retained_segment(&access, data, move |store, data| store.waiting_for_admission(|store|
            store.generation_send_variables(&owner, &id, &data.variables))).await
    };
    match variables_result {
        Ok(status) if status.phase.terminal() => {
            lifecycle.release();
            execution.result = Ok(status);
            return execution;
        }
        Ok(_) => {}
        Err(_) => {
            let failure = descriptor("interrupted", Some("variables"), Some("preparation"));
            execution.diagnostic = Some(Diagnostic { failure: failure.clone(), message: None, prefix: None });
            execution.result = settle_now(&access, &owner, lifecycle, TerminalDecision::Failed { failure }).await;
            return execution;
        }
    }
    let data = data.expect("successful variables task returned its actual data");
    let info = OutputInfo { model: data.config.label(), input_tokens: data.prepared.input_tokens.clone(),
        output_tokens: data.prepared.output_tokens.clone(), max_context: data.prepared.max_context.clone(), stage3: 0, stage4_started: None,
        prompt_info: data.prepared.prompt_info.clone(), tool_calls: Vec::new() };
    // Stop can reach the store while the dispatch claim's acknowledgement is still in flight.
    let live_output = data.config.is_streaming().then(|| {
        let batch = matches!(&data.config, ReadyConfig::Compatible { provider: CompatibleProvider::Anthropic(config), .. }
            if config.is_batch());
        lifecycle.start_stream(info.clone(), batch)
    });
    let (data, claim) = {
        let (owner, id, cancel) = (owner.clone(), lifecycle.id.clone(), lifecycle.cancel.clone());
        // A renderer command may hold device admission for a moment; one try would end the send as interrupted.
        retained_segment(&access, data, move |store, data| store.waiting_for_admission(|store| {
            let status = store.generation_send_memory(&owner, &id, data.prepared.last_memory.as_ref().map(Option::as_ref))?;
            if !can_dispatch || cancel.is_cancelled() { return Ok(DispatchClaim::Refused(status)); }
            store.generation_claim_dispatch(&owner, &id)
        })).await
    };
    let (mut context, budget) = match checked {
        Ok(value) => value,
        Err(failure) => {
            execution.diagnostic = Some(Diagnostic { failure: failure.clone(), message: None, prefix: None });
            execution.result = settle_now(&access, &owner, lifecycle, TerminalDecision::Failed { failure }).await;
            return execution;
        }
    };
    if body_intercepters { context.interceptors = host_port.clone(); }
    let dispatched = Instant::now();
    match claim {
        Ok(DispatchClaim::Issued { dispatch_id, .. }) => execution.dispatch_id = Some(dispatch_id),
        Ok(DispatchClaim::Refused(status)) if status.phase.terminal() => {
            lifecycle.release();
            execution.result = Ok(status);
            return execution;
        }
        // A refused live claim means a cancel or terminal decision was admitted first.
        Ok(DispatchClaim::Refused(_)) => {
            let decision = TerminalDecision::Cancelled { reason: lifecycle.reason() };
            execution.result = settle_now(&access, &owner, lifecycle, decision).await;
            return execution;
        }
        // No HTTP follows a failed or unacknowledged claim.
        Err(_) => {
            let failure = descriptor("interrupted", Some("dispatch-claim"), Some("dispatch"));
            execution.diagnostic = Some(Diagnostic { failure: failure.clone(), message: None, prefix: None });
            execution.result = settle_now(&access, &owner, lifecycle, TerminalDecision::Failed { failure }).await;
            return execution;
        }
    }
    let mut data = data.expect("issued dispatch task returned its actual data");
    // Created before the prompt and response bindings, so it survives every later consumer destruction.
    let _preparation_retention = data.retention.take();
    let PreparedData { variables, mut prepared, mut config, mut response, .. } = data;
    response.lua_transport = limits.transport;
    drop(variables);
    // `getTools()`: listed once the request is claimed, before it is built.
    let dispatch = Arc::new(Mutex::new(execution.dispatch_id.clone()));
    let records = Arc::new(ToolCallRecords::default());
    let selected = !prepared.tools.entries.is_empty();
    let mut tool_session = match tools {
        Some(mut send_tools) => {
            let alerts = send_tools.alerts.take();
            let follow_ups = JournalFollowUps { access: access.clone(), owner: owner.clone(), lifecycle_id: lifecycle.id.clone(),
                cancel: lifecycle.cancel.clone(), dispatch: dispatch.clone() };
            match offer_tools(send_tools, std::mem::take(&mut prepared.tools), &mut config, &context).await {
                Ok(tools) => {
                    if selected { lifecycle.retain_tool_calls(Some(records.clone())); }
                    let session = ToolSession::new(tools, Box::new(follow_ups), records.clone());
                    Some(match alerts { Some(sink) => session.with_alerts(sink), None => session })
                }
                Err(failure) => {
                    let decision = if matches!(failure, Failure::Cancelled) { TerminalDecision::Cancelled { reason: lifecycle.reason() } } else {
                        let diagnostic = transport_failure(&failure);
                        let decision = TerminalDecision::Failed { failure: diagnostic.failure.clone() };
                        execution.diagnostic = Some(diagnostic);
                        decision
                    };
                    execution.result = settle_now(&access, &owner, lifecycle, decision).await;
                    return execution;
                }
            }
        }
        None if selected => {
            let failure = descriptor("interrupted", Some("tool-registry"), Some("request"));
            execution.diagnostic = Some(Diagnostic { failure: failure.clone(), message: None, prefix: None });
            execution.result = settle_now(&access, &owner, lifecycle, TerminalDecision::Failed { failure }).await;
            return execution;
        }
        None => None,
    };
    let begin_stream = |latest: Arc<LiveOutput>, checkpoint: bool| {
        let stream = StreamingOutput {
            lifecycle_id: lifecycle.id.clone(), latest, preview: None, ready_at: tokio::time::Instant::now(), idle_at: (!edit_output).then(tokio::time::Instant::now),
        };
        // Closing the live output also ends the checkpoint task when the driver is dropped.
        if checkpoint {
            drop(tokio::spawn(checkpoint_stream(access.clone(), owner.clone(), lifecycle.id.clone(),
                stream.latest.clone(), limits.stream_checkpoint_interval)));
        }
        stream
    };
    let stream = live_output.map(|output| begin_stream(output, true));
    let images = match &mut config {
        ReadyConfig::Compatible { provider: CompatibleProvider::Gemini(gemini), .. } =>
            gemini.bind_images(&access, &owner, &lifecycle.id, &dispatch, host_port.as_ref()),
        _ => None,
    };
    let mut sink = CheckpointSink { access: Arc::clone(&access), owner: owner.clone(), budget,
        cancel: lifecycle.cancel.clone(), response: Some(Arc::new(response)), igp: None, stream, max_output_bytes: limits.transport.max_output_bytes,
        state: OfferState::Idle, first_choice: None, live: lifecycle.live.as_ref().expect("live owner").clone(), worker_done: None,
        follow_up: None, resend_chat: false, refusal: None, after_request,
        banned: prepared.banned.clone(), retry_banned: false,
        host_port: host_port.clone(), transport: limits.transport, info, dispatched,
        emotions: Vec::new(), failure_message: None, tool_calls: tool_session.as_ref().map(|_| records.clone()), images };
    let mut attempts = match &config {
        ReadyConfig::Ollama(_) => None,
        ReadyConfig::Compatible { provider, .. } => Some(provider.attempts()),
    };
    let mut first = true;
    let deterministic_echo = !after_request && matches!(&config, ReadyConfig::Compatible {
        provider: CompatibleProvider::Echo(_), before_request: false, ..
    });
    let mut previous_hook_result = None;
    let outcome = loop {
        if context.cancel.is_cancelled() {
            break transport::Delivery::new(&context, &mut sink).settle(Err(Failure::Cancelled));
        }
        let may_retry = (!deterministic_echo && sink.stream.is_none() && !sink.banned.is_empty())
            || attempts.as_ref().is_some_and(BufferedAttempts::may_retry);
        let (outcome, overloaded, allow_retry) = match &mut config {
            ReadyConfig::Ollama(config) => {
                let replaced = if let Some(messages) = &mut prepared.before_request {
                    match buffered_hook_attempt(messages, &mut previous_hook_result, host_port.as_deref(), &context, first, may_retry, "model").await {
                        Ok(messages) => Some(messages),
                        Err(refusal) => {
                            let decision = refusal.decision(&lifecycle, &mut execution.diagnostic);
                            execution.result = settle_now(&access, &owner, lifecycle, decision).await;
                            return execution;
                        }
                    }
                } else { None };
                #[cfg(all(test, target_os = "windows"))]
                let mut observed = crate::ollama_ui_verification::adapters::ObservedSink::new(&mut sink);
                #[cfg(all(test, target_os = "windows"))]
                let sink = &mut observed;
                #[cfg(not(all(test, target_os = "windows")))]
                let sink = &mut sink;
                let outcome = match transport::format_messages(&mut prepared, replaced, &context.budget) {
                    Ok(()) => Box::pin(transport::generate(&prepared, &config.captured(), config.cloud.as_ref(), limits.transport, &context, sink)).await,
                    Err(failure) => transport::Delivery::new(&context, sink).settle(Err(failure)),
                };
                (outcome, false, false)
            }
            ReadyConfig::Compatible { provider, messages, before_request, first_system, .. } => {
                if first && !*before_request {
                    if let Err(error) = super::prepare::unescape_messages(messages, &context.budget) {
                        let failure = transport::at(Stage::Request, error);
                        let decision = if matches!(failure, Failure::Cancelled) {
                            TerminalDecision::Cancelled { reason: lifecycle.reason() }
                        } else {
                            let diagnostic = transport_failure(&failure);
                            let decision = TerminalDecision::Failed { failure: diagnostic.failure.clone() };
                            execution.diagnostic = Some(diagnostic);
                            decision
                        };
                        execution.result = settle_now(&access, &owner, lifecycle, decision).await;
                        return execution;
                    }
                }
                let wire_retry = matches!(provider, CompatibleProvider::Gemini(config) if config.has_retry_request());
                let attempt = if wire_retry {
                    // The Google handler repeats the wire request before returning to the outer hook/retry loop.
                    Ok(Vec::new())
                } else if *before_request {
                    match buffered_hook_attempt(messages, &mut previous_hook_result, host_port.as_deref(), &context, first, may_retry, "model").await {
                        Ok(prompt) => Ok(prompt),
                        Err(refusal) => {
                            let decision = refusal.decision(&lifecycle, &mut execution.diagnostic);
                            execution.result = settle_now(&access, &owner, lifecycle, decision).await;
                            return execution;
                        }
                    }
                } else if !may_retry { Ok(std::mem::take(messages)) }
                else { copy_attempt_messages(messages, &context.budget).map_err(|error| transport::at(Stage::Request, error)) };
                let attempt = attempt.and_then(|prompt| {
                    if !wire_retry { check_first_system(*first_system, &prompt)?; }
                    Ok(prompt)
                });
                match attempt {
                    Ok(prompt) => if let CompatibleProvider::Plugin(config) = provider {
                        match Box::pin(plugin_transport::start(prompt, config, host_port.as_deref(), &context)).await {
                            Ok(plugin_transport::Reply::Stream { reply, first }) => {
                                sink.stream = Some(if first.is_some() {
                                    let stream = begin_stream(lifecycle.start_stream(sink.info.clone(), false), true);
                                    super::commands::changed();
                                    stream
                                } else {
                                    begin_stream(Arc::new(LiveOutput::new(sink.info.clone())), false)
                                });
                                let outcome = Box::pin(plugin_transport::generate_streamed(reply, first, limits.transport, &context, &mut sink)).await;
                                (outcome, false, false)
                            }
                            result => {
                                let result = result.map(|reply| match reply {
                                    plugin_transport::Reply::Buffered(text) => text,
                                    _ => unreachable!(),
                                });
                                let retry = result.as_ref().is_err_and(plugin_transport::retryable);
                                (Box::pin(super::provider_http::deliver(result, limits.transport, &context, &mut sink)).await, false, retry)
                            }
                        }
                    } else {
                        // A rejected follow-up may restart the prompt, but never execute its tools twice.
                        let tools = tool_session.as_mut().filter(|session| !session.tools_ran());
                        provider.generate_with_tools(prompt, tools, prepared.schema.as_mut(),
                            limits.transport, &context, &mut sink).await
                    },
                    Err(failure) => (transport::Delivery::new(&context, &mut sink).settle(Err(failure)), false, false),
                }
            }
        };
        first = false;
        // Follow-up requests replaced the attempt's dispatch.
        execution.dispatch_id = dispatch.lock().unwrap_or_else(PoisonError::into_inner).clone();
        if let Some(session) = tool_session.as_mut() {
            execution.tool_alerts.extend(session.take_alerts());
        }
        if std::mem::take(&mut sink.retry_banned) {
            if deterministic_echo {
                // Echo and the ban list are fixed after dispatch. A settings edit stops the send.
                context.cancel.cancelled().await;
                break transport::Delivery::new(&context, &mut sink).settle(Err(Failure::Cancelled));
            }
            // A completed, rejected answer starts a fresh call. Keep the send's tool records and failure guard.
            if let Some(attempts) = &mut attempts { attempts.count_attempt(); }
            if let Err(error) = context.budget.restart_interval().and_then(|_| sink.budget.restart_interval()) {
                break transport::Delivery::new(&context, &mut sink).settle(Err(transport::at(Stage::Request, error)));
            }
        } else {
            // An ambiguous failure after a tool ran must never repeat the initial prompt.
            if !allow_retry || tool_session.as_ref().is_some_and(ToolSession::tools_ran) { break outcome; }
            let Some(attempts) = &mut attempts else { break outcome; };
            let Settlement::Failed(failure) = &outcome.settlement else { break outcome; };
            let offered = sink.response.is_none() || outcome.last_accepted.is_some() || outcome.in_flight.is_some();
            let overload_wait = attempts.overload_wait_ms(overloaded);
            if overload_wait != 0 {
                // requestChatData waits even if this overload exhausts the outer retry count.
                if let Err(error) = wait_for_retry(&context.cancel, overload_wait).await {
                    break transport::Delivery::new(&context, &mut sink).settle(Err(error));
                }
            }
            let Next::Retry { wait_ms } = attempts.after_failure(failure, overloaded, offered) else { break outcome; };
            if wait_ms != 0 {
                if let Err(failure) = wait_for_retry(&context.cancel, wait_ms).await {
                    break transport::Delivery::new(&context, &mut sink).settle(Err(failure));
                }
            }
        }
        let failed_dispatch = execution.dispatch_id.clone().expect("request followed a dispatch claim");
        let (claim_owner, id, cancel) = (owner.clone(), lifecycle.id.clone(), lifecycle.cancel.clone());
        let claim = joined(segment(&access, move |store| store.waiting_for_admission(|store| {
            if cancel.is_cancelled() { return Ok(None); }
            store.generation_claim_retry(&claim_owner, &id, &failed_dispatch).map(Some)
        }))).await;
        let decision = match claim {
            Ok(Some(DispatchClaim::Issued { dispatch_id, .. })) => {
                *dispatch.lock().unwrap_or_else(PoisonError::into_inner) = Some(dispatch_id.clone());
                execution.dispatch_id = Some(dispatch_id);
                continue;
            }
            Ok(Some(DispatchClaim::Refused(status))) if status.phase.terminal() => {
                lifecycle.release();
                execution.result = Ok(status);
                return execution;
            }
            Ok(_) => TerminalDecision::Cancelled { reason: lifecycle.reason() },
            // A lost retry acknowledgement is never permission to send another request.
            Err(_) => {
                let failure = descriptor("interrupted", Some("retry-claim"), Some("dispatch"));
                execution.diagnostic = Some(Diagnostic { failure: failure.clone(), message: None, prefix: None });
                TerminalDecision::Failed { failure }
            }
        };
        execution.result = settle_now(&access, &owner, lifecycle, decision).await;
        return execution;
    };
    drop(previous_hook_result);
    drop(config);
    drop(context);
    drop(prepared);
    sink.join().await;
    if matches!(outcome.settlement, Settlement::Normal | Settlement::Failed(Failure::DeliveryUnknown)) {
        if let Err(Refusal::Failed(error)) = Box::pin(sink.run_igp()).await {
            if let OfferState::Committed { failure, .. } = &mut sink.state { *failure = Some(error); }
        }
    }
    let stream = sink.stream.as_ref().map(|stream| StreamClosing { output: stream.latest.freeze() });
    let interrupted = matches!(outcome.settlement, Settlement::Cancelled(_) | Settlement::ConsumerCancelled)
        || (stream.is_some() && lifecycle.cancel.is_cancelled());
    let cancelled = TerminalDecision::Cancelled { reason: lifecycle.reason() };
    let mut diagnostic = None;
    let mut fail = |value: Diagnostic| {
        let failure = value.failure.clone();
        diagnostic = Some(value);
        TerminalDecision::Failed { failure }
    };
    let transport_failed = |settlement: &Settlement| match settlement {
        Settlement::Failed(failure) => transport_failure(failure),
        _ => Diagnostic { failure: descriptor("consumer", Some("output-missing"), Some("offer")), message: None, prefix: None },
    };
    let decision = match std::mem::replace(&mut sink.state, OfferState::Idle) {
        OfferState::Committed { sequence, output_hash, receipt, failure } => {
            if selected { lifecycle.retain_tool_calls(None); }
            if !receipt.empty_choices() { execution.output = Some(receipt); }
            execution.emotions = std::mem::take(&mut sink.emotions);
            match failure {
                // Policy A: the fallback row is retained and the operation still fails.
                Some(failure) => fail(Diagnostic { failure, message: sink.failure_message.take(), prefix: None }),
                None if interrupted => cancelled,
                None => match &outcome.settlement {
                    Settlement::Normal | Settlement::Failed(Failure::DeliveryUnknown) => TerminalDecision::Normal {
                        sequence, output_hash, follow_up: sink.follow_up, resend_chat: sink.resend_chat,
                    },
                    settlement => fail(transport_failed(settlement)),
                },
            }
        }
        OfferState::Unresolved { .. } if stream.is_some() && interrupted => cancelled,
        OfferState::Unresolved { sequence, output_hash, failure } => {
            let committed = match failure {
                Some(failure) => TerminalDecision::Failed { failure },
                None if interrupted => cancelled.clone(),
                None => TerminalDecision::Normal { sequence, output_hash: output_hash.clone(), follow_up: sink.follow_up, resend_chat: sink.resend_chat },
            };
            let uncommitted = if interrupted { cancelled } else { fail(transport_failure(&Failure::DeliveryUnknown)) };
            lifecycle.defer(Pending::Offer { sequence, output_hash, committed, uncommitted, stream });
            execution.diagnostic = diagnostic;
            execution.result = Err(invalid("output-unresolved"));
            return execution;
        }
        OfferState::Idle | OfferState::Uncommitted | OfferState::Pending(_) => {
            execution.output = sink.first_choice.as_ref().and_then(|choice| choice.get()).cloned();
            match sink.refusal.take() {
                _ if interrupted => cancelled,
                Some(diagnostic) => fail(diagnostic),
                None => fail(transport_failed(&outcome.settlement)),
            }
        }
    };
    execution.diagnostic = diagnostic;
    drop(sink);
    execution.result = if let Some(closing) = stream {
        settle_stream_now(&access, &owner, lifecycle, decision, closing).await.map(|(status, output)| {
            execution.output = output;
            status
        })
    } else { settle_now(&access, &owner, lifecycle, decision).await };
    execution
}

/// `getTools()` for a claimed send: lists its tools and offers them in its request. Static admission refuses a send
/// with tool entries on a family whose tool rounds the owner does not run, so such a send lists none.
async fn offer_tools(send_tools: SendTools, selection: super::tool_entries::ToolSelection, config: &mut ReadyConfig,
    context: &TransportContext) -> Result<Tools, Failure> {
    let SendTools { registry, rng, .. } = send_tools;
    // The main send gives `getTools` no signal, so the listing does not observe Stop.
    let budget = Budget::new(*context.budget.limits(), Arc::new(AtomicBool::new(false))).map_err(|error| transport::at(Stage::Request, error))?;
    let mut tools = Tools::new(registry, selection.selected, selection.call_only, selection.entries, rng).map_err(super::tool_driver::tools_failure)?;
    let listed = match tools.list(&budget).await.map_err(super::tool_driver::tools_failure)? {
        Ok(listed) => listed,
        // A client that throws fails the TypeScript send with what it threw.
        Err(thrown) => return Err(Failure::Sdk { stage: Stage::Request, message: thrown }),
    };
    if listed.is_empty() { return Ok(tools); }
    match config {
        ReadyConfig::Compatible { provider: CompatibleProvider::OpenAiCompatible(openai), .. } if openai.serves_tool_loop() => {
            openai.offer(listed.into_iter().map(|tool| ir::provider::ToolSpec { name: tool.name, description: tool.description,
                input_schema: tool.input_schema }).collect());
        }
        ReadyConfig::Compatible { provider: CompatibleProvider::Plugin(_), .. } => {}
        _ => return Err(super::provider_http::diagnostic("unsupported", Stage::Request, Some("tools.loop"), None, None)),
    }
    Ok(tools)
}

/// The journal claims of a send's follow-up requests.
struct JournalFollowUps {
    access: Arc<dyn OwnerStore>,
    owner: Owner,
    lifecycle_id: String,
    cancel: Cancellation,
    /// The dispatch the next follow-up replaces, shared with the attempt loop.
    dispatch: Arc<Mutex<Option<String>>>,
}

impl FollowUps for JournalFollowUps {
    fn claim(&mut self) -> tools::Pending<'_, Result<bool, Failure>> {
        Box::pin(async move {
            let interrupted = || super::provider_http::diagnostic("interrupted", Stage::Request, Some("follow-up-claim"), None, None);
            let current = self.dispatch.lock().unwrap_or_else(PoisonError::into_inner).clone().ok_or_else(interrupted)?;
            let (owner, id, cancel) = (self.owner.clone(), self.lifecycle_id.clone(), self.cancel.clone());
            let claim = joined(segment(&self.access, move |store| store.waiting_for_admission(|store| {
                if cancel.is_cancelled() { return Ok(None); }
                store.generation_claim_follow_up(&owner, &id, &current).map(Some)
            }))).await;
            match claim {
                Ok(Some(DispatchClaim::Issued { dispatch_id, .. })) => {
                    *self.dispatch.lock().unwrap_or_else(PoisonError::into_inner) = Some(dispatch_id);
                    Ok(true)
                }
                // A stop or a terminal decision was admitted first.
                Ok(_) => Ok(false),
                // A lost acknowledgement is never permission to send the request.
                Err(_) => Err(interrupted()),
            }
        })
    }
}

fn settle_abandoned(store: &mut PersistentStore, owner: &Owner, reason: Option<CancelReason>, pending: Option<Pending>,
    live_output: Option<Arc<LiveOutput>>, mut records: Option<Arc<ToolCallRecords>>) -> StoreResult<Status> {
    // A closing receipt could have the same text as an unacknowledged terminal offer. Once Stop
    // was heard, settle that request with the durable record instead of guessing from its text hash.
    if let (Some(reason), Some(closing)) = (reason, pending.as_ref().and_then(Pending::stream_closing)) {
        return closing.settle(store, owner, TerminalDecision::Cancelled { reason });
    }
    let decision = match pending {
        // A hard stop the preparing lifecycle heard before its promotion was observed settles as that cancellation.
        Some(Pending::PreparingHard) => TerminalDecision::Cancelled { reason: reason.unwrap_or(CancelReason::Lifecycle) },
        Some(Pending::Decision(decision)) => decision,
        Some(Pending::StreamDecision { decision, closing }) => return closing.settle(store, owner, decision),
        Some(Pending::Offer { sequence, output_hash, committed, uncommitted, stream }) => {
            let decision = match resolve_offer(store, owner, sequence, &output_hash, stream.is_some())? {
                Some(OutputResolution::Committed(_)) => { records = None; committed }
                Some(OutputResolution::Uncommitted) | None => uncommitted,
                Some(OutputResolution::Unresolved) => {
                    let status = store.generation_status(&owner.ticket)?;
                    if status.phase.terminal() { return Ok(status); }
                    return Err(StoreError::CommitBusy);
                },
            };
            if let Some(closing) = stream { return closing.settle(store, owner, decision); }
            decision
        },
        None => match (reason, store.generation_execution(&owner.ticket)?) {
            (Some(reason), _) => {
                let decision = TerminalDecision::Cancelled { reason };
                if let Some(output) = live_output {
                    return StreamClosing { output: output.freeze() }.settle(store, owner, decision);
                }
                decision
            },
            // Without a caller's signal an issued request is uncertain, as it is for a foreign owner.
            (None, Some(execution)) if execution.dispatch_id.is_some() && execution.cancel.is_none() => return store.generation_settle_lost(owner),
            (None, _) => TerminalDecision::Cancelled { reason: CancelReason::Lifecycle },
        },
    };
    settle(store, owner, decision, records.as_deref())
}

// Live owners keep running; an abandoned or deferred lifecycle settles here without HTTP or preparation.
pub(crate) fn resolve_owner(store: &mut PersistentStore, ticket: &Ticket) -> StoreResult<Status> {
    let scope = scope(store)?;
    let entry = registry().entries.iter().find(|entry| entry.scope == scope && &entry.owner.ticket == ticket)
        .map(|entry| (entry.owner.clone(), entry.lifecycle_id.clone(), entry.live.strong_count() > 0,
            entry.reason, entry.pending.clone(), entry.stream.clone(), entry.tool_calls.clone()));
    let Some((owner, id, live, reason, pending, stream, records)) = entry else { return store.generation_recover(ticket) };
    let remove = || registry().entries.retain(|entry| !(entry.scope == scope && &entry.owner.ticket == ticket && entry.lifecycle_id == id));
    let preparing_entry = registry().entries.iter().find(|entry| entry.scope == scope && &entry.owner.ticket == ticket && entry.lifecycle_id == id)
        .is_some_and(|entry| matches!(entry.phase, LifecyclePhase::Preparing { .. }));
    if preparing_entry {
        if store.generation_execution(ticket)?.is_some_and(|execution| execution.lifecycle_id == id) {
            if let Some(entry) = registry().entries.iter_mut().find(|entry| entry.scope == scope && &entry.owner.ticket == ticket && entry.lifecycle_id == id) { entry.phase = LifecyclePhase::Ready; }
        } else {
            if live { return store.generation_status(ticket); }
            flush_preparing(store, &scope, ticket, &id)?;
            let settled = if matches!(&pending, Some(Pending::PreparingHard)) {
                store.generation_settle_preparing_hard(&owner, &id)
            } else { store.generation_settle_preparing_lost(&owner, &id) };
            return match settled {
                Ok(status) => { if status.phase.terminal() && !status.pending_commit { remove(); } Ok(status) }
                Err(error) if ["preparing-evidence-lost", "stale-target", "stale-owner", "stale-lifecycle"].iter().any(|code| is_code(&error, code)) => {
                    remove(); store.generation_recover(ticket)
                }
                Err(error) if is_code(&error, "expired-ticket") || is_code(&error, "unknown-ticket") => { remove(); Err(error) }
                Err(error) => Err(error),
            };
        }
    }
    if live { return store.generation_status(ticket); }
    match settle_abandoned(store, &owner, reason, pending, stream, records) {
        Ok(status) => { remove(); Ok(status) }
        // Without execution evidence, or with a record this owner no longer holds, the lifecycle has nothing
        // left to settle; recovery answers for the record.
        Err(error) if ["execution-evidence-lost", "stale-target", "stale-owner", "stale-lifecycle"].iter().any(|code| is_code(&error, code)) => {
            remove();
            store.generation_recover(ticket)
        }
        Err(error) if is_code(&error, "expired-ticket") || is_code(&error, "unknown-ticket") => { remove(); Err(error) }
        // An unresolved offer or a store failure stays a recovery obligation.
        Err(error) => Err(error),
    }
}

// The bounded pass before reservation and capacity admission; a failed resolution stays pending.
pub(crate) fn reconcile(store: &mut PersistentStore) -> StoreResult<()> {
    reconcile_limited(store, MAX_RECONCILED, &mut resolve_owner)
}

// A failed entry moves behind the others, so entries that keep failing cannot hold the front of every pass.
pub(super) fn reconcile_limited(store: &mut PersistentStore, pass: usize,
    resolve: &mut dyn FnMut(&mut PersistentStore, &Ticket) -> StoreResult<Status>) -> StoreResult<()> {
    let scope = scope(store)?;
    let entries: Vec<(Ticket, String)> = registry().entries.iter().filter(|entry| entry.scope == scope && entry.live.strong_count() == 0)
        .take(pass).map(|entry| (entry.owner.ticket.clone(), entry.lifecycle_id.clone())).collect();
    for (ticket, id) in entries {
        if resolve(store, &ticket).is_ok() { continue; }
        let mut registry = registry();
        if let Some(index) = registry.entries.iter().position(|entry| entry.scope == scope && entry.owner.ticket == ticket && entry.lifecycle_id == id) {
            let entry = registry.entries.remove(index);
            registry.entries.push(entry);
        }
    }
    Ok(())
}

#[cfg(test)]
mod retry_tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn overload_wait_is_cancellable_until_the_full_delay_elapses() {
        let cancel = Cancellation::new();
        let start = tokio::time::Instant::now();
        assert!(wait_for_retry(&cancel, 1000).await.is_ok());
        assert_eq!(start.elapsed(), Duration::from_secs(1));

        let start = tokio::time::Instant::now();
        let (result, ()) = tokio::join!(wait_for_retry(&cancel, 1000), async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            cancel.cancel();
        });
        assert!(matches!(result, Err(Failure::Cancelled)));
        assert_eq!(start.elapsed(), Duration::from_millis(500));
    }

    #[test]
    fn retry_policy_only_repeats_eligible_failures_before_any_offer() {
        let provider = |category, detail| Failure::Provider {
            category, stage: Stage::BufferedJson, detail, status: Some(503), message: None, prefix: None,
        };
        for (failure, eligible) in [
            (provider("network", None), true),
            (provider("http", None), true),
            (provider("decode", Some("invalid-json")), true),
            (provider("decode", Some("unsupported-reply")), false),
            (Failure::Type { stage: Stage::Request, operation: "openai-request" }, false),
            (Failure::Limit("response-body-bytes"), false),
            (Failure::Cancelled, false),
            (Failure::Consumer { stage: Stage::Offer }, false),
            (Failure::DeliveryUnknown, false),
        ] {
            let mut attempts = BufferedAttempts::OpenAi { remaining: 1 };
            assert_eq!(attempts.after_failure(&failure, true, true), Next::Stop, "{failure:?}");
            assert_eq!(attempts.after_failure(&failure, true, false), if eligible { Next::Retry { wait_ms: 0 } } else { Next::Stop }, "{failure:?}");
        }
    }
}
