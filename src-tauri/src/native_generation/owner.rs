use super::{
    anthropic_transport::{self, AnthropicConfig},
    aux_request::{BannedScripts, BufferedAttempts},
    cohere_transport::{self, CohereConfig},
    plugin_transport::{self, PluginConfig},
    gemini_transport::{self, GeminiConfig},
    host_port::{HostAnswer, HostCall, HostPort},
    inputs::PreparationSnapshot,
    live_output::{LiveOutput, StreamEmotions},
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
    owner_response::{self, descriptor, Previewed, Refusal, ReplyProgress, StreamPreview},
    preparation_effects::PreparedVariablePlan,
    prepare::{unescape_messages, PreparedOllamaTurn, RequestSchema},
    tool_driver::{FollowUps, ToolCallRecords, ToolLoopSettings, ToolSession},
    tools::{self, Tools},
};
use crate::native_mcp::McpOwner;
use crate::persistent_store::{
    commands::hypa::native_cache::NativeCache,
    generation::{CancelReason, CheckpointRows, ClosingOutput, DispatchClaim, FailureDescriptor, ListenerCommit, OutputInfo, OutputReceipt, OutputResolution, StreamClosing, TerminalDecision},
    PersistentStore, StoreError, StoreResult,
};
use crate::native_script::lua_thread::RequestListenerNoticeSink;
use async_trait::async_trait;
use risunest_ir::{self as ir, chat::PromptMessage, Budget, Error as CompatError, Text};
use risunest_providers::common::attempts::Next;
use std::{cell::Cell, sync::{atomic::AtomicBool, Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak}, time::{Duration, Instant}};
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
// A receive usually ends within seconds. One that lost its connection lasts until the next one.
pub(super) const RECEIVE_WAIT: Duration = Duration::from_secs(30);
const RECEIVE_PAUSE: Duration = Duration::from_millis(100);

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
    pub(super) receive_wait: Duration,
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
            receive_wait: RECEIVE_WAIT,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum HypaProgress { Summary(usize), Similarity(usize) }

pub(super) type HypaProgressSink = Arc<dyn Fn(Option<HypaProgress>) + Send + Sync>;

// Raw navigator metadata captured once at native host initialization.
#[derive(Clone)]
pub(crate) struct OwnerHost {
    pub(super) lua_request: Option<super::lua_admission::LuaRequest>,
    pub(super) inlays: Option<super::inlay_read::Reader>,
    pub(super) inlay_encoder: Option<super::gemini_images::Encoder>,
    pub(super) ban_updates: Option<(super::aux_request::BanUpdates, Arc<AtomicBool>)>,
    user_agent: Arc<str>,
    request_listener_notice: Option<RequestListenerNoticeSink>,
    output_listener_notice: Option<RequestListenerNoticeSink>,
    output_trigger_notice: Option<RequestListenerNoticeSink>,
    speech: Option<owner_response::SpeechSink>,
    regex_notice: Option<Arc<dyn Fn() + Send + Sync>>,
    process_emotions: Option<Arc<dyn Fn(Vec<String>) + Send + Sync>>,
    hypa_progress: Option<HypaProgressSink>,
}

impl OwnerHost {
    pub(super) fn user_agent(&self) -> &str { &self.user_agent }
    pub(super) fn hypa_progress_sink(&self) -> Option<HypaProgressSink> { self.hypa_progress.clone() }
    pub(super) fn with_hypa_progress(mut self, sink: HypaProgressSink) -> Self {
        self.hypa_progress = Some(sink);
        self
    }
    pub(super) fn request_listener_notice(&self) -> Option<RequestListenerNoticeSink> { self.request_listener_notice.clone() }
    pub(super) fn with_listener_notices(mut self, request: RequestListenerNoticeSink, output: RequestListenerNoticeSink,
        output_trigger: RequestListenerNoticeSink) -> Self {
        self.request_listener_notice = Some(request);
        self.output_listener_notice = Some(output);
        self.output_trigger_notice = Some(output_trigger);
        self
    }

    pub(super) fn with_lua_request<R: tauri::Runtime>(mut self, app: tauri::AppHandle<R>) -> Self {
        self.lua_request = Some(Arc::new(move |url| Box::pin(crate::native_services::lua_request::request(&app, url))));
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

    pub(super) fn with_process_emotions(mut self, sink: Arc<dyn Fn(Vec<String>) + Send + Sync>) -> Self {
        self.process_emotions = Some(sink);
        self
    }

    pub(super) fn take_process_emotions_sink(&mut self) -> Option<Arc<dyn Fn(Vec<String>) + Send + Sync>> {
        self.process_emotions.take()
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
            speech: None, regex_notice: None, process_emotions: None, hypa_progress: None, inlays: None, inlay_encoder: None,
            lua_request: None, ban_updates: None })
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

/// Another device's changes arrive in steps, and the store refuses every other commit until the last one. A commit
/// waits for it outside its segment, because renderer maintenance waits for admitted segments to end.
pub(super) struct ReceiveWait { stops: Vec<Cancellation>, limit: Duration, state: Mutex<ReceiveState> }

#[derive(Default)]
struct ReceiveState { waited: bool, outlived: Option<String> }

impl ReceiveWait {
    pub(super) fn new(stops: Vec<Cancellation>, limit: Duration) -> Arc<Self> {
        Arc::new(Self { stops, limit, state: Mutex::default() })
    }

    // The commit answers for itself once a Stop, the limit or a failed read ends the wait.
    fn blocks(&self, store: &PersistentStore, started: Instant) -> bool {
        let Ok(Some(receive)) = store.generation_blocking_receive() else { return false };
        if self.stops.iter().any(Cancellation::is_cancelled) { return false; }
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.outlived.as_ref() == Some(&receive) { return false; }
        if started.elapsed() >= self.limit {
            state.outlived = Some(receive);
            return false;
        }
        state.waited = true;
        true
    }

    /// `work` runs once, and hears whether a commit of this wait has been held up.
    pub(super) fn run<T>(&self, access: &dyn OwnerStore, work: impl FnOnce(&mut PersistentStore, bool) -> StoreResult<T>) -> StoreResult<T> {
        let started = Instant::now();
        let mut work = Some(work);
        loop {
            let (mut output, mut blocked) = (None, false);
            access.segment(&mut |store| {
                if work.is_none() { return; }
                blocked = self.blocks(store, started);
                if blocked { return; }
                let waited = self.state.lock().unwrap_or_else(PoisonError::into_inner).waited;
                output = work.take().map(|work| work(store, waited));
            })?;
            if !blocked { return output.unwrap_or_else(|| Err(invalid("segment-skipped"))); }
            std::thread::sleep(RECEIVE_PAUSE.min(self.limit));
        }
    }

    pub(super) fn segment<T: Send + 'static>(self: &Arc<Self>, access: &Arc<dyn OwnerStore>,
        work: impl FnOnce(&mut PersistentStore, bool) -> StoreResult<T> + Send + 'static) -> JoinHandle<StoreResult<T>> {
        let (receive, access) = (Arc::clone(self), Arc::clone(access));
        tokio::task::spawn_blocking(move || receive.run(&*access, work))
    }
}

#[derive(Clone)]
enum Pending {
    PreparingHard,
    Decision(TerminalDecision),
    StreamDecision { decision: TerminalDecision, closing: StreamClosing },
    // An offered output whose commit is unknown or was refused as busy. Recovery resolves it, writing it again when
    // nothing landed, before choosing the decision.
    Offer { offer: Arc<OfferWrite>, committed: TerminalDecision, uncommitted: TerminalDecision, stream: Option<StreamClosing> },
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
    hard_cancel: Cancellation,
    reason: Option<CancelReason>,
    phase: LifecyclePhase,
    output_lua: bool,
    watch_bans: bool,
    stream: Option<Arc<LiveOutput>>,
    stream_pending: bool,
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

pub(super) fn request_patch_owner(scope: &str, ticket: &Ticket, lifecycle_id: &str) -> StoreResult<Owner> {
    registry().entries.iter().find(|entry| entry.scope == scope && &entry.owner.ticket == ticket
        && entry.lifecycle_id == lifecycle_id && matches!(entry.phase, LifecyclePhase::Ready)
        && entry.live.strong_count() != 0 && entry.pending.is_none() && entry.reason.is_none() && !entry.cancel.is_cancelled())
        .map(|entry| entry.owner.clone()).ok_or_else(|| invalid("stale-lifecycle"))
}

// Receipt resolution can race Stop or finish after the driver dropped its capability.
fn request_tool_calls(scope: &str, ticket: &Ticket, lifecycle_id: &str) -> Option<Arc<ToolCallRecords>> {
    registry().entries.iter().find(|entry| entry.scope == scope && &entry.owner.ticket == ticket
        && entry.lifecycle_id == lifecycle_id && matches!(entry.phase, LifecyclePhase::Ready))
        .and_then(|entry| entry.tool_calls.clone())
}

pub(crate) fn retire_request_graph(scope: &str, ticket: &Ticket, lifecycle_id: &str) {
    if let Some(records) = request_tool_calls(scope, ticket, lifecycle_id) { records.retire_graph(); }
}

pub(crate) fn retired_graph(scope: &str, ticket: &Ticket, lifecycle_id: &str, graph: &PreparedVariablePlan) -> bool {
    request_tool_calls(scope, ticket, lifecycle_id).is_some_and(|records| records.retired_graph(graph))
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

pub(crate) struct Lifecycle {
    scope: String, ticket: Ticket, id: String, live: Option<Arc<()>>,
    cancel: Cancellation, hard_cancel: Cancellation,
}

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
        let hard_cancel = Cancellation::new();
        let id = uuid::Uuid::new_v4().to_string();
        registry.entries.push(Entry { scope: scope.clone(), owner: owner.clone(), lifecycle_id: id.clone(), live: Arc::downgrade(&live),
            cancel: cancel.clone(), hard_cancel: hard_cancel.clone(), reason: None, phase, output_lua: false, watch_bans: true,
            stream: None, stream_pending: false, tool_calls: None, requested_hard: None, pending: None });
        Ok(Self { scope, ticket: owner.ticket.clone(), id, live: Some(live), cancel, hard_cancel })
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
    fn retained_tool_calls(&self) -> Option<Arc<ToolCallRecords>> {
        registry().entries.iter().find(|entry| self.owns(entry)).and_then(|entry| entry.tool_calls.clone())
    }
    fn stop_watching_bans(&self) {
        if let Some(entry) = registry().entries.iter_mut().find(|entry| self.owns(entry)) { entry.watch_bans = false; }
    }
    fn start_stream(&self, info: OutputInfo, pending: bool, prepared_inlays: Option<Arc<[String]>>) -> Arc<LiveOutput> {
        let mut registry = registry();
        let entry = registry.entries.iter_mut().find(|entry| self.owns(entry)).expect("live owner registered");
        entry.stream_pending = pending;
        let tool_calls = entry.tool_calls.clone();
        let output = entry.stream.get_or_insert_with(|| Arc::new(LiveOutput::new(info, tool_calls, prepared_inlays)));
        if entry.cancel.is_cancelled() { output.close(); }
        output.clone()
    }
    fn discard_stream(&self) {
        if let Some(entry) = registry().entries.iter_mut().find(|entry| self.owns(entry)) {
            if let Some(stream) = entry.stream.take() { stream.close(); }
        }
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
            self.hard_cancel.cancel_as(CancelOrigin::Owner);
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
    signal_from(registry().entry(scope, ticket), reason, SignalTarget::Any)
}

// An edit can arrive after a reply is accepted or the last eligible model is exhausted.
// Decide under the same lock as acceptance so a late watcher also skips the durable Stop.
pub(super) fn signal_before_reply(scope: &str, ticket: &Ticket) -> Option<(Presence, Option<(Owner, StreamClosing)>)> {
    let mut registry = registry();
    let entry = registry.entry(scope, ticket);
    if entry.as_ref().is_some_and(|entry| !entry.watch_bans) { return None; }
    Some(signal_from(entry, CancelReason::User, SignalTarget::Any))
}

// Signals only a lifecycle its driver still holds. A dropped one is left to its recovery, which a stop it never heard
// does not decide.
pub(crate) fn signal_live(scope: &str, ticket: &Ticket, reason: CancelReason) -> Presence {
    signal_from(registry().entry(scope, ticket), reason, SignalTarget::Live).0
}

// A delayed page release must never cancel a primary that has already taken ownership.
pub(super) fn signal_preparing_page_loss(scope: &str, ticket: &Ticket) {
    signal_from(registry().entry(scope, ticket), CancelReason::Authority, SignalTarget::Preparing);
}

impl Registry {
    fn entry(&mut self, scope: &str, ticket: &Ticket) -> Option<&mut Entry> {
        self.entries.iter_mut().find(|entry| entry.scope == scope && &entry.owner.ticket == ticket)
    }
}

enum SignalTarget { Any, Live, Preparing }

fn signal_from(entry: Option<&mut Entry>, reason: CancelReason, target: SignalTarget) -> (Presence, Option<(Owner, StreamClosing)>) {
    let Some(entry) = entry else { return (Presence::Absent, None) };
    let live = entry.live.strong_count() != 0;
    if !matches!(target, SignalTarget::Any) && !live { return (Presence::Abandoned, None); }
    if matches!(target, SignalTarget::Preparing) && matches!(entry.phase, LifecyclePhase::Ready) { return (Presence::Absent, None); }
    // Freeze publication and signal Stop before copying potentially large tool results.
    if let Some(stream) = &entry.stream { stream.close(); }
    entry.reason.get_or_insert(reason);
    let origin = if reason == CancelReason::Lifecycle { CancelOrigin::Owner } else { CancelOrigin::Caller };
    // A page tool can still be running after User won the durable cancellation decision.
    if reason != CancelReason::User { entry.hard_cancel.cancel_as(origin); }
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
    let closing = entry.stream.as_ref().map(|stream| stream.freeze())
        .or_else(|| entry.pending.as_ref().and_then(Pending::stream_closing).cloned())
        .map(|stream| (entry.owner.clone(), stream));
    (if live { Presence::Live } else { Presence::Abandoned }, closing)
}

// Delivery races every output offer against cancellation. Let a running output Lua handler
// finish on a user Stop, including its open questions. A hard stop still wins immediately.
pub(super) struct OutputLua<'a>(&'a Cancellation);

impl<'a> OutputLua<'a> {
    pub(super) fn begin(cancel: &'a Cancellation) -> Self {
        let active = Self(cancel);
        active.set_deferred(true);
        active
    }

    fn set_deferred(&self, deferred: bool) {
        if let Some(entry) = registry().entries.iter_mut().find(|entry| Arc::ptr_eq(&entry.cancel.flag(), &self.0.flag())) {
            entry.output_lua = deferred;
            if !deferred && entry.reason == Some(CancelReason::User) { entry.cancel.cancel(); }
        }
    }

    // Apply a pending Stop before dispatch and keep the image interruptible until the page replies.
    pub(super) fn image<T>(&self, run: impl FnOnce() -> T) -> Option<T> {
        self.set_deferred(false);
        let reply = (!self.0.is_cancelled()).then(run);
        self.set_deferred(true);
        reply.filter(|_| !self.0.is_cancelled())
    }

    // An outstanding question may finish on Stop, but its answer must not start another paid request.
    pub(super) fn stop_requested(&self) -> bool {
        registry().entries.iter().any(|entry| entry.reason.is_some() && Arc::ptr_eq(&entry.cancel.flag(), &self.0.flag()))
    }

    pub(super) fn lost(&self) { output_authority_lost(self.0); }
}

pub(super) fn output_authority_lost(cancel: &Cancellation) {
    if let Some(entry) = registry().entries.iter_mut().find(|entry| Arc::ptr_eq(&entry.cancel.flag(), &cancel.flag())) {
        entry.reason.get_or_insert(CancelReason::Authority);
        entry.hard_cancel.cancel();
        entry.cancel.cancel();
    }
}

impl Drop for OutputLua<'_> {
    fn drop(&mut self) {
        self.set_deferred(false);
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
                    entry.hard_cancel.cancel_as(CancelOrigin::Caller);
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

pub(super) fn schema_failure(error: ir::stage::StageError) -> Failure {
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
    BlockedPlugin(u32),
}

impl CompatibleProvider {
    pub(super) fn take_bias_error(&self, prepared: &mut PreparedOllamaTurn) -> Option<Box<Diagnostic>> {
        match self {
            Self::OpenAiCompatible(config) if !config.is_responses() => prepared.deferred_chat_bias_error.take(),
            Self::NovelAi(_) => prepared.deferred_novelai_bias_error.take(),
            _ => None,
        }
    }

    pub(super) fn uses_schema_variables(&self, schema: &RequestSchema, preview: bool) -> bool {
        match self {
            Self::OpenAiCompatible(config) => schema.uses_variables(config.sends_schema(), preview),
            Self::Gemini(config) if !config.has_retry_request() => schema.uses_variables(true, preview),
            Self::Anthropic(config) if !preview && !config.is_streaming() => schema.uses_anthropic_variables(),
            _ => false,
        }
    }

    pub(super) fn apply_schema(&mut self, schema: Option<&mut RequestSchema>, preview: bool, budget: &Budget) -> Result<(), Failure> {
        let Some(schema) = schema else { return Ok(()) };
        let send_schema = match self {
            Self::OpenAiCompatible(config) => config.sends_schema(),
            Self::Gemini(config) if !config.has_retry_request() => true,
            Self::Anthropic(config) if !preview && !config.is_streaming() => {
                config.set_extract_json(schema.resolve_anthropic(budget).map_err(schema_failure)?);
                return Ok(());
            }
            _ => return Ok(()),
        };
        let (schema, extract) = schema.resolve(send_schema, preview, budget).map_err(schema_failure)?;
        match self {
            Self::OpenAiCompatible(config) => config.set_schema(schema, extract),
            Self::Gemini(config) => config.set_schema(schema, extract),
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
            Self::BlockedPlugin(retries) => BufferedAttempts::OpenAi { remaining: *retries },
            Self::Cohere(config) => BufferedAttempts::OpenAi { remaining: config.retry_count() },
        }
    }

    pub(super) fn with_tool_loop(self, settings: ToolLoopSettings) -> Self {
        match self {
            Self::OpenAiCompatible(config) => Self::OpenAiCompatible(Box::new(config.with_tool_loop(settings))),
            Self::Gemini(config) => Self::Gemini(Box::new(config.with_tool_loop(settings))),
            Self::Anthropic(config) => Self::Anthropic(Box::new(config.with_tool_loop(settings))),
            provider => provider,
        }
    }

    // Lend the single listing to the active model for all retries and follow-ups.
    pub(super) fn offer_tools(&mut self, session: &mut ToolSession) {
        match self {
            Self::OpenAiCompatible(config) => config.offer(std::mem::take(&mut session.offered)),
            Self::Gemini(config) => config.offer(std::mem::take(&mut session.offered)),
            Self::Anthropic(config) if config.serves_tool_loop() => config.offer(std::mem::take(&mut session.offered)),
            _ => {}
        }
    }

    pub(super) fn return_tools(&mut self, session: &mut ToolSession) {
        session.offered = match self {
            Self::OpenAiCompatible(config) => config.take_offered(),
            Self::Gemini(config) => config.take_offered(),
            Self::Anthropic(config) if config.serves_tool_loop() => config.take_offered(),
            _ => return,
        };
    }

    // Buffered Chat, Responses and Claude validate the original tool offer on a charset
    // retry, then skip execution when the session has already run tools.
    pub(super) fn attempt_tools<'a>(&self, session: Option<&'a mut ToolSession>) -> Option<&'a mut ToolSession> {
        session.filter(|session| !session.tools_ran() || match self {
            Self::OpenAiCompatible(config) => !config.is_streaming(),
            Self::Anthropic(config) => !config.is_streaming(),
            _ => false,
        })
    }

    pub(super) async fn generate_with_tools(&mut self, prompt: Vec<PromptMessage>, tools: Option<&mut ToolSession>, schema: Option<&mut RequestSchema>,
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
                    let (outcome, allow_retry) = Box::pin(openai_transport::generate_streamed_with_tools(prompt, config, tools, limits, context, sink)).await;
                    (outcome, false, allow_retry)
                } else {
                    (Box::pin(openai_transport::generate_with_tools(prompt, config, tools, limits, context, sink)).await, false, true)
                }
            }
            Self::Gemini(config) => Box::pin(gemini_transport::generate_with_tools(prompt, config, tools, limits, context, sink)).await,
            Self::Anthropic(config) if config.is_streaming() =>
                Box::pin(anthropic_transport::generate_streamed(prompt, config, limits, context, sink)).await,
            Self::Anthropic(config) => {
                let (outcome, overloaded) = Box::pin(anthropic_transport::generate_with_tools(prompt, config, tools, limits, context, sink)).await;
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
            Self::BlockedPlugin(_) => {
                // Unlike a plugin rejection, this failure names no model and can advance to another target.
                let failure = super::provider_http::diagnostic("decode", Stage::Request, Some("plugin-blocked"), None,
                    Some(super::aux_request::BLOCKED_PLUGIN_MESSAGE.encode_utf16().collect()));
                (transport::Delivery::new(context, sink).settle(Err(failure)), false, true)
            }
            Self::Cohere(config) => (Box::pin(cohere_transport::generate(prompt, config, limits, context, sink)).await, false, true),
        }
    }
}

impl ReadyConfig {
    fn has_wire_retry(&self) -> bool {
        matches!(self, Self::Compatible { provider: CompatibleProvider::Gemini(config), .. } if config.has_retry_request())
    }

    fn offer_tools(&mut self, session: &mut ToolSession) {
        if let Self::Compatible { provider, .. } = self { provider.offer_tools(session); }
    }

    fn return_tools(&mut self, session: &mut ToolSession) {
        if let Self::Compatible { provider, .. } = self { provider.return_tools(session); }
    }

    fn is_batch(&self) -> bool {
        matches!(self, Self::Compatible { provider: CompatibleProvider::Anthropic(config), .. } if config.is_batch())
    }

    // The caller also checks transport eligibility and that no tool or reply was accepted.
    fn allows_fallback(&self, failure: &Failure) -> bool {
        match self {
            Self::Ollama(_) | Self::Compatible { provider: CompatibleProvider::Plugin(_), .. } => false,
            Self::Compatible { provider: CompatibleProvider::Anthropic(_), .. } => anthropic_transport::retryable(failure),
            Self::Compatible { .. } => openai_transport::retryable(failure),
        }
    }

    fn is_streaming(&self) -> bool {
        match self {
            Self::Ollama(config) => config.streaming,
            Self::Compatible { provider: CompatibleProvider::OpenAiCompatible(config), .. } => config.is_streaming(),
            Self::Compatible { provider: CompatibleProvider::Anthropic(config), .. } => config.is_streaming(),
            Self::Compatible { provider: CompatibleProvider::Gemini(config), .. } => config.is_streaming(),
            Self::Compatible { provider: CompatibleProvider::Mistral(_), .. } => false,
            Self::Compatible { provider: CompatibleProvider::TextTemplate(config), .. } => config.is_streaming(),
            Self::Compatible { provider: CompatibleProvider::NovelAi(_) | CompatibleProvider::NovelList(_)
                | CompatibleProvider::LegacyInstruct(_) | CompatibleProvider::Echo(_), .. } =>
                false,
            Self::Compatible { provider: CompatibleProvider::Cohere(_) | CompatibleProvider::Plugin(_)
                | CompatibleProvider::BlockedPlugin(_), .. } => false,
        }
    }

    // Plugin providers choose between a single reply and a stream when they answer.
    fn checks_bans(&self) -> bool {
        if self.is_streaming() { return false; }
        match self {
            Self::Compatible { provider: CompatibleProvider::NovelList(_) | CompatibleProvider::BlockedPlugin(_), .. } => false,
            Self::Compatible { provider: CompatibleProvider::OpenAiCompatible(config), .. } => !config.multi_gen(),
            _ => true,
        }
    }

    fn active_bans(&self, prepared: &PreparedOllamaTurn) -> Arc<BannedScripts> {
        if prepared.banned.is_empty() || self.checks_bans() { prepared.banned.clone() } else { Default::default() }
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
                CompatibleProvider::BlockedPlugin(_) => String::new(),
            },
        }
    }
}

pub(super) struct FallbackTarget {
    pub(super) config: ReadyConfig,
    pub(super) format: Option<risunest_providers::common::reformat::MessageFormat>,
}

pub(super) struct Fallbacks {
    remaining: std::collections::VecDeque<FallbackTarget>,
    prompt: FallbackPrompt,
    after_request: bool,
    when_blank: bool,
    base_label: String,
}

impl Fallbacks {
    pub(super) fn new(remaining: std::collections::VecDeque<FallbackTarget>, base_label: String, prepared: &mut PreparedOllamaTurn,
        snapshot: &super::inputs::PreparationSnapshot) -> Self {
        let prompt = if remaining.is_empty() { FallbackPrompt::default() } else { FallbackPrompt::new(prepared, snapshot) };
        let after_request = snapshot.host.as_ref().is_some_and(|host| host.has_after_request(false));
        let when_blank = !super::inputs::fallback_models(&snapshot.preset, &snapshot.root).is_empty()
            && super::inputs::fallback_when_blank(&snapshot.preset, &snapshot.root);
        Self { remaining, prompt, after_request, when_blank, base_label }
    }

    fn next(&self) -> Option<&ReadyConfig> { self.remaining.front().map(|target| &target.config) }
    fn has_next(&self) -> bool { !self.remaining.is_empty() }
    fn checks_bans(&self) -> bool { self.remaining.iter().any(|target| target.config.checks_bans()) }

    fn needs_host(&self) -> bool {
        self.remaining.iter().any(|target| self.prompt.before_request || (self.after_request && !target.config.is_streaming())
            || matches!(target.config, ReadyConfig::Compatible { provider: CompatibleProvider::Plugin(_), .. }))
    }

    fn advance(&mut self, prepared: &mut PreparedOllamaTurn, config: &mut ReadyConfig, after_request: &mut bool,
        context: &TransportContext) -> Result<(), Failure> {
        let next = self.remaining.pop_front().expect("next send target");
        *after_request = self.after_request && !next.config.is_streaming();
        self.prompt.advance_target(prepared, config, &context.budget, next, !self.remaining.is_empty())
    }
}

#[derive(Default)]
pub(super) struct FallbackPrompt {
    original: Vec<PromptMessage>,
    before_request: bool,
}

impl FallbackPrompt {
    pub(super) fn new(prepared: &mut PreparedOllamaTurn, snapshot: &super::inputs::PreparationSnapshot) -> Self {
        let original = prepared.before_request.take().or_else(|| prepared.buffered_messages.take()).expect("original send prompt");
        let before_request = snapshot.host.as_ref().is_some_and(super::cbs::HostCapture::has_before_request);
        Self { original, before_request }
    }

    // Only the active request owns a mutable copy. The last target can consume the original.
    pub(super) fn bind(&mut self, prepared: &mut PreparedOllamaTurn, config: &mut ReadyConfig, budget: &Budget,
        has_next: bool) -> Result<(), Failure> {
        let request_error = |error| transport::at(Stage::Request, error);
        let prompt = if has_next { copy_attempt_messages(&self.original, budget).map_err(request_error)? }
            else { std::mem::take(&mut self.original) };
        match config {
            ReadyConfig::Ollama(_) if self.before_request || prepared.request_triggers => prepared.before_request = Some(prompt),
            ReadyConfig::Ollama(_) => prepared.buffered_messages = Some(prompt),
            ReadyConfig::Compatible { provider, messages, .. } => {
                *messages = prompt;
                match provider {
                    CompatibleProvider::TextTemplate(config) => {
                        let stops = if has_next {
                            prepared.stop_strings.as_ref().map(|list| list.iter().map(|entry| entry.copy(budget))
                                .collect::<Result<Vec<_>, _>>()).transpose().map_err(request_error)?
                        } else { prepared.stop_strings.take() };
                        config.set_stop_strings(stops);
                    }
                    CompatibleProvider::OpenAiCompatible(config) if !config.is_responses() => {
                        config.set_chat_bias(std::mem::take(&mut prepared.chat_bias));
                    }
                    CompatibleProvider::NovelList(config) => config.set_bias(std::mem::take(&mut prepared.bias)),
                    CompatibleProvider::NovelAi(config) => {
                        config.set_bias(std::mem::take(&mut prepared.bias), std::mem::take(&mut prepared.bias_tokens));
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    pub(super) fn advance_target(&mut self, prepared: &mut PreparedOllamaTurn, config: &mut ReadyConfig, budget: &Budget,
        next: FallbackTarget, has_next: bool) -> Result<(), Failure> {
        // Return the charged prompt biases to the turn before replacing the active target.
        match config {
            ReadyConfig::Compatible { provider: CompatibleProvider::OpenAiCompatible(config), .. } if !config.is_responses() => {
                prepared.chat_bias = config.take_chat_bias();
            }
            ReadyConfig::Compatible { provider: CompatibleProvider::NovelList(config), .. } => prepared.bias = config.take_bias(),
            ReadyConfig::Compatible { provider: CompatibleProvider::NovelAi(config), .. } => {
                (prepared.bias, prepared.bias_tokens) = config.take_bias();
            }
            _ => {}
        }
        *config = next.config;
        prepared.messages.clear();
        prepared.before_request = None;
        prepared.buffered_messages = None;
        prepared.ollama_format = next.format;
        self.bind(prepared, config, budget, has_next)
    }
}

pub(crate) struct ReadyOllama {
    variables: super::preparation_effects::PreparedVariablePlan,
    owner: Owner,
    lifecycle: Lifecycle,
    prepared: PreparedOllamaTurn,
    config: ReadyConfig,
    fallbacks: Fallbacks,
    status: Status,
    response: owner_response::Response,
    after_request: bool,
    preparation_retention: Option<super::preparation_owner::PreparationRetention>,
    host_port: Option<Arc<HostPort>>,
    edit_output: bool,
    body_intercepters: bool,
    tools: Option<SendTools>,
}

/// What a send lists and calls its tools with: the MCP owner and the `Math.random` of `internal:dice`.
pub(super) struct SendTools {
    pub(super) registry: McpOwner,
    pub(super) rng: Box<dyn ir::rng::Rng + Send>,
    pub(super) alerts: Option<Arc<dyn Fn(String) + Send + Sync>>,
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
        self.response.lua_request = host.lua_request.clone();
        self.response.user_agent = host.user_agent.clone();
    }

    pub(super) fn apply_ban_updates(&mut self, updates: Option<&super::aux_request::BanUpdates>) {
        if let Some(banned) = updates.and_then(|updates| updates.borrow().clone()) {
            self.prepared.banned = banned;
        }
    }

    pub(super) fn new(owner: Owner, lifecycle: Lifecycle, prepared: PreparedOllamaTurn, (config, fallbacks): (ReadyConfig, Fallbacks), status: Status,
        mut snapshot: super::inputs::PreparationSnapshot, variables: super::preparation_effects::PreparedVariablePlan) -> Self {
        let streaming = config.is_streaming();
        if !config.checks_bans() && !fallbacks.checks_bans() { lifecycle.stop_watching_bans(); }
        let after_request = snapshot.host.as_ref().is_some_and(|host| host.has_after_request(streaming));
        let body_intercepters = snapshot.host.as_ref().is_some_and(|host| host.has_body_intercepters());
        // Pin the image request to the name this send expects after its own preparation writes.
        if super::emotion::image_enabled(&snapshot.history.character) {
            if let Some(name) = variables.character_name_write() {
                snapshot.history.character["name"] = serde_json::Value::String(name.to_owned());
            }
        }
        let response = owner_response::Response::new(snapshot, status.message_id.clone());
        let edit_output = response.has_edit_output();
        Self { variables, owner, lifecycle, prepared, config, fallbacks, status, response, after_request, preparation_retention: None, host_port: None,
            edit_output, body_intercepters, tools: None }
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
        if self.prepared.tools.has_page() || self.response.answers_page_calls() || self.after_request || self.response.has_before_request()
            || self.fallbacks.needs_host()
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
    pub(super) fn set_fallback_test_origin(&mut self, origin: &str) {
        for target in std::iter::once(&mut self.config).chain(self.fallbacks.remaining.iter_mut().map(|t| &mut t.config)) {
            match target {
                ReadyConfig::Compatible { provider: CompatibleProvider::OpenAiCompatible(config), .. } =>
                    config.set_direct_test_url(format!("{origin}/v1/chat/completions")),
                ReadyConfig::Compatible { provider: CompatibleProvider::Cohere(config), .. } => config.set_test_origin(origin),
                ReadyConfig::Compatible { provider: CompatibleProvider::NovelAi(config), .. } => config.set_test_origin(origin),
                ReadyConfig::Compatible { provider: CompatibleProvider::NovelList(config), .. } => config.set_test_origin(origin),
                ReadyConfig::Compatible { provider: CompatibleProvider::Echo(_), .. } => {}
                _ => panic!("unexpected fallback test provider"),
            }
        }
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
        self.prepared.before_request = None;
        let before_request = self.response.has_before_request();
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

// Live only. A failed request can append an error row, but never carries the prompt or tool records to the page.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ErrorInfo {
    pub(crate) generation_id: String,
    pub(crate) model: String,
    pub(crate) input_tokens: serde_json::Number,
    pub(crate) output_tokens: serde_json::Number,
    pub(crate) max_context: serde_json::Number,
    pub(crate) stage1: u64,
    pub(crate) returned_failure: bool,
}

impl ErrorInfo {
    fn new(info: &OutputInfo, model: String, generation_id: String) -> Self {
        Self { generation_id, model, input_tokens: info.input_tokens.clone(), output_tokens: info.output_tokens.clone(),
            max_context: info.max_context.clone(), stage1: 0, returned_failure: false }
    }

    fn terminal(&mut self, config: &ReadyConfig, sink: &CheckpointSink, outcome: &transport::Outcome, allow_retry: bool) {
        let Settlement::Failed(failure) = &outcome.settlement else { return; };
        if sink.accepted { return; }
        // Plugin rejections name their provider. A noRetry response names an explicit attempt. Exhaustion
        // without a response model keeps the original generation label.
        let named = match config {
            ReadyConfig::Compatible { provider: CompatibleProvider::Plugin(_), .. } => plugin_transport::retryable(failure),
            ReadyConfig::Compatible { provider: CompatibleProvider::TextTemplate(template), .. } if !allow_retry =>
                config.allows_fallback(failure) && !(template.is_horde() && matches!(failure, Failure::Provider { category: "network", .. })),
            _ => false,
        };
        self.returned_failure = named || (allow_retry && config.allows_fallback(failure));
        if named { self.model.clone_from(&sink.info.model); }
    }
}

#[derive(Debug)]
pub(crate) struct OwnerExecution {
    // An error leaves the recovery obligation in the lifecycle registry for `resolve_owner`.
    pub(crate) result: StoreResult<Status>,
    pub(crate) dispatch_id: Option<String>,
    pub(crate) output: Option<OutputReceipt>,
    pub(crate) diagnostic: Option<Diagnostic>,
    pub(crate) error_info: Option<ErrorInfo>,
    // Buffered commits and accepted stream passes update the WebView's `CharEmotion`; never journaled.
    pub(crate) emotions: Vec<String>,
    pub(crate) stream_emotions: Option<StreamEmotions>,
    pub(crate) unresolved_stream_emotions: Option<StreamEmotions>,
    pub(super) emotion_view: Option<Box<super::emotion::Pending>>,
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

// Everything an offered output needs to be written again once its first write is known not to have landed.
struct OfferWrite { checkpoint: Checkpoint, output_hash: String, inlays: Vec<String>, streaming: bool, reply: Option<OfferReply> }

// An IGP append only extends the stored message, so it carries none.
struct OfferReply { effects: PreparedVariablePlan, info: OutputInfo, rows: CheckpointRows }

impl OfferWrite {
    // Finished choices rewrite the first one where it is already stored. A reply without text has no choices.
    #[allow(clippy::too_many_arguments)]
    fn reply(sequence: u64, first: Option<OutputReceipt>, role: ir::chat::MessageRole, text: Option<String>, variants: Vec<String>,
        effects: PreparedVariablePlan, info: OutputInfo, inlays: Vec<String>, streaming: bool) -> Self {
        let (sequence, rows) = match first {
            Some(first) => (2, CheckpointRows::FinalChoices { first, role, variants }),
            None if text.is_some() => (sequence, CheckpointRows::Reply { role, variants }),
            None => (sequence, CheckpointRows::EmptyChoices),
        };
        let checkpoint = Checkpoint { sequence, text: text.unwrap_or_default() };
        let output_hash = rows.hash(&checkpoint.text);
        Self { checkpoint, output_hash, inlays, streaming, reply: Some(OfferReply { effects, info, rows }) }
    }

    fn run(&self, store: &mut PersistentStore, owner: &Owner, late: bool) -> StoreResult<Offered> {
        let Some(reply) = &self.reply else {
            // Update the same message, retaining its metadata, without repeating output effects or tool records.
            let written = store.generation_append_igp(owner, &self.checkpoint, &self.inlays);
            return offered(store, owner, self.checkpoint.sequence, &self.output_hash, &written);
        };
        offer_segment(store, owner, &self.checkpoint, &self.output_hash, &reply.effects, &reply.info, self.streaming,
            reply.rows.clone(), &self.inlays, late)
    }

    // The exact receipt decides first, so an output that landed without its acknowledgement is never written twice.
    fn resolve(&self, store: &mut PersistentStore, owner: &Owner) -> StoreResult<Offered> {
        match self.landed(store, owner)? {
            Offered::Uncommitted { closed: false } => {}
            resolved => return Ok(resolved),
        }
        // A write the store refuses for good, as for a deleted image, ends the offer.
        match self.run(store, owner, true) {
            Err(StoreError::Validation { .. }) => self.landed(store, owner),
            written => written,
        }
    }

    fn landed(&self, store: &mut PersistentStore, owner: &Owner) -> StoreResult<Offered> {
        let (sequence, hash) = (self.checkpoint.sequence, &self.output_hash);
        let resolution = if self.streaming { store.generation_resolve_stream_output(owner, sequence, hash, false)? }
            else { Some(store.generation_resolve_output(owner, sequence, hash)?) };
        Ok(match resolution {
            Some(OutputResolution::Committed(receipt)) => Offered::Committed(receipt),
            Some(OutputResolution::Uncommitted) => Offered::Uncommitted { closed: false },
            Some(OutputResolution::Unresolved) => Offered::Unresolved,
            // Stop closed the stream, and its closing text settles it.
            None => Offered::Uncommitted { closed: true },
        })
    }

    fn unsaved_reply(&self) -> Option<(ClosingOutput, Choices)> {
        let reply = self.reply.as_ref()?;
        let (CheckpointRows::Reply { role, variants } | CheckpointRows::FinalChoices { role, variants, .. }) = &reply.rows else { return None };
        Some((ClosingOutput { text: self.checkpoint.text.as_str().into(), info: reply.info.clone(),
            prepared_inlays: Some(self.inlays.as_slice().into()) }, (*role, variants.clone())))
    }
}

type Choices = (ir::chat::MessageRole, Vec<String>);

// A reply left over from scripts whose write a receive refused, with the failure that ended them unless Stop did. The
// response worker fills it, because Stop drops the offer that waits for the worker.
type RefusedReply = Mutex<Option<(OfferWrite, Option<FailureDescriptor>)>>;

struct PendingOffer { offer: Arc<OfferWrite>, failure: Option<FailureDescriptor>, handle: JoinHandle<StoreResult<Offered>> }

enum OfferState {
    Idle,
    Pending(PendingOffer),
    Committed { sequence: u64, output_hash: String, receipt: OutputReceipt, failure: Option<FailureDescriptor> },
    Uncommitted,
    Unresolved { offer: Arc<OfferWrite>, failure: Option<FailureDescriptor> },
}

fn offered(store: &mut PersistentStore, owner: &Owner, sequence: u64, output_hash: &str, written: &StoreResult<Status>) -> StoreResult<Offered> {
    // Nothing refused the output itself, so its owner keeps it for another write.
    if matches!(written, Err(StoreError::CommitBusy)) { return Ok(Offered::Unresolved); }
    let closed = matches!(written, Err(error) if is_code(error, "execution-closed"));
    Ok(match store.generation_resolve_output(owner, sequence, output_hash)? {
        OutputResolution::Committed(receipt) => Offered::Committed(receipt),
        OutputResolution::Uncommitted => Offered::Uncommitted { closed },
        OutputResolution::Unresolved => Offered::Unresolved,
    })
}

// One segment admits the checkpoint and resolves its exact receipt; the store gate is its linearization point.
// A `late` buffered reply had arrived before a Stop that came while its write was held up, so Stop does not drop it.
#[allow(clippy::too_many_arguments)]
fn offer_segment(store: &mut PersistentStore, owner: &Owner, checkpoint: &Checkpoint, output_hash: &str,
    effects: &PreparedVariablePlan, info: &OutputInfo, streaming: bool, rows: CheckpointRows, inlays: &[String], late: bool) -> StoreResult<Offered> {
    if !streaming {
        let written = store.generation_output_commit_with_inlays(owner, checkpoint, effects, info, rows, inlays, late);
        return offered(store, owner, checkpoint.sequence, output_hash, &written);
    }
    Ok(match store.generation_offer_stream_output(owner, checkpoint, output_hash, effects, info, rows, inlays)? {
        Some(OutputResolution::Committed(receipt)) => Offered::Committed(receipt),
        Some(OutputResolution::Uncommitted) => Offered::Uncommitted { closed: false },
        Some(OutputResolution::Unresolved) => Offered::Unresolved,
        None => Offered::Uncommitted { closed: true },
    })
}

// The first choice must be durable before the next host call. Resolve a lost acknowledgement by
// its exact receipt without replaying the write. Neither outcome decides terminal delivery. `refused` tells that a
// receive kept the write out, so nothing landed.
#[allow(clippy::too_many_arguments)]
fn offer_first_choice(access: &dyn OwnerStore, receive: &ReceiveWait, owner: &Owner, cancel: &Cancellation, text: &str, effects: &PreparedVariablePlan,
    info: &OutputInfo, streaming: bool, rows: CheckpointRows, inlays: &[String], refused: &Cell<bool>) -> Result<OutputReceipt, Refusal> {
    let checkpoint = Checkpoint { sequence: 1, text: text.to_owned() };
    let hash = rows.hash(text);
    let offered = receive.run(access, |store, late| {
        if cancel.is_cancelled() && !late { return Ok(Offered::Uncommitted { closed: true }); }
        offer_segment(store, owner, &checkpoint, &hash, effects, info, streaming, rows, inlays, late)
    });
    match offered {
        Ok(Offered::Committed(receipt)) => Ok(receipt),
        Ok(Offered::Uncommitted { closed: true }) => Err(Refusal::Cancelled),
        Ok(Offered::Uncommitted { closed: false }) => Err(Refusal::Failed(descriptor("consumer", None, Some("offer")))),
        Ok(Offered::Unresolved) | Err(_) => match run_segment(access, |store| {
            if streaming { store.generation_resolve_stream_output(owner, checkpoint.sequence, &hash, true) }
            else { store.generation_resolve_output(owner, checkpoint.sequence, &hash).map(Some) }
        }) {
            Ok(Some(OutputResolution::Committed(receipt))) => Ok(receipt),
            Ok(None) => Err(Refusal::Cancelled),
            resolved => {
                refused.set(matches!((&offered, resolved), (Ok(Offered::Unresolved), Ok(Some(OutputResolution::Uncommitted)))));
                if refused.get() && cancel.is_cancelled() { return Err(Refusal::Cancelled); }
                Err(Refusal::Failed(descriptor("consumer", Some("delivery-unknown"), Some("offer"))))
            }
        },
    }
}

// The response worker is the only writer. A dropped offer still needs its latest durable choice.
type FirstChoice = Mutex<Option<OutputReceipt>>;

fn first_receipt(first: &FirstChoice) -> Option<OutputReceipt> {
    first.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

// A refresh can commit effects or variants without changing the text or the sequence.
// The previous receipt cannot prove this write, even after a lost acknowledgement.
fn record_first(first: &FirstChoice, receipt: OutputReceipt) -> Result<(), Refusal> {
    let mut saved = first.lock().unwrap_or_else(PoisonError::into_inner);
    if receipt.source_sequence != 1 || saved.as_ref().is_some_and(|prior| prior.request_id == receipt.request_id) {
        return Err(Refusal::Failed(descriptor("store", Some("output-evidence-unavailable"), Some("output"))));
    }
    *saved = Some(receipt);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn commit_listener(access: &dyn OwnerStore, receive: &ReceiveWait, owner: &Owner, cancel: &Cancellation, first: &FirstChoice,
    effects: &PreparedVariablePlan, text: Option<&str>, records: &[(String, serde_json::Value)], inlays: &[String],
    refused: &Cell<bool>) -> Result<(), Refusal> {
    let previous = first_receipt(first);
    let evidence = || Refusal::Failed(descriptor("store", Some("output-evidence-unavailable"), Some("output")));
    if previous.is_some() != text.is_some() { return Err(evidence()); }
    let choice = previous.as_ref().zip(text);
    let result = receive.run(access, |store, late| {
        let written = if cancel.is_cancelled() { Ok(ListenerCommit::Closed) }
            else { store.generation_commit_listener(owner, effects, choice, records, inlays) };
        // Stop drops the script's write that a receive held up, not the reply.
        refused.set(late && matches!(written, Ok(ListenerCommit::Closed)) || matches!(written, Err(StoreError::CommitBusy)));
        written
    });
    match (result, choice) {
        (Ok(ListenerCommit::Closed), _) => Err(Refusal::Cancelled),
        (Ok(ListenerCommit::Applied(None)), None) => Ok(()),
        (Ok(ListenerCommit::Applied(Some(receipt))), Some((_, text)))
            if receipt.output_hash == risunest_sync_wire::hash(text.as_bytes()) => record_first(first, receipt),
        (Ok(_), _) => Err(evidence()),
        (Err(_), _) => {
            // A variable-only refresh can advance the receipt without changing the text.
            // Recover it for terminal reporting only. Never replay the batch or run another hook.
            if let Some((_, text)) = choice {
                let hash = risunest_sync_wire::hash(text.as_bytes());
                if let Ok(OutputResolution::Committed(receipt)) = run_segment(access, |store| store.generation_resolve_output(owner, 1, &hash)) {
                    let _ = record_first(first, receipt);
                }
            }
            Err(Refusal::Failed(descriptor("store", Some("listener-commit"), Some("output"))))
        }
    }
}

enum RejectedReply { Banned, Blank }

// The store segment handle lives here, not in the offer future, so a dropped offer is still joined.
struct CheckpointSink {
    access: Arc<dyn OwnerStore>,
    receive: Arc<ReceiveWait>,
    owner: Owner,
    lifecycle_id: String,
    budget: Budget,
    cancel: Cancellation,
    response: Option<Arc<owner_response::Response>>,
    igp: Option<(Arc<owner_response::Response>, Vec<String>)>,
    stream: Option<StreamingOutput>,
    continued_message_id: Option<String>,
    max_output_bytes: usize,
    state: OfferState,
    // The first choice can survive cancellation of the response worker. It cannot complete the send.
    first_choice: Arc<FirstChoice>,
    refused_reply: Arc<RefusedReply>,
    live: Arc<()>,
    worker_done: Option<tokio::sync::oneshot::Receiver<()>>,
    pending_count: Option<Box<super::output_count::OutputCount>>,
    follow_up: Option<FollowUp>,
    resend_chat: bool,
    refusal: Option<Diagnostic>,
    after_request: bool,
    banned: Arc<BannedScripts>,
    rejected: Option<RejectedReply>,
    fallback_blank: bool,
    base_label: Option<String>,
    accepted: bool,
    host_port: Option<Arc<HostPort>>,
    transport: TransportLimits,
    // The row's generation metadata; stage 3 runs from the dispatch claim to each offer.
    info: OutputInfo,
    dispatched: Instant,
    emotions: Vec<String>,
    emotion_view: Option<Box<super::emotion::Pending>>,
    // The plugin message of a committed fallback row's failure.
    failure_message: Option<Vec<u16>>,
    // Tool records travel with the first durable listener edits or the output row.
    tool_calls: Option<Arc<ToolCallRecords>>,
    images: Option<Arc<super::gemini_images::Writer>>,
    prepared_inlays: Option<Arc<[String]>>,
}

struct StreamingOutput {
    latest: Arc<LiveOutput>,
    preview: Option<StreamPreview>,
    preview_graph: Weak<PreparedVariablePlan>,
    terminal_repeat: bool,
    lua_edit_output: bool,
    // When the next snapshot is processed while a display read waits for it.
    ready_at: tokio::time::Instant,
    // When it is processed without one. A send with `editoutput` handlers processes partial text only on demand.
    idle_at: Option<tokio::time::Instant>,
}

impl StreamingOutput {
    // Each published write has its own plan. Reapplying it on every delta would undo later plugin edits.
    fn graph_update(&mut self, records: Option<&ToolCallRecords>) -> Option<Arc<PreparedVariablePlan>> {
        let graph = records?.graph()?;
        let current = Arc::downgrade(&graph);
        if self.preview.is_some() && self.preview_graph.ptr_eq(&current) { return None; }
        self.preview_graph = current;
        Some(graph)
    }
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
            let Some((sequence, output, variables)) = latest.checkpoint_snapshot() else { return Ok(None); };
            store.generation_save_stream_partial(&owner, &lifecycle_id, sequence, &output, variables.as_deref())?;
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

pub(super) fn delivered_text(scope: &str, ticket: &Ticket, stream: &Arc<LiveOutput>, sequence: u64) -> Option<Arc<str>> {
    let registry = registry();
    let entry = registry.entries.iter().find(|entry| entry.scope == scope && &entry.owner.ticket == ticket)?;
    if !Arc::ptr_eq(entry.stream.as_ref()?, stream) { return None; }
    let text = stream.delivered(sequence)?;
    // A user Stop keeps the final frame visible, but can remain the first reason after authority is lost.
    if entry.live.strong_count() == 0 || entry.hard_cancel.is_cancelled() || entry.reason.is_some_and(|reason| reason != CancelReason::User) { return None; }
    Some(text)
}

pub(super) fn stream_output(scope: &str, ticket: &Ticket) -> Option<Arc<LiveOutput>> {
    let registry = registry();
    let entry = registry.entries.iter().find(|entry| entry.scope == scope && &entry.owner.ticket == ticket)?;
    // Keep rejected targets off the page. An accepted batch also needs its initial row and timestamp.
    if entry.stream_pending { None } else { entry.stream.clone() }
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
    fn accept_reply(&self, publish_stream: bool) {
        let mut registry = registry();
        let Some(entry) = registry.entries.iter_mut().find(|entry| entry.lifecycle_id == self.lifecycle_id
            && entry.owner.ticket == self.owner.ticket) else { return };
        entry.watch_bans = false;
        if publish_stream && entry.stream_pending && self.stream.as_ref().is_some_and(|stream|
            entry.stream.as_ref().is_some_and(|output| Arc::ptr_eq(output, &stream.latest))) {
            entry.stream_pending = false;
            drop(registry);
            super::commands::changed();
        }
    }

    fn offered(&self, outcome: &transport::Outcome) -> bool {
        self.accepted || self.response.is_none() || self.refusal.is_some() || !matches!(self.state, OfferState::Idle)
            || outcome.last_accepted.is_some() || outcome.in_flight.is_some()
            || matches!(outcome.settlement, Settlement::Failed(Failure::DeliveryUnknown))
    }

    fn reject_reply(&mut self, value: &ir::Value, replacement: &AfterRequest) -> Result<Option<RejectedReply>, Refusal> {
        let coerced;
        // The ban regexp coerces non-string values. Only a successful text reply can be blank.
        let (text, valid) = match replacement {
            AfterRequest::Replace(text) => (text, true),
            AfterRequest::Fallback(text) => (text, false),
            AfterRequest::Unchanged => match value {
                ir::Value::Text(text) => (text, true),
                _ if self.banned.is_empty() => return Ok(None),
                _ => {
                    coerced = value.to_text(&self.budget).map_err(|error| owner_response::stage_error(error.into()))?;
                    (&coerced, false)
                }
            },
        };
        if self.banned.matches(text, &self.budget).map_err(owner_response::stage_error)? {
            // A published image remains in the Gallery even when this reply is rejected.
            if self.published_image() {
                return Err(Refusal::Failed(descriptor("inlay", Some("banned-after-image"), Some("offer"))));
            }
            return Ok(Some(RejectedReply::Banned));
        }
        if valid && (self.fallback_blank || self.base_label.is_some()) {
            self.budget.work(text.len_units()).map_err(|error| owner_response::stage_error(error.into()))?;
            if text.units().all(ir::text::is_whitespace) {
                if self.fallback_blank {
                    if !self.published_image() && !self.tool_calls.as_ref().is_some_and(|calls| calls.tools_ran()) {
                        return Ok(Some(RejectedReply::Blank));
                    }
                } else if let Some(label) = self.base_label.take() {
                    // A trailing blank returns the original response without the explicit target's label.
                    self.info.model = label;
                }
            }
        }
        Ok(None)
    }

    fn published_image(&self) -> bool {
        self.images.as_ref().is_some_and(|writer| !writer.ids.lock().unwrap_or_else(PoisonError::into_inner).is_empty())
    }

    // The regex and CBS passes can recurse independently of the async transport stack.
    async fn response_worker<T: Send + 'static>(&mut self, work: impl FnOnce() -> Result<T, Refusal> + Send + 'static)
        -> Result<T, Refusal> {
        let fault = || Refusal::Failed(descriptor("stage", Some("response-worker"), Some("output")));
        let (sender, result) = tokio::sync::oneshot::channel();
        // Even a single buffered reply can checkpoint Lua edits before another listener.
        let (done, wait) = tokio::sync::oneshot::channel::<()>();
        self.worker_done = Some(wait);
        let worker_guard = (self.live.clone(), done);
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
        let mut graph = stream.graph_update(self.tool_calls.as_deref());
        let preview = stream.preview.take();
        let lua_edit_output = stream.lua_edit_output;
        let previous = if lua_edit_output || self.response.as_ref().is_some_and(|response| response.has_edit_output()) {
            stream.latest.newest()
        } else { None };
        let (cancel, limits, maximum) = (self.cancel.clone(), *self.budget.limits(), self.max_output_bytes);
        let setup = preview.is_none().then(|| {
            let response = self.response.as_ref().expect("stream owner retains its response context").clone();
            (response, self.access.clone(), self.owner.clone(), self.host_port.clone(), self.tool_calls.clone())
        });
        let processed = self.response_worker(move || {
            let preview = match setup {
                Some((response, access, owner, port, records)) => {
                    let followed = response.followed_preset();
                    let (mut current, time) = response_context(run_segment(&*access, move |store|
                        store.generation_live_response_snapshot(&owner, followed.as_deref())))?;
                    if let Some((graph, records)) = graph.take().zip(records) {
                        if !records.retired_graph(&graph) { tools::GraphMem::overlay(&graph, &mut current); }
                    }
                    match response.preview(current, time, limits, &cancel, port, lua_edit_output)? {
                        Previewed::Ready(preview) => Some(preview),
                        Previewed::Withheld(prefix) => return owner_response::withheld_text(prefix, &snapshot.value, limits, &cancel, maximum).map(Err),
                    }
                }
                None => preview,
            };
            let mut preview = preview.expect("a stream observes through a ready preview");
            let result = preview.process(&snapshot.value, maximum, previous.as_deref(), graph.as_deref());
            Ok(Ok((preview, result)))
        }).await?;
        let pass = match processed {
            Ok((preview, Ok((text, names)))) => Ok((preview, text, names)),
            Ok((mut preview, Err(error))) => {
                self.failure_message = preview.take_message();
                return Err(error);
            }
            Err(withheld) => Err(withheld),
        };
        if self.cancel.is_cancelled() { return Err(Refusal::Cancelled); }
        let stream = self.stream.as_mut().expect("stream remained live during its preview");
        match pass {
            Ok((preview, text, names)) => {
                let inlays = self.host_port.as_deref().map(HostPort::take_prepared_inlays).unwrap_or_default();
                if !stream.latest.publish_pass(text, names, &inlays) { return Err(Refusal::Cancelled); }
                stream.preview = Some(preview);
            }
            Err(withheld) => if !stream.latest.withhold(withheld) { return Err(Refusal::Cancelled); }
        }
        let cost = start.elapsed().saturating_mul(2);
        stream.ready_at = start + STREAM_DISPLAY_INTERVAL.max(cost);
        stream.idle_at = stream.idle_at.map(|_| start + STREAM_IDLE_INTERVAL.max(cost));
        Ok(())
    }

    async fn resolve_pending(&mut self) -> OfferResult {
        let OfferState::Pending(pending) = &mut self.state else { return OfferResult::Unknown };
        let joined = joined_ref(&mut pending.handle).await;
        let OfferState::Pending(PendingOffer { offer, failure, .. }) = std::mem::replace(&mut self.state, OfferState::Idle) else {
            return OfferResult::Unknown;
        };
        match joined {
            Ok(Offered::Committed(receipt)) => {
                self.state = OfferState::Committed { sequence: offer.checkpoint.sequence, output_hash: offer.output_hash.clone(), receipt, failure };
                OfferResult::Accepted
            }
            Ok(Offered::Uncommitted { closed }) => {
                self.uncommitted(failure);
                OfferResult::Rejected(if closed { ConsumerStop::Cancelled } else { ConsumerStop::Failed })
            }
            Ok(Offered::Unresolved) | Err(_) => {
                self.state = OfferState::Unresolved { offer, failure };
                OfferResult::Unknown
            }
        }
    }

    // Stop can drop a transport offer. Count the reply only after the store has proved its commit.
    async fn run_output_count(&mut self) {
        let OfferState::Committed { failure, .. } = &mut self.state else { return };
        if failure.is_some() { return; }
        let Some(count) = self.pending_count.take() else { return };
        let result = tokio::select! { biased;
            _ = self.cancel.cancelled() => return,
            result = super::output_count::send(*count, self.transport, &self.cancel) => result,
        };
        if self.cancel.is_cancelled() { return; }
        match result {
            Ok(follow_up) => self.follow_up = follow_up,
            Err(error) => *failure = Some(error),
        }
    }

    // Run outside the transport offer: the primary must have its durable receipt and no pending retry.
    async fn run_igp(&mut self) -> Result<(), Refusal> {
        if self.follow_up.is_some() || self.cancel.is_cancelled() { return Ok(()); }
        let Some((response, inlays)) = self.igp.take() else { return Ok(()) };
        let OfferState::Committed { receipt, output_hash, failure: None, .. } = &self.state else { return Ok(()) };
        let receipt = receipt.clone();
        let sequence = receipt.source_sequence.checked_add(1)
            .ok_or_else(|| Refusal::Failed(descriptor("limit", Some("checkpoint-sequence"), Some("igp"))))?;
        // The initiating page speaks and runs chatOutput before IGP, outside any storage segment.
        if let Some(port) = self.host_port.as_ref().filter(|_| response.answers_page_calls()) {
            let continued = self.stream.as_ref().and(self.continued_message_id.as_deref());
            let call = response.igp_primary_call(continued, output_hash, &self.budget)?;
            match port.call(call, &self.cancel, &self.budget).await {
                HostAnswer::Unchanged => {}
                HostAnswer::Cancelled => return Ok(()),
                HostAnswer::Lost => return Err(Refusal::Failed(descriptor("interrupted", Some("renderer"), Some("igp")))),
                _ => return Err(Refusal::Failed(descriptor("plugin", Some("primary-output"), Some("igp")))),
            }
        }
        let (access, owner, budget) = (self.access.clone(), self.owner.clone(), self.budget.clone());
        let prepared = self.response_worker(move || {
            let followed = response.followed_preset();
            let (mut current, _) = response_context(run_segment(&*access, |store|
                store.generation_live_response_snapshot(&owner, followed.as_deref())))?;
            response.refresh_host(&mut current);
            if response.history_withheld(&current) {
                return Err(Refusal::Failed(descriptor("unsupported-output", Some("memory"), Some("igp"))));
            }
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
        let offer = Arc::new(OfferWrite { checkpoint, output_hash, inlays, streaming: self.stream.is_some(), reply: None });
        let (owner, write, cancel) = (self.owner.clone(), offer.clone(), self.cancel.clone());
        let handle = self.receive.segment(&self.access, move |store, late| {
            if cancel.is_cancelled() { return Ok(Offered::Uncommitted { closed: true }); }
            write.run(store, &owner, late)
        });
        let original = std::mem::replace(&mut self.state, OfferState::Pending(PendingOffer { offer, failure: None, handle }));
        self.join().await;
        if matches!(self.state, OfferState::Uncommitted) {
            self.state = original;
            if !self.cancel.is_cancelled() {
                return Err(Refusal::Failed(descriptor("store", Some("igp-append"), Some("igp"))));
            }
        }
        Ok(())
    }

    // Joins a segment left by a dropped offer, then settles an unknown outcome once by exact resolution. An output
    // that did not land is written again.
    async fn join(&mut self) {
        if let Some(done) = self.worker_done.take() {
            let _ = done.await;
        }
        if matches!(self.state, OfferState::Pending(_)) { self.resolve_pending().await; }
        let refused = self.refused_reply.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let (OfferState::Idle, Some((offer, failure))) = (&self.state, refused) {
            self.state = OfferState::Unresolved { offer: Arc::new(offer), failure };
        }
        let OfferState::Unresolved { offer, .. } = &self.state else { return };
        let (owner, offer) = (self.owner.clone(), offer.clone());
        let resolved = joined(self.receive.segment(&self.access, move |store, _| offer.resolve(store, &owner))).await;
        let OfferState::Unresolved { offer, failure } = std::mem::replace(&mut self.state, OfferState::Idle) else { return };
        self.state = match resolved {
            Ok(Offered::Committed(receipt)) => OfferState::Committed {
                sequence: offer.checkpoint.sequence, output_hash: offer.output_hash.clone(), receipt, failure },
            Ok(Offered::Uncommitted { .. }) => return self.uncommitted(failure),
            Ok(Offered::Unresolved) | Err(_) => OfferState::Unresolved { offer, failure },
        };
    }

    // A reply that failed its scripts and could not be stored either ends with the first reason.
    fn uncommitted(&mut self, failure: Option<FailureDescriptor>) {
        self.state = OfferState::Uncommitted;
        if let Some(failure) = failure {
            let message = self.failure_message.take();
            self.refusal.get_or_insert(Diagnostic { failure, message, prefix: None });
        }
    }
}

async fn joined_ref<T>(handle: &mut JoinHandle<StoreResult<T>>) -> StoreResult<T> {
    handle.await.unwrap_or_else(|_| Err(invalid("segment-failed")))
}

#[async_trait]
impl OutputSink for CheckpointSink {
    fn stream_opened(&mut self) {
        self.accepted = true;
        self.accept_reply(true);
    }

    async fn batch_created(&mut self) -> Result<(), ConsumerStop> {
        self.accepted = true;
        self.accept_reply(false);
        let stream = self.stream.as_ref().ok_or(ConsumerStop::Failed)?;
        // Continue already has a row. A Stop before the batch result must leave it untouched.
        if self.continued_message_id.is_some() { return Ok(()); }
        let (latest, id) = (stream.latest.clone(), self.lifecycle_id.clone());
        let (owner, info) = (self.owner.clone(), self.info.clone());
        // The empty row exists before the first poll. Do not run output scripts until the stream supplies a snapshot.
        match joined(segment(&self.access, move |store| {
            let saved = store.generation_begin_batch_stream(&owner, &id, &info)?;
            Ok(saved && latest.publish(String::new()))
        })).await {
            Ok(true) => { self.stream_opened(); Ok(()) }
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
        if !snapshot.buffered && !self.accepted { self.stream_opened(); }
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
            let port = self.host_port.as_deref().map(HostPort::main_request);
            match replace_after_request(escaped.as_ref().unwrap_or(&snapshot.value), port.as_ref(), &self.cancel, &self.budget).await {
                Ok(replacement) => replacement,
                Err(ReplacerFailure::Cancelled) => return OfferResult::Rejected(ConsumerStop::Cancelled),
                Err(ReplacerFailure::Failed { detail, message }) => {
                    self.refusal = Some(replacer_diagnostic("replacer-after", detail, message));
                    return OfferResult::Rejected(ConsumerStop::Failed);
                }
            }
        } else { AfterRequest::Unchanged };
        if snapshot.buffered && multiline_role.is_none() {
            match self.reject_reply(escaped.as_ref().unwrap_or(&snapshot.value), &replacement) {
                Ok(Some(reason)) => {
                    // Reject before output scripts, page calls or a durable offer consume this response.
                    self.response = Some(response);
                    self.rejected = Some(reason);
                    return OfferResult::Rejected(ConsumerStop::Failed);
                }
                Ok(None) => {}
                Err(error) => return self.refuse(error),
            }
        }
        if snapshot.buffered { self.accept_reply(false); }
        let igp = response.clone();
        let sequence = snapshot.sequence;
        let (budget, cancel, maximum) = (self.budget.clone(), self.cancel.clone(), self.max_output_bytes);
        let stream_context = self.stream.as_mut().map(|stream| {
            // The transport also observes snapshots withheld for an unavailable listener tokenizer.
            stream.terminal_repeat = snapshot.terminal_repeat && stream.preview.is_some();
            let graph = stream.graph_update(self.tool_calls.as_deref());
            let replay = stream.preview.take().filter(|_| stream.terminal_repeat).and_then(|preview| preview.into_replay(graph.as_deref()));
            (stream.latest.clone(), stream.latest.newest(), replay, stream.terminal_repeat)
        });
        let (access, receive, owner, port) = (self.access.clone(), self.receive.clone(), self.owner.clone(), self.host_port.clone());
        let streaming = stream_context.is_some();
        let role = multiline_role.unwrap_or(ir::chat::MessageRole::Char);
        let (first, mut info) = (self.first_choice.clone(), self.info.clone());
        let (refused_reply, dispatched) = (self.refused_reply.clone(), self.dispatched);
        let tool_calls = self.tool_calls.clone();
        // Gallery deletion can race listener edits, the first visible choice or the final write after a wait.
        let mut inlays = self.images.take().map(|writer| writer.take_ids()).unwrap_or_default();
        let prepared = self.stream.as_ref().and_then(|stream| stream.latest.prepared_inlays()).or(self.prepared_inlays.take());
        if let Some(ids) = prepared { inlays.extend_from_slice(&ids); }
        let storage = self.response_worker(move || {
            // Inline image replies add IDs between checkpoints on this worker.
            let inlays = std::cell::RefCell::new(inlays);
            let followed = response.followed_preset();
            let (mut current, time) = response_context(run_segment(&*access, |store|
                store.generation_live_response_snapshot(&owner, followed.as_deref())))?;
            let (records, graph) = tool_calls.as_ref().map(|records| records.effects()).unwrap_or_default();
            info.tool_calls = records;
            if let Some(graph) = &graph { tools::GraphMem::overlay(graph, &mut current); }
            // A held listener may replace the graph between the snapshot and the first write.
            let pending = std::cell::Cell::new(graph);
            let take_graph = || pending.take().filter(|graph| tool_calls.as_ref().is_some_and(|calls| !calls.retired_graph(graph)));
            let (refused, progress) = (Cell::new(false), std::cell::RefCell::new(None));
            // A write that a receive refused leaves the graph to the reply.
            let with_graph = |effects: &PreparedVariablePlan, write: &dyn Fn(&PreparedVariablePlan) -> Result<(), Refusal>| {
                let Some(graph) = take_graph() else { return write(effects) };
                let mut plan = effects.clone();
                tools::GraphMem::prepend(&graph, &mut plan);
                let written = write(&plan);
                if refused.get() { pending.set(Some(graph)); }
                written
            };
            let listener = |effects: &PreparedVariablePlan, text: Option<&str>| with_graph(effects, &|plan|
                commit_listener(&*access, &receive, &owner, &cancel, &first, plan, text, &info.tool_calls, &inlays.borrow(), &refused));
            let checkpoint = |text: &str, effects: &PreparedVariablePlan, variants: Vec<String>| with_graph(effects, &|plan| {
                let rows = CheckpointRows::FirstChoice { first: first_receipt(&first), role, variants: variants.clone() };
                let receipt = offer_first_choice(&*access, &receive, &owner, &cancel, text, plan, &info, streaming, rows, &inlays.borrow(), &refused)?;
                record_first(&first, receipt)
            });
            let mut shown = None;
            let mut storage = if let Some((latest, previous, replay, terminal_repeat)) = stream_context {
                response.apply_stream(current, time, &snapshot.value, previous.as_deref(), &budget, maximum,
                    &cancel, port.as_deref(), &inlays, &mut shown, replay, listener, checkpoint, &latest, terminal_repeat)
            } else if let Some(role) = multiline_role {
                response.apply_multiline(current, time, role, &snapshot.value, &budget, &cancel, maximum,
                    port.as_deref(), &inlays, &progress, listener, checkpoint)
            } else {
                match replacement {
                    AfterRequest::Unchanged => response.apply(current, time, escaped.as_ref().unwrap_or(&snapshot.value), &budget, &cancel,
                        maximum, port.as_deref(), &inlays, &progress, listener, checkpoint),
                    AfterRequest::Replace(text) => response.apply(current, time, &ir::Value::Text(text), &budget, &cancel,
                        maximum, port.as_deref(), &inlays, &progress, listener, checkpoint),
                    AfterRequest::Fallback(text) => response.apply_after_request_fallback(current, text, &budget, &cancel, maximum),
                }
            };
            if let Some(ReplyProgress { text, variants }) = progress.take().filter(|_| refused.get()) {
                match &mut storage {
                    // The receive outlived the wait. The reply is offered as far as its scripts got.
                    Ok(storage) => (storage.text, storage.variants) = (Some(text), variants),
                    // Otherwise a stored first choice may already be all of it.
                    Err(error) => {
                        let first = first_receipt(&first);
                        if !variants.is_empty() || first.as_ref().is_none_or(|first| first.output_hash != risunest_sync_wire::hash(text.as_bytes())) {
                            let mut effects = PreparedVariablePlan::default();
                            if let Some(graph) = take_graph() { tools::GraphMem::prepend(&graph, &mut effects); }
                            let info = OutputInfo { stage3: u64::try_from(dispatched.elapsed().as_millis()).unwrap_or(u64::MAX), ..info.clone() };
                            let offer = OfferWrite::reply(sequence, first, role, Some(text), variants, effects, info, inlays.borrow().clone(), false);
                            let failure = if let Refusal::Failed(failure) = error { Some(failure.clone()) } else { None };
                            *refused_reply.lock().unwrap_or_else(PoisonError::into_inner) = Some((offer, failure));
                        }
                    }
                }
            }
            if let (Ok(storage), Some(graph)) = (&mut storage, take_graph()) {
                tools::GraphMem::prepend(&graph, &mut storage.effects);
            }
            Ok((storage, shown, info, inlays.into_inner()))
        }).await;
        let (storage, info, inlays) = match storage {
            Ok((Ok(storage), _, info, inlays)) => (storage, info, inlays),
            Ok((Err(error), shown, _, _)) => {
                self.failure_message = shown;
                return self.refuse(error);
            }
            Err(error) => return self.refuse(error),
        };
        if storage.igp { self.igp = Some((igp, inlays.clone())); }
        self.resend_chat = storage.resend_chat;
        self.emotions = storage.emotions;
        self.emotion_view = storage.emotion_view;
        self.failure_message = storage.message;
        if streaming && self.cancel.is_cancelled() {
            return OfferResult::Rejected(ConsumerStop::Cancelled);
        }
        self.pending_count = storage.count.map(Box::new);
        #[cfg(all(test, target_os = "windows"))]
        crate::ollama_ui_verification::adapters::observe(crate::ollama_ui_verification::controller::Kind::StoragePolicyApplied);
        // A fallback-error row never reaches TS completion timing updates.
        let info = OutputInfo { stage3: if storage.failure.is_none() { u64::try_from(self.dispatched.elapsed().as_millis()).unwrap_or(u64::MAX) } else { 0 },
            stage4_started: storage.failure.is_none().then(Instant::now), ..info };
        let offer = Arc::new(OfferWrite::reply(sequence, first_receipt(&self.first_choice), role, storage.text, storage.variants,
            storage.effects, info, inlays, streaming));
        let (owner, write) = (self.owner.clone(), offer.clone());
        #[cfg(not(all(test, target_os = "windows")))]
        let handle = self.receive.segment(&self.access, move |store, late| write.run(store, &owner, late));
        #[cfg(all(test, target_os = "windows"))]
        let handle = {
            use crate::ollama_ui_verification::{adapters, controller::{Kind, ResultKind}};
            let observation = adapters::current();
            let access = adapters::output_store(Arc::clone(&self.access), observation.as_ref());
            self.receive.segment(&access, move |store, late| {
                let result = write.run(store, &owner, late);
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
        self.state = OfferState::Pending(PendingOffer { offer, failure: storage.failure, handle });
        self.resolve_pending().await
    }
}

// The persisted caller reason names a cancellation over the provisional one.
fn settle(store: &mut PersistentStore, owner: &Owner, decision: TerminalDecision, records: Option<&ToolCallRecords>) -> StoreResult<Status> {
    let decision = match decision {
        TerminalDecision::Cancelled { reason } => TerminalDecision::Cancelled {
            reason: store.generation_execution(&owner.ticket)?.and_then(|execution| execution.cancel).unwrap_or(reason) },
        decision => decision,
    };
    match records {
        Some(records) => {
            let (calls, graph) = records.effects();
            store.generation_settle_tool_effects(owner, decision, &calls, graph.as_deref())
        }
        None => store.generation_settle_owned(owner, decision),
    }
}

async fn settle_now(access: &Arc<dyn OwnerStore>, owner: &Owner, lifecycle: Lifecycle, decision: TerminalDecision) -> StoreResult<Status> {
    let (owner, retained) = (owner.clone(), decision.clone());
    let records = lifecycle.retained_tool_calls();
    let result = joined(segment(access, move |store| settle(store, &owner, decision, records.as_deref()))).await;
    match &result {
        Ok(_) => lifecycle.release(),
        Err(_) => lifecycle.defer(Pending::Decision(retained)),
    }
    result
}

impl StreamClosing {
    fn settle(&self, store: &mut PersistentStore, owner: &Owner, decision: TerminalDecision, records: Option<&ToolCallRecords>)
        -> StoreResult<Status> {
        // A proved output already includes the graph and any later script edits.
        if let Some(graph) = records.and(self.variables.as_deref()) {
            store.generation_settle_stream_tool_effects(owner, decision, self.output.as_ref(), self.records(), Some(graph))
        } else if self.records().is_empty() {
            store.generation_settle_stream_owned(owner, decision, self.output.as_ref())
        } else {
            store.generation_settle_stream_owned_with_tools(owner, decision, self.output.as_ref(), self.records())
        }
    }
}

// The registry holds an unwritten reply for this process only. One that quits first recovers the saved text.
async fn save_reply(access: &Arc<dyn OwnerStore>, owner: &Owner, lifecycle_id: &str, output: ClosingOutput,
    variables: Option<Arc<PreparedVariablePlan>>, choices: Option<Choices>) {
    let (owner, id) = (owner.clone(), lifecycle_id.to_owned());
    let _ = joined(segment(access, move |store| store.generation_save_reply(&owner, &id, &output, variables.as_deref(),
        choices.as_ref().map(|(role, variants)| (*role, variants.as_slice()))))).await;
}

// The periodic save can be behind the last received text.
async fn save_closing(access: &Arc<dyn OwnerStore>, owner: &Owner, lifecycle_id: &str, closing: &StreamClosing) {
    if let Some(output) = &closing.output { save_reply(access, owner, lifecycle_id, output.clone(), closing.variables.clone(), None).await; }
}

async fn settle_stream_now(access: &Arc<dyn OwnerStore>, owner: &Owner, lifecycle: Lifecycle, decision: TerminalDecision,
    closing: StreamClosing) -> StoreResult<(Status, Option<OutputReceipt>)> {
    let (saved, owner, proposed, candidate) = (owner.clone(), owner.clone(), decision.clone(), closing.clone());
    let records = lifecycle.retained_tool_calls();
    let result = joined(segment(access, move |store| {
        let status = candidate.settle(store, &owner, proposed, records.as_deref())?;
        let output = if status.pending_commit { None }
            else { store.generation_execution(&owner.ticket)?.and_then(|execution| execution.output_receipt) };
        Ok((status, output))
    })).await;
    match &result {
        Ok(_) => lifecycle.release(),
        Err(_) => {
            save_closing(access, &saved, &lifecycle.id, &closing).await;
            lifecycle.defer(Pending::StreamDecision { decision, closing });
        }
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
    fallbacks: Fallbacks,
    response: owner_response::Response,
    retention: Option<super::preparation_owner::PreparationRetention>,
}

impl PreparedData {
    fn preflight(&mut self, limits: &OwnerLimits, cancel: &Cancellation) -> Result<(TransportContext, Budget), FailureDescriptor> {
        let checked = preflight(limits, &self.config, cancel)?;
        for target in &self.fallbacks.remaining {
            preflight(limits, &target.config, cancel)?;
        }
        if self.fallbacks.has_next() {
            self.fallbacks.prompt.bind(&mut self.prepared, &mut self.config, &checked.0.budget, true)
                .map_err(|error| transport_failure(&error).failure)?;
        }
        Ok(checked)
    }
}

// Every access outcome returns the same owned data. A detached task/output destroys data before its lease.
async fn retained_segment<T: Send + 'static>(access: &Arc<dyn OwnerStore>, receive: &Arc<ReceiveWait>, data: PreparedData,
    work: impl FnOnce(&mut PersistentStore, &PreparedData) -> StoreResult<T> + Send + 'static)
    -> (Option<PreparedData>, StoreResult<T>) {
    let (access, receive) = (access.clone(), receive.clone());
    let handle = tokio::task::spawn_blocking(move || {
        let result = receive.run(&*access, |store, _| work(store, &data));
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
}

enum BeforeFailure {
    Replacer(ReplacerFailure),
    Trigger(Refusal),
}

pub(super) enum EditFailure {
    Replacer(ReplacerFailure),
    Trigger(ir::stage::StageError),
}

impl EditFailure {
    pub(super) fn diagnostic(self) -> Diagnostic {
        match self {
            Self::Replacer(error) => error.diagnostic("replacer-before"),
            Self::Trigger(error) => match owner_response::stage_error(error) {
                Refusal::Cancelled => transport_failure(&Failure::Cancelled),
                Refusal::Failed(failure) => request_trigger_diagnostic(failure),
            },
        }
    }
}

fn request_trigger_diagnostic(mut failure: FailureDescriptor) -> Diagnostic {
    failure.stage = Some("request".into());
    Diagnostic { failure, message: None, prefix: None }
}

impl BeforeFailure {
    fn decision(self, lifecycle: &Lifecycle, diagnostic: &mut Option<Diagnostic>) -> TerminalDecision {
        let value = match self {
            Self::Replacer(ReplacerFailure::Cancelled) | Self::Trigger(Refusal::Cancelled) =>
                return TerminalDecision::Cancelled { reason: lifecycle.reason() },
            Self::Replacer(error) => error.diagnostic("replacer-before"),
            Self::Trigger(Refusal::Failed(failure)) => request_trigger_diagnostic(failure),
        };
        let failure = value.failure.clone();
        *diagnostic = Some(value);
        TerminalDecision::Failed { failure }
    }
}

fn replacer_diagnostic(stage: &str, detail: &str, message: Option<Vec<u16>>) -> Diagnostic {
    let failure = descriptor("plugin", Some(detail), Some(stage));
    Diagnostic { failure, message, prefix: None }
}

fn hook_messages(messages: &[PromptMessage], previous: Option<&Text>, budget: &Budget) -> Result<ir::Value, CompatError> {
    if let Some(previous) = previous { return ir::json::parse_json_text(previous, budget); }
    let mut payload = ir::OwnedVec::new(budget)?;
    for message in messages {
        payload.push(message.to_value(budget)?)?;
    }
    Ok(ir::Value::Array(payload))
}

pub(super) async fn ask_replacer(call: HostCall, port: Option<&HostPort>, cancel: &Cancellation, budget: &Budget)
    -> Result<HostAnswer, ReplacerFailure> {
    let reply = match port { Some(port) => port.call(call, cancel, budget).await, None => HostAnswer::Lost };
    budget.check()?;
    Ok(reply)
}

pub(super) fn replacer_result(reply: HostAnswer) -> Result<Option<ir::Value>, ReplacerFailure> {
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

pub(super) fn copy_attempt_messages(messages: &[PromptMessage], budget: &Budget) -> Result<Vec<PromptMessage>, CompatError> {
    // Formatting owns and can mutate its input.
    messages.iter().map(|message| PromptMessage::from_value(message.to_value(budget)?, budget)).collect()
}

// A model owns its original prompt and the exact JSON of the preceding attempt. The caller
// refreshes the selected conversation after the plugin returns and before running the rules.
pub(super) struct RequestEdit<'a> {
    messages: &'a mut Vec<PromptMessage>,
    previous: &'a mut Option<Text>,
    context: &'a TransportContext,
    raw: Option<ir::Value>,
}

pub(super) async fn begin_request_edit<'a>(messages: &'a mut Vec<PromptMessage>, previous: &'a mut Option<Text>,
    port: Option<&HostPort>, context: &'a TransportContext, first: bool, mode: &str, before_request: bool)
    -> Result<RequestEdit<'a>, ReplacerFailure> {
    RequestEdit::new(messages, previous, context, first, before_request)?.replace(port, mode).await
}

impl<'a> RequestEdit<'a> {
    fn new(messages: &'a mut Vec<PromptMessage>, previous: &'a mut Option<Text>, context: &'a TransportContext,
        first: bool, before_request: bool) -> Result<Self, CompatError> {
        let budget = &context.budget;
        if first { unescape_messages(messages, budget)?; }
        let raw = if before_request { Some(hook_messages(messages, previous.as_ref(), budget)?) } else { None };
        Ok(Self { messages, previous, context, raw })
    }

    async fn replace(mut self, port: Option<&HostPort>, mode: &str) -> Result<Self, ReplacerFailure> {
        if let Some(payload) = self.raw.take() {
            self.raw = ask_before_request(payload, port, self.context, mode).await?;
        }
        Ok(self)
    }

    fn take_raw(&mut self) -> Result<ir::Value, CompatError> {
        let raw = match self.raw.take() {
            Some(raw) => raw,
            // An unchanged hook consumed its input. Recover the same array without unescaping it again.
            None => hook_messages(self.messages, self.previous.as_ref(), &self.context.budget)?,
        };
        self.messages.clear();
        *self.previous = None;
        Ok(raw)
    }

    fn without_trigger(self, retry_available: bool) -> Result<Vec<PromptMessage>, ReplacerFailure> {
        let Self { messages, previous, context, raw } = self;
        let budget = &context.budget;
        if let Some(replaced) = raw {
            messages.clear();
            return Ok(finish_hook_attempt(replaced, previous, budget, retry_available)?);
        }
        if let Some(previous) = previous {
            return Ok(read_replacer_messages(ir::json::parse_json_text(previous, budget)?, budget)?);
        }
        Ok(if retry_available { copy_attempt_messages(messages, budget)? } else { std::mem::take(messages) })
    }

    pub(super) async fn finish(mut self, snapshot: Option<Box<PreparationSnapshot>>, retry_available: bool)
        -> Result<(Vec<PromptMessage>, Option<Box<PreparationSnapshot>>), EditFailure> {
        let Some(snapshot) = snapshot else {
            return self.without_trigger(retry_available).map(|prompt| (prompt, None)).map_err(EditFailure::Replacer);
        };
        let input_error = |error: CompatError| EditFailure::Trigger(error.into());
        let raw = self.take_raw().map_err(input_error)?;
        let (snapshot, raw) = super::request_triggers::apply_owned(snapshot, raw, self.context.cancel.clone())
            .await.map_err(EditFailure::Trigger)?;
        let budget = &self.context.budget;
        budget.check().map_err(input_error)?;
        let prompt = finish_hook_attempt(raw, self.previous, budget, retry_available).map_err(input_error)?;
        Ok((prompt, Some(snapshot)))
    }
}

fn finish_hook_attempt(raw: ir::Value, previous: &mut Option<Text>, budget: &Budget, retry_available: bool)
    -> Result<Vec<PromptMessage>, CompatError> {
    // Keep the returned JSON shape for the next callback. The provider reader can normalize optional fields.
    if retry_available { *previous = ir::json::stringify(&raw, budget)?; }
    read_replacer_messages(raw, budget)
}

impl CheckpointSink {
    async fn main_hook_attempt(&mut self, messages: &mut Vec<PromptMessage>, previous: &mut Option<Text>,
        context: &TransportContext, first: bool, retry_available: bool, request_triggers: bool,
        schema: Option<(&mut RequestSchema, &mut serde_json::Value)>)
        -> Result<Vec<PromptMessage>, BeforeFailure> {
        let port = self.host_port.as_deref().map(HostPort::main_request);
        let response = self.response.clone().ok_or(BeforeFailure::Trigger(Refusal::Cancelled))?;
        let budget = &context.budget;
        let input_error = |error: CompatError| BeforeFailure::Trigger(owner_response::stage_error(error.into()));
        let mut edit = RequestEdit::new(messages, previous, context, first, response.has_before_request()).map_err(input_error)?
            .replace(port.as_ref(), "model").await.map_err(BeforeFailure::Replacer)?;

        // Card rules can change during tool listing, a replacer or HTTP. Module selection stays pinned.
        let owner = self.owner.clone();
        let snapshot = joined(segment(&self.access, move |store| {
            let filter: Option<fn(&serde_json::Value) -> bool> = if request_triggers { None } else { Some(super::triggers::has_card_request) };
            store.generation_owned_response_snapshot_with_history(&owner, filter, None)
        })).await;
        let (mut current, _) = response_context(snapshot).map_err(BeforeFailure::Trigger)?;
        budget.check().map_err(input_error)?;
        response.refresh_host(&mut current);
        response.keep_issued_modules(&mut current);
        let refresh = |mut conversation: serde_json::Value| -> Result<(), BeforeFailure> {
            if let Some((schema, previous)) = schema {
                let current = &conversation["scriptstate"];
                schema.refresh_variables(previous, current, budget)
                    .map_err(|error| BeforeFailure::Trigger(owner_response::stage_error(error)))?;
                *previous = conversation.get_mut("scriptstate").map(serde_json::Value::take).unwrap_or_default();
            }
            Ok(())
        };
        // A trigger added to the card may read the history this send never loaded. It starts with the next send.
        if !request_triggers && (!super::triggers::has_card_request(&current.history.character) || response.history_withheld(&current)) {
            refresh(current.history.conversation)?;
            return edit.without_trigger(retry_available).map_err(BeforeFailure::Replacer);
        }

        let mut raw = edit.take_raw().map_err(input_error)?;
        let cancel = self.cancel.clone();
        let current = Box::new(current);
        let (transformed, conversation) = self.response_worker(move || {
            if cancel.is_cancelled() { return Err(Refusal::Cancelled); }
            let budget = Budget::new(super::prepare::PREPARATION_LIMITS, cancel.flag())
                .map_err(|error| owner_response::stage_error(error.into()))?;
            let runtime = super::rng::RunEntropy::new(&response.draws());
            super::request_triggers::apply(&current, &mut raw, runtime, &budget).map_err(owner_response::stage_error)?;
            Ok((raw, current.history.conversation))
        }).await.map_err(BeforeFailure::Trigger)?;
        budget.check().map_err(input_error)?;
        refresh(conversation)?;
        finish_hook_attempt(transformed, edit.previous, budget, retry_available).map_err(input_error)
    }
}

async fn wait_for_retry(cancel: &Cancellation, wait_ms: u32) -> Result<(), Failure> {
    tokio::select! { biased;
        _ = cancel.cancelled() => Err(Failure::Cancelled),
        _ = tokio::time::sleep(Duration::from_millis(u64::from(wait_ms))) => Ok(()),
    }
}

async fn drive(ready: ReadyOllama, access: Arc<dyn OwnerStore>, limits: OwnerLimits) -> OwnerExecution {
    let ReadyOllama { variables, owner, lifecycle, prepared, config, fallbacks, response, after_request, preparation_retention, host_port, edit_output,
        body_intercepters, tools, .. } = ready;
    let mut data = PreparedData { variables, prepared, config, fallbacks, response, retention: preparation_retention };
    let mut execution = OwnerExecution { result: Err(invalid("unsettled")), dispatch_id: None, output: None, diagnostic: None, emotions: Vec::new(),
        stream_emotions: None, unresolved_stream_emotions: None, emotion_view: None, tool_alerts: Vec::new(), error_info: None };
    // Validation has no send effects. Consume its result after the prepared variable and memory effects.
    let checked = data.preflight(&limits, &lifecycle.cancel);
    let can_dispatch = checked.is_ok();
    let receive = ReceiveWait::new(vec![lifecycle.cancel.clone()], limits.receive_wait);
    let (data, variables_result) = {
        let (owner, id) = (owner.clone(), lifecycle.id.clone());
        retained_segment(&access, &receive, data, move |store, data| store.waiting_for_admission(|store|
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
    let mut data = data.expect("successful variables task returned its actual data");
    let info = OutputInfo { model: data.config.label(), input_tokens: data.prepared.input_tokens.clone(),
        output_tokens: data.prepared.output_tokens.clone(), max_context: data.prepared.max_context.clone(), stage3: 0, stage4_started: None,
        prompt_info: data.prepared.prompt_info.take(), tool_calls: Vec::new() };
    let records = Arc::new(ToolCallRecords::default());
    let selected = !data.prepared.tools.entries.is_empty();
    if selected { lifecycle.retain_tool_calls(Some(records.clone())); }
    // A preview can already contain a Start image through a Lua editOutput listener.
    let prepared_inlays = host_port.as_deref().map(HostPort::take_prepared_inlays)
        .filter(|ids| !ids.is_empty()).map(Arc::<[String]>::from);
    execution.error_info = Some(ErrorInfo::new(&info, data.fallbacks.base_label.clone(), ready.status.message_id));
    // Stop can reach the store while the dispatch claim's acknowledgement is still in flight.
    let (streaming, batch) = (data.config.is_streaming(), data.config.is_batch());
    let live_output = streaming.then(|| lifecycle.start_stream(info.clone(), batch || data.fallbacks.has_next(), prepared_inlays.clone()));
    let (data, claim) = {
        let (owner, id, cancel) = (owner.clone(), lifecycle.id.clone(), lifecycle.cancel.clone());
        // A renderer command may hold device admission for a moment; one try would end the send as interrupted.
        retained_segment(&access, &receive, data, move |store, data| store.waiting_for_admission(|store| {
            // The claim itself commits nothing. Its reply could not be stored before sync connects again.
            if !cancel.is_cancelled() && store.generation_blocking_receive()?.is_some() { return Err(invalid("receive-pending")); }
            let status = store.generation_send_memory(&owner, &id, data.prepared.last_memory.as_ref().map(Option::as_ref))?;
            if !can_dispatch || cancel.is_cancelled() { return Ok((DispatchClaim::Refused(status), false)); }
            store.generation_claim_target_with_card(&owner, &id, None, streaming, batch, super::triggers::has_card_request)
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
    let (card_request, continued_message_id) = match claim {
        Ok((DispatchClaim::Issued { dispatch_id, status }, active)) => {
            execution.dispatch_id = Some(dispatch_id);
            (active, status.continued_message_id)
        }
        Ok((DispatchClaim::Refused(status), _)) if status.phase.terminal() => {
            lifecycle.release();
            execution.result = Ok(status);
            return execution;
        }
        // A refused live claim means a cancel or terminal decision was admitted first.
        Ok((DispatchClaim::Refused(_), _)) => {
            let decision = TerminalDecision::Cancelled { reason: lifecycle.reason() };
            execution.result = settle_now(&access, &owner, lifecycle, decision).await;
            return execution;
        }
        // No HTTP follows a failed or unacknowledged claim.
        Err(error) => {
            let detail = if is_code(&error, "receive-pending") { "receive-pending" } else { "dispatch-claim" };
            let failure = descriptor("interrupted", Some(detail), Some("dispatch"));
            execution.diagnostic = Some(Diagnostic { failure: failure.clone(), message: None, prefix: None });
            execution.result = settle_now(&access, &owner, lifecycle, TerminalDecision::Failed { failure }).await;
            return execution;
        }
    };
    let mut data = data.expect("issued dispatch task returned its actual data");
    // Created before the prompt and response bindings, so it survives every later consumer destruction.
    let _preparation_retention = data.retention.take();
    let PreparedData { variables, mut prepared, mut config, mut fallbacks, mut response, .. } = data;
    response.lua_transport = limits.transport;
    let mut schema_variables = if prepared.schema.is_some() && (response.has_before_request() || fallbacks.after_request) {
        Some(response.take_schema_variables(variables))
    } else {
        drop(variables);
        None
    };
    // `getTools()`: listed once the request is claimed, before it is built.
    let dispatch = Arc::new(Mutex::new(execution.dispatch_id.clone()));
    let mut tool_session = match tools {
        Some(mut send_tools) => {
            let alerts = send_tools.alerts.take();
            let follow_ups = JournalFollowUps { access: access.clone(), owner: owner.clone(), lifecycle_id: lifecycle.id.clone(),
                cancel: lifecycle.cancel.clone(), dispatch: dispatch.clone(), receive: receive.clone() };
            let graph = prepared.tools.has_graphmem().then(|| tools::GraphMem {
                access: access.clone(), owner: owner.clone(), port: host_port.clone(), transport: limits.transport,
                records: records.clone(), hard_cancel: lifecycle.hard_cancel.clone(),
            });
            match list_tools(send_tools, std::mem::take(&mut prepared.tools), host_port.clone(), graph, &context).await {
                Ok((mut tools, offered)) => {
                    tools.begin_calls(&lifecycle.hard_cancel);
                    let mut session = ToolSession::new(tools, Box::new(follow_ups), records.clone());
                    session.offered = offered;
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
    // The claim sees edits since preparation. Listing selected tools can yield after that claim.
    let mut refresh_first = card_request || selected;
    let lua_edit_output = prepared.lua_edit_output;
    let begin_stream = |latest: Arc<LiveOutput>, checkpoint: bool| {
        let stream = StreamingOutput {
            latest, preview: None, preview_graph: Weak::new(), terminal_repeat: false, lua_edit_output,
            ready_at: tokio::time::Instant::now(), idle_at: (!edit_output && !lua_edit_output).then(tokio::time::Instant::now),
        };
        // Closing the live output also ends the checkpoint task when the driver is dropped.
        if checkpoint {
            drop(tokio::spawn(checkpoint_stream(access.clone(), owner.clone(), lifecycle.id.clone(),
                stream.latest.clone(), limits.stream_checkpoint_interval)));
        }
        stream
    };
    let stream = live_output.map(|output| begin_stream(output, true));
    let mut sink = CheckpointSink { access: Arc::clone(&access), receive: ReceiveWait::new(vec![lifecycle.cancel.clone()], limits.receive_wait),
        owner: owner.clone(), lifecycle_id: lifecycle.id.clone(), budget,
        cancel: lifecycle.cancel.clone(), response: Some(Arc::new(response)), igp: None, stream, max_output_bytes: limits.transport.max_output_bytes,
        state: OfferState::Idle, first_choice: Arc::new(FirstChoice::default()), refused_reply: Arc::default(), live: lifecycle.live.as_ref().expect("live owner").clone(), worker_done: None,
        continued_message_id, pending_count: None, follow_up: None, resend_chat: false, refusal: None, after_request,
        banned: config.active_bans(&prepared), rejected: None, fallback_blank: false, base_label: None, accepted: false,
        host_port: host_port.clone(), transport: limits.transport, info, dispatched,
        emotions: Vec::new(), emotion_view: None, failure_message: None, tool_calls: tool_session.as_ref().map(|_| records.clone()), images: None, prepared_inlays };
    let attempts_for = |config: &ReadyConfig| match config {
        ReadyConfig::Ollama(_) => None,
        ReadyConfig::Compatible { provider, .. } => Some(provider.attempts()),
    };
    let mut attempts = attempts_for(&config);
    let mut first = true;
    let mut previous_hook_result = None;
    let mut after_hook_ran = false;
    let mut terminal_retry = false;
    let outcome = loop {
        if context.cancel.is_cancelled() {
            break transport::Delivery::new(&context, &mut sink).settle(Err(Failure::Cancelled));
        }
        if first {
            if let Some(session) = &mut tool_session { config.offer_tools(session); }
            sink.images = match &mut config {
                ReadyConfig::Compatible { provider: CompatibleProvider::Gemini(gemini), .. } =>
                    gemini.bind_images(&access, &receive, &owner, &lifecycle.id, &dispatch, host_port.as_ref()),
                _ => None,
            };
            sink.fallback_blank = fallbacks.when_blank && fallbacks.has_next();
            // Native Ollama and plugins name their model even on a final blank reply.
            sink.base_label = match &config {
                ReadyConfig::Ollama(_) | ReadyConfig::Compatible { provider: CompatibleProvider::Plugin(_), .. } => None,
                _ => fallbacks.when_blank.then(|| fallbacks.base_label.clone()),
            };
        }
        let deterministic_echo = !sink.after_request && matches!(&config, ReadyConfig::Compatible {
            provider: CompatibleProvider::Echo(_), before_request: false, ..
        });
        let may_retry = (!deterministic_echo && !sink.banned.is_empty())
            || attempts.as_ref().is_some_and(BufferedAttempts::may_retry);
        let wire_retry = config.has_wire_retry();
        let (outcome, overloaded, allow_retry) = match &mut config {
            ReadyConfig::Ollama(config) => {
                // Keep the original messages when a charset retry may activate a new card rule.
                if first && prepared.before_request.is_none() {
                    if refresh_first || may_retry {
                        prepared.before_request = prepared.buffered_messages.take();
                    } else if prepared.ollama_format.is_none() && !prepared.messages.is_empty() {
                        prepared.buffered_messages = None;
                    }
                }
                let replaced = if let Some(messages) = &mut prepared.before_request {
                    match sink.main_hook_attempt(messages, &mut previous_hook_result, &context, first, may_retry, prepared.request_triggers, None).await {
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
                let schema = prepared.schema.as_mut().filter(|schema| provider.uses_schema_variables(schema, false))
                    .zip(schema_variables.as_mut());
                let hook_first = *before_request || prepared.request_triggers || refresh_first || (after_hook_ran && schema.is_some());
                if first && !hook_first {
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
                let attempt = if wire_retry {
                    // The Google handler repeats the wire request before returning to the outer hook/retry loop.
                    Ok(Vec::new())
                } else if hook_first || !first {
                    match sink.main_hook_attempt(messages, &mut previous_hook_result, &context, first, may_retry, prepared.request_triggers, schema).await {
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
                    if let Some(diagnostic) = provider.take_bias_error(&mut prepared) {
                        if context.cancel.is_cancelled() { return Err(Failure::Cancelled); }
                        sink.refusal = Some(*diagnostic);
                        return Err(Failure::Consumer { stage: Stage::Request });
                    }
                    Ok(prompt)
                });
                match attempt {
                    Ok(prompt) => if let CompatibleProvider::Plugin(config) = provider {
                        match Box::pin(plugin_transport::start(prompt, config, host_port.as_deref(), &context, &mut sink)).await {
                            Ok(plugin_transport::Reply::Stream { mut reply }) => {
                                let current = execution.dispatch_id.clone().expect("plugin followed a dispatch claim");
                                let (claim_owner, id, cancel) = (owner.clone(), lifecycle.id.clone(), lifecycle.cancel.clone());
                                let marked = joined(receive.segment(&access, move |store, _| store.waiting_for_admission(|store| {
                                    if cancel.is_cancelled() { return Ok(false); }
                                    store.generation_mark_stream(&claim_owner, &id, &current)
                                }))).await;
                                match marked {
                                    Ok(true) => {}
                                    Ok(false) => break transport::Delivery::new(&context, &mut sink).settle(Err(Failure::Cancelled)),
                                    Err(_) => break transport::Delivery::new(&context, &mut sink).settle(Err(
                                        super::provider_http::diagnostic("interrupted", Stage::Request, Some("stream-claim"), None, None))),
                                }
                                // Make Stop durable before granting the plugin its first read credit.
                                let first = Box::pin(plugin_transport::first_delta(&mut reply, &context)).await;
                                // With no delta, settle as a stream without publishing a live row.
                                sink.stream = Some(if matches!(&first, Ok(Some(_))) {
                                    let stream = begin_stream(lifecycle.start_stream(sink.info.clone(), false, sink.prepared_inlays.clone()), true);
                                    super::commands::changed();
                                    stream
                                } else {
                                    begin_stream(Arc::new(LiveOutput::new(sink.info.clone(), None, sink.prepared_inlays.clone())), false)
                                });
                                let outcome = match first {
                                    Ok(first) => Box::pin(plugin_transport::generate_streamed(reply, first, limits.transport, &context, &mut sink)).await,
                                    Err(error) => transport::Delivery::new(&context, &mut sink).settle(Err(error)),
                                };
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
                        let tools = provider.attempt_tools(tool_session.as_mut());
                        provider.generate_with_tools(prompt, tools, prepared.schema.as_mut(),
                            limits.transport, &context, &mut sink).await
                    },
                    Err(failure) => (transport::Delivery::new(&context, &mut sink).settle(Err(failure)), false, false),
                }
            }
        };
        first = false;
        terminal_retry = allow_retry;
        // Follow-up requests replaced the attempt's dispatch.
        execution.dispatch_id = dispatch.lock().unwrap_or_else(PoisonError::into_inner).clone();
        if let Some(session) = tool_session.as_mut() {
            execution.tool_alerts.extend(session.take_alerts());
        }
        if sink.offered(&outcome) { break outcome; }
        let rejected = sink.rejected.take();
        after_hook_ran |= sink.after_request && rejected.is_some();
        let tools_ran = tool_session.as_ref().is_some_and(ToolSession::tools_ran);
        let advance = match rejected {
            Some(RejectedReply::Banned) => {
                if deterministic_echo {
                    // Echo and the ban list are fixed after dispatch. A settings edit stops the send.
                    context.cancel.cancelled().await;
                    break transport::Delivery::new(&context, &mut sink).settle(Err(Failure::Cancelled));
                }
                // The ban loop retains the last hook result and the send's tool records.
                if let Some(attempts) = &mut attempts { attempts.count_attempt(); }
                false
            }
            // After a charset retry, only Gemini's saved overload request can repeat without running tools.
            _ if tools_ran && !config.has_wire_retry() => break outcome,
            Some(RejectedReply::Blank) => true,
            None => {
                if !allow_retry { break outcome; }
                let Some(attempts) = &mut attempts else { break outcome; };
                let Settlement::Failed(failure) = &outcome.settlement else { break outcome; };
                // requestChatData waits even when a server error exhausts the current model.
                let overload_wait = attempts.overload_wait_ms(overloaded);
                let (advance, wait_ms) = match attempts.after_failure(failure, overloaded, false) {
                    Next::Retry { wait_ms } => (false, wait_ms),
                    // Only a model that is left to try is worth this wait. The last failure is reported at once.
                    Next::Stop if !tools_ran && config.allows_fallback(failure) =>
                        (true, if fallbacks.has_next() { attempts.fallback_wait_ms(overloaded) } else { 0 }),
                    Next::Stop => break outcome,
                };
                let delay = overload_wait.saturating_add(wait_ms);
                if delay != 0 {
                    if let Err(error) = wait_for_retry(&context.cancel, delay).await {
                        break transport::Delivery::new(&context, &mut sink).settle(Err(error));
                    }
                }
                advance
            }
        };
        let target = if advance {
            let Some(next) = fallbacks.next() else { break outcome; };
            if config.checks_bans() && !fallbacks.checks_bans() { lifecycle.stop_watching_bans(); }
            Some((next.is_streaming(), next.is_batch()))
        } else { None };
        if advance || rejected.is_some() {
            if let Err(error) = context.budget.restart_interval().and_then(|_| sink.budget.restart_interval()) {
                break transport::Delivery::new(&context, &mut sink).settle(Err(transport::at(Stage::Request, error)));
            }
        }
        let failed_dispatch = execution.dispatch_id.clone().expect("request followed a dispatch claim");
        let (claim_owner, id, cancel) = (owner.clone(), lifecycle.id.clone(), lifecycle.cancel.clone());
        let claim = joined(receive.segment(&access, move |store, _| store.waiting_for_admission(|store| {
            if cancel.is_cancelled() { return Ok(None); }
            match target {
                Some((streaming, batch)) => store.generation_claim_target_with_card(&claim_owner, &id, Some(&failed_dispatch),
                    streaming, batch, super::triggers::has_card_request),
                None => store.generation_claim_retry(&claim_owner, &id, &failed_dispatch).map(|claim| (claim, false)),
            }.map(Some)
        }))).await;
        let decision = match claim {
            Ok(Some((DispatchClaim::Issued { dispatch_id, .. }, active))) => {
                *dispatch.lock().unwrap_or_else(PoisonError::into_inner) = Some(dispatch_id.clone());
                execution.dispatch_id = Some(dispatch_id);
                if advance {
                    refresh_first = active;
                    lifecycle.discard_stream();
                    sink.stream = None;
                    previous_hook_result = None;
                    first = true;
                    if let Some(session) = &mut tool_session { config.return_tools(session); }
                    if let Err(error) = fallbacks.advance(&mut prepared, &mut config, &mut sink.after_request, &context) {
                        break transport::Delivery::new(&context, &mut sink).settle(Err(error));
                    }
                    attempts = attempts_for(&config);
                    sink.banned = config.active_bans(&prepared);
                    sink.info.model = config.label();
                    if config.is_streaming() {
                        sink.stream = Some(begin_stream(lifecycle.start_stream(sink.info.clone(), true, sink.prepared_inlays.clone()), true));
                    }
                }
                continue;
            }
            Ok(Some((DispatchClaim::Refused(status), _))) if status.phase.terminal() => {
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
    execution.error_info.as_mut().expect("dispatched send has metadata").terminal(&config, &sink, &outcome, terminal_retry);
    drop(previous_hook_result);
    drop(fallbacks);
    drop(config);
    drop(context);
    drop(prepared);
    sink.join().await;
    if let Some(stream) = &sink.stream {
        // A pre-trigger checkpoint may already have published the terminal pass.
        let names = std::mem::take(&mut sink.emotions);
        if matches!(sink.state, OfferState::Committed { .. }) && !names.is_empty() {
            stream.latest.finish_emotions(names, stream.terminal_repeat);
        } else if matches!(sink.state, OfferState::Unresolved { .. }) && !names.is_empty() {
            execution.unresolved_stream_emotions = stream.latest.provisional_emotions(names, stream.terminal_repeat);
        }
        execution.stream_emotions = stream.latest.emotions();
    }
    let mut interrupted = matches!(outcome.settlement, Settlement::Cancelled(_) | Settlement::ConsumerCancelled);
    if matches!(outcome.settlement, Settlement::Normal | Settlement::Failed(Failure::DeliveryUnknown)) {
        if sink.pending_count.is_some() {
            Box::pin(sink.run_output_count()).await;
            interrupted |= lifecycle.cancel.is_cancelled();
        }
        if let Err(Refusal::Failed(error)) = Box::pin(sink.run_igp()).await {
            if let OfferState::Committed { failure, .. } = &mut sink.state { *failure = Some(error); }
        }
    }
    let stream = sink.stream.as_ref().map(|stream| stream.latest.freeze());
    interrupted |= stream.is_some() && lifecycle.cancel.is_cancelled();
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
        OfferState::Unresolved { offer, failure } => {
            let uncommitted = if interrupted { cancelled } else { fail(transport_failure(&Failure::DeliveryUnknown)) };
            let committed = match failure {
                Some(failure) => TerminalDecision::Failed { failure },
                // Recovery cannot run a pending count or authorize a child without its result.
                None if interrupted || sink.pending_count.is_some() => uncommitted.clone(),
                None => TerminalDecision::Normal { sequence: offer.checkpoint.sequence, output_hash: offer.output_hash.clone(),
                    follow_up: sink.follow_up, resend_chat: sink.resend_chat },
            };
            if matches!(&committed, TerminalDecision::Normal { .. }) && !lifecycle.cancel.is_cancelled() {
                execution.emotion_view = sink.emotion_view.take();
            }
            match &stream {
                Some(closing) => save_closing(&access, &owner, &lifecycle.id, closing).await,
                None => if let Some((output, choices)) = offer.unsaved_reply() {
                    save_reply(&access, &owner, &lifecycle.id, output, None, Some(choices)).await;
                }
            }
            lifecycle.defer(Pending::Offer { offer, committed, uncommitted, stream });
            execution.diagnostic = diagnostic;
            execution.result = Err(invalid("output-unresolved"));
            return execution;
        }
        OfferState::Idle | OfferState::Uncommitted | OfferState::Pending(_) => {
            execution.output = first_receipt(&sink.first_choice);
            match sink.refusal.take() {
                _ if interrupted => cancelled,
                Some(diagnostic) => fail(diagnostic),
                None => fail(transport_failed(&outcome.settlement)),
            }
        }
    };
    if matches!(&decision, TerminalDecision::Normal { .. }) && !lifecycle.cancel.is_cancelled() {
        execution.emotion_view = sink.emotion_view.take();
    }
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

/// `getTools()` runs once before the model loop, even when only a later target offers tools.
pub(super) async fn list_tools(send_tools: SendTools, selection: super::tool_entries::ToolSelection, port: Option<Arc<HostPort>>,
    graph: Option<tools::GraphMem>, context: &TransportContext) -> Result<(Tools, Vec<ir::provider::ToolSpec>), Failure> {
    let SendTools { registry, rng, .. } = send_tools;
    // Stop during discovery prevents starting another client, even after a shared handshake returns.
    let host = tools::ToolHost { port, cancel: context.cancel.clone() };
    let budget = Budget::new(*context.budget.limits(), host.cancel.flag()).map_err(|error| transport::at(Stage::Request, error))?;
    let mut tools = Tools::new(registry, selection.selected, selection.call_only, selection.entries, rng, Some(host), graph)
        .map_err(super::tool_driver::tools_failure)?;
    let listed = match tools.list(&budget).await.map_err(super::tool_driver::tools_failure)? {
        Ok(listed) => listed,
        // A client that throws fails the TypeScript send with what it threw.
        Err(thrown) => return Err(Failure::Sdk { stage: Stage::Request, message: thrown }),
    };
    let offered = listed.into_iter().map(|tool| ir::provider::ToolSpec {
        name: tool.name, description: tool.description, input_schema: tool.input_schema,
    }).collect();
    Ok((tools, offered))
}

/// The journal claims of a send's follow-up requests.
struct JournalFollowUps {
    access: Arc<dyn OwnerStore>,
    owner: Owner,
    lifecycle_id: String,
    cancel: Cancellation,
    /// The dispatch the next follow-up replaces, shared with the attempt loop.
    dispatch: Arc<Mutex<Option<String>>>,
    receive: Arc<ReceiveWait>,
}

impl FollowUps for JournalFollowUps {
    fn claim(&mut self) -> tools::Pending<'_, Result<bool, Failure>> {
        Box::pin(async move {
            let interrupted = || super::provider_http::diagnostic("interrupted", Stage::Request, Some("follow-up-claim"), None, None);
            let current = self.dispatch.lock().unwrap_or_else(PoisonError::into_inner).clone().ok_or_else(interrupted)?;
            let (owner, id, cancel) = (self.owner.clone(), self.lifecycle_id.clone(), self.cancel.clone());
            let claim = joined(self.receive.segment(&self.access, move |store, _| store.waiting_for_admission(|store| {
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
        return closing.settle(store, owner, TerminalDecision::Cancelled { reason }, records.as_deref());
    }
    let decision = match pending {
        // A hard stop the preparing lifecycle heard before its promotion was observed settles as that cancellation.
        Some(Pending::PreparingHard) => TerminalDecision::Cancelled { reason: reason.unwrap_or(CancelReason::Lifecycle) },
        Some(Pending::Decision(decision)) => decision,
        Some(Pending::StreamDecision { decision, closing }) => return closing.settle(store, owner, decision, records.as_deref()),
        Some(Pending::Offer { offer, committed, uncommitted, stream }) => {
            // Each step of a receive takes admission without waiting, so leave it free until the last one.
            let resolved = if store.generation_blocking_receive()?.is_some() { Offered::Unresolved } else { offer.resolve(store, owner)? };
            let decision = match resolved {
                Offered::Committed(_) => { records = None; committed }
                Offered::Uncommitted { .. } => uncommitted,
                Offered::Unresolved => {
                    let status = store.generation_status(&owner.ticket)?;
                    if status.phase.terminal() { return Ok(status); }
                    return Err(StoreError::CommitBusy);
                },
            };
            if let Some(closing) = stream { return closing.settle(store, owner, decision, records.as_deref()); }
            decision
        },
        None => match (reason, store.generation_execution(&owner.ticket)?) {
            (Some(reason), _) => {
                let decision = TerminalDecision::Cancelled { reason };
                if let Some(output) = live_output {
                    return output.freeze().settle(store, owner, decision, records.as_deref());
                }
                decision
            },
            // Without a caller's signal an issued request is uncertain, as it is for a foreign owner.
            (None, Some(execution)) if execution.dispatch_id.is_some() && execution.cancel.is_none() => return match records {
                Some(records) => {
                    let (calls, graph) = records.effects();
                    match graph {
                        Some(graph) => store.generation_settle_lost_tool_effects(owner, &calls, Some(&graph)),
                        None => store.generation_settle_lost_with_tools(owner, &calls),
                    }
                }
                None => store.generation_settle_lost(owner),
            },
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
