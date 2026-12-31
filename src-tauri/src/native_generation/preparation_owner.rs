use super::{
    aux_request::{self, AuxContext, AuxPlan},
    host_port::{EmbeddingPhase, HostAnswer, HostCall, HostPort},
    inputs::{effective_settings, PreparationError, PreparationSnapshot},
    memory_http::{self as http, Executor, Operation, ReplyEnvelope},
    memory_retrieval::local_chat,
    ollama_decode::{CancelOrigin, Cancellation},
    ollama_transport::TransportLimits,
    owner::{HypaProgress, HypaProgressSink, OwnerHost, OwnerLimits},
    lua_admission::{self, LuaRecords},
    lua_models::ModelHost,
    prepare::{self, AdmissionStage, CoreYield, MachineCore, Names, PreparationAttempt, RawMachineCompletion, RequestSchema},
    request_triggers::RequestView,
    scripts::ProcessEmotions,
};
use crate::persistent_store::commands::hypa::native_cache::NativeCache;
use risunest_ir::{stage::{EmbedRequest, HostReply, HostRequest, LuaMode, PageCall, PluginHookKind, ScriptMode, StageError}, Budget, Charge, Limits, OwnedVec, Text, Value};
use risunest_providers::embeddings::Failure;
use std::{borrow::Cow, mem::size_of, sync::{Arc, OnceLock, atomic::{AtomicBool, AtomicU8}}, time::Duration};
use tokio::{sync::Semaphore, task::JoinHandle, time::Instant};

mod summary_batch;
use summary_batch::SummaryBatch;
mod waits;
pub(super) use waits::StartStore;
use waits::StartWaits;

fn operation_slots() -> Arc<Semaphore> {
    static SLOTS: OnceLock<Arc<Semaphore>> = OnceLock::new();
    SLOTS.get_or_init(|| Arc::new(Semaphore::new(64))).clone()
}

pub(super) fn admit(live: Arc<()>) -> Result<Operation, Failure> {
    Operation::new_with_liveness(operation_slots(), prepare::PREPARATION_LIMITS, live)
}

/// For the model request of a script, which may be as large as every other request.
pub(super) fn admit_request() -> Result<Operation, Failure> {
    let Limits { max_json_bytes, max_text_units, .. } = OwnerLimits::production().compat;
    Operation::new(operation_slots(), Limits { max_json_bytes, max_text_units, ..prepare::PREPARATION_LIMITS })
}

pub(super) fn admit_tool(budget: &Budget) -> Result<Operation, Failure> {
    Operation::admit(operation_slots(), budget.clone(), Cancellation::new())
}

/// The limits of the HTTP requests a Send makes besides its provider request: embeddings and token counts.
pub(super) fn http_limits(transport: TransportLimits) -> http::Limits {
    const RESPONSE_BYTES: usize = 16 * 1024 * 1024;
    const DECODED_BYTES: usize = 2 * RESPONSE_BYTES;
    let smaller = |bytes: u64, most: usize| bytes.min(most as u64);
    http::Limits {
        url_bytes: transport.max_url_bytes, header_bytes: transport.decode.max_header_bytes,
        response_bytes: transport.max_buffered_bytes.min(RESPONSE_BYTES), decode_owned: DECODED_BYTES * 3,
        decode_work: 1 << 30, copy_quantum: transport.decode.output_quantum,
        decode: super::ollama_decode::DecodeLimits {
            max_encoded_bytes: smaller(transport.decode.max_encoded_bytes, RESPONSE_BYTES),
            max_layer_decoded_bytes: smaller(transport.decode.max_layer_decoded_bytes, DECODED_BYTES),
            max_total_decoded_bytes: smaller(transport.decode.max_total_decoded_bytes, DECODED_BYTES),
            ..transport.decode
        },
    }
}

/// One queue of an experimental HypaV3 run, for its summaries or its embeddings. Only the last
/// minute's quota of task starts matters, even if a summary takes several provider attempts.
struct TaskRate {
    limit: usize,
    starts: OwnedVec<Instant>,
    oldest: usize,
}

// The last summary can be followed by both document and query embedding batches.
#[derive(Default)]
struct HypaQueue(Option<HypaProgressSink>);

impl HypaQueue {
    fn show(&mut self, host: Option<&OwnerHost>, update: HypaProgress) {
        if self.0.is_none() { self.0 = host.and_then(OwnerHost::hypa_progress_sink); }
        if let Some(progress) = &self.0 { progress(Some(update)); }
    }
    fn close(&mut self) {
        if let Some(progress) = self.0.take() { progress(None); }
    }
}

impl Drop for HypaQueue {
    fn drop(&mut self) { self.close(); }
}

impl TaskRate {
    fn new(limit: usize, budget: &Budget) -> Result<Self, OwnerError> { Ok(Self { limit, starts: OwnedVec::new(budget)?, oldest: 0 }) }

    async fn start(&mut self, operation: &Operation, stop: Option<&Cancellation>) -> Result<bool, OwnerError> {
        let window = Duration::from_secs(60);
        loop {
            operation.check()?;
            if stop.is_some_and(Cancellation::is_cancelled) { return Ok(false); }
            let now = Instant::now();
            if self.starts.as_slice().len() < self.limit {
                self.starts.push(now)?;
                return Ok(true);
            }
            let elapsed = now.duration_since(self.starts.as_slice()[self.oldest]);
            if elapsed > window {
                self.starts.as_mut_slice()[self.oldest] = now;
                self.oldest = (self.oldest + 1) % self.limit;
                return Ok(true);
            }
            // TaskRateLimiter counts starts exactly one minute old and rechecks after at least 100 ms.
            tokio::select! { biased;
                _ = operation.cancel().cancelled() => {}
                _ = async { match stop { Some(stop) => stop.cancelled().await, None => std::future::pending().await } } => {}
                _ = tokio::time::sleep((window - elapsed).max(Duration::from_millis(100))) => {}
            }
        }
    }
}

pub(super) struct AuxConfig {
    user_name: Text, plan: AuxPlan,
    rate: Option<TaskRate>,
    _charge: Charge,
}

impl AuxConfig {
    pub(super) fn new(user_name: &Text, plan: AuxPlan, budget: &Budget) -> Result<Self, StageError> {
        let bytes = size_of::<Self>().checked_add(plan.retained_bytes()).ok_or(StageError::Limit(Cow::Borrowed("memory-config")))?;
        let charge = budget.reserve_owned(bytes)?;
        Ok(Self { user_name: user_name.copy(budget)?, plan, rate: None, _charge: charge })
    }
}

#[derive(Debug)]
pub(super) enum OwnerError { Http(Failure), Stage(StageError), Join }

impl From<Failure> for OwnerError { fn from(error: Failure) -> Self { Self::Http(error) } }
impl From<StageError> for OwnerError { fn from(error: StageError) -> Self { Self::Stage(error) } }
impl From<risunest_ir::Error> for OwnerError { fn from(error: risunest_ir::Error) -> Self { Self::Http(error.into()) } }

pub(super) enum Work {
    Build(PreparationSnapshot, AdmissionStage, Option<NativeCache>, ProcessEmotions),
    #[cfg(test)]
    Start(MachineCore),
    Resume { core: MachineCore, reply: HostReply },
    ResumeEmbedding { core: MachineCore, reply: HostReply, stop: Option<Cancellation> },
    ResumeHttp { core: MachineCore, executor: Executor, reply: ReplyEnvelope },
    Finalize { raw: RawMachineCompletion, snapshot: PreparationSnapshot, names: Names, prepared_inlays: Vec<String>, preview_body: bool },
}

pub(super) enum HttpResume {
    Rejected { core: MachineCore, error: Failure },
    Resumed { progress: CoreYield, outer: Result<(), Failure> },
}

pub(super) enum TaskValue {
    Built { snapshot: PreparationSnapshot, start: Result<prepare::OwnedStart, PreparationError> },
    Core(CoreYield),
    Http { executor: Executor, result: HttpResume },
    Finalized { snapshot: PreparationSnapshot, attempt: PreparationAttempt },
    Rejected { work: Work, error: Failure },
}

pub(super) struct TaskRejection { pub(super) work: Work, pub(super) error: Failure }
pub(super) struct StepTask { work: Work, charge: Charge, operation: Operation }
pub(super) struct StepOutput { pub(super) value: TaskValue, charge: Charge, operation: Operation }

impl StepTask {
    pub(super) fn new(work: Work, operation: &Operation) -> Result<Self, TaskRejection> {
        let checked = operation.check().and_then(|()|
            operation.budget().reserve_owned(size_of::<Self>().max(size_of::<StepOutput>())).map_err(Into::into));
        match checked {
            Ok(charge) => Ok(Self { work, charge, operation: operation.clone() }),
            Err(error) => Err(TaskRejection { work, error }),
        }
    }
    pub(super) fn run(self) -> StepOutput {
        let Self { work, charge, operation } = self;
        #[cfg(test)]
        let mut gate = tests::take_step_gate(operation.cancel(), 0);
        #[cfg(test)]
        if let Some(gate) = &mut gate { gate.before(operation.budget()); }
        let value = match operation.check() {
            Err(error) => TaskValue::Rejected { work, error },
            Ok(()) => match work {
                Work::Build(snapshot, stage, cache, emotions) => {
                    let start = prepare::start_owned(&snapshot, stage, &operation, cache, emotions);
                    TaskValue::Built { snapshot, start }
                }
                #[cfg(test)]
                Work::Start(core) => TaskValue::Core(core.start(operation.budget())),
                Work::Resume { core, reply } => TaskValue::Core(core.resume(reply, operation.budget())),
                Work::ResumeEmbedding { core, reply, stop } => {
                    // Stop can arrive while the reply waits for a CPU step. Check before it can feed the native cache.
                    let reply = if stop.as_ref().is_some_and(Cancellation::is_cancelled) { HostReply::Cancelled } else { reply };
                    TaskValue::Core(core.resume(reply, operation.budget()))
                }
                Work::ResumeHttp { core, mut executor, reply } => {
                    let mut waiting = Some(core);
                    let mut progress = None;
                    let outer = executor.resume(reply, |reply| {
                        progress = Some(waiting.take().expect("one owned HTTP resume").resume(reply, operation.budget()));
                    });
                    let result = match progress {
                        Some(progress) => HttpResume::Resumed { progress, outer },
                        None => HttpResume::Rejected { core: waiting.unwrap(),
                            error: outer.err().unwrap_or(Failure::Invalid("preparation-http-callback")) },
                    };
                    TaskValue::Http { executor, result }
                }
                Work::Finalize { raw, snapshot, names, prepared_inlays, preview_body } => {
                    let mut attempt = raw.finish(&snapshot, names, operation.budget(), preview_body);
                    if attempt.variables.messages.is_some() { attempt.variables.prepared_inlays = prepared_inlays; }
                    TaskValue::Finalized { snapshot, attempt }
                }
            },
        };
        let output = StepOutput { value, charge, operation };
        #[cfg(test)]
        if let Some(gate) = &mut gate { gate.after(output.operation.budget()); }
        output
    }
}

struct PendingStep { handle: JoinHandle<StepOutput>, operation: Operation, settled: bool }
impl Drop for PendingStep {
    fn drop(&mut self) {
        if !self.settled {
            self.operation.cancel().cancel_as(CancelOrigin::Owner);
            self.handle.abort();
        }
    }
}

pub(super) enum SettledStep {
    Finished(StepOutput),
    Stopped { output: Option<StepOutput>, error: OwnerError },
}

pub(super) async fn settle_step(handle: JoinHandle<StepOutput>, operation: &Operation) -> SettledStep {
    let mut pending = PendingStep { handle, operation: operation.clone(), settled: false };
    let joined = tokio::select! { biased;
        _ = operation.cancel().cancelled() => {
            pending.handle.abort();
            #[cfg(test)]
            if let Some(mut gate) = tests::take_step_gate(operation.cancel(), 3) { gate.before(operation.budget()); }
            (&mut pending.handle).await
        }
        result = &mut pending.handle => result,
    };
    pending.settled = true;
    // A ready join never outranks hard cancellation, and a running closure has now actually settled.
    if let Err(error) = operation.check() {
        return SettledStep::Stopped { output: joined.ok(), error: error.into() };
    }
    match joined {
        Ok(output) => SettledStep::Finished(output),
        Err(_) => SettledStep::Stopped { output: None, error: OwnerError::Join },
    }
}

pub(super) struct Resources {
    executor: Option<Executor>,
    memory: Option<AuxConfig>,
    cache: Option<NativeCache>,
    host: Option<OwnerHost>,
    transport: TransportLimits,
    stop: Option<Cancellation>,
    /// The preparing document serves its local models here, independently of plugin calls.
    embedding_port: Option<Arc<HostPort>>,
    plugin_port: Option<Arc<HostPort>>,
    prompt_only: bool,
    preview: bool,
    /// The records the send's Lua calls read, copied once for the process's Lua thread.
    lua: LuaRecords,
    charge: Charge,
    operation: Operation,
    /// Stops the send hard when the document serving a bound call is gone.
    page_lost: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Where the start trigger stores its variables before a wait and reads what others stored after it.
    start_store: Option<StartStore>,
}

impl Resources {
    #[cfg(test)]
    pub(super) fn new(operation: Operation, limits: http::Limits, transport: TransportLimits, memory: Option<AuxConfig>,
        stop: Option<Cancellation>) -> Result<Self, Failure> {
        let charge = Self::reserve(&operation)?;
        let executor = Executor::new(operation.clone(), limits)?;
        Ok(Self { executor: Some(executor), memory, cache: None, host: None, transport, stop, embedding_port: None, plugin_port: None, prompt_only: false, preview: false, lua: LuaRecords::preparation(), charge, operation, page_lost: None, start_store: None })
    }
    pub(super) fn no_memory(operation: Operation, transport: TransportLimits) -> Result<Self, Failure> {
        let charge = Self::reserve(&operation)?;
        Ok(Self { executor: None, memory: None, cache: None, host: None, transport, stop: None, embedding_port: None, plugin_port: None, prompt_only: false, preview: false, lua: LuaRecords::preparation(), charge, operation, page_lost: None, start_store: None })
    }
    pub(super) fn for_snapshot(operation: Operation, transport: TransportLimits, host: &OwnerHost, stop: Option<Cancellation>,
        cache: Option<NativeCache>) -> Result<Self, Failure> {
        let mut resources = Self::no_memory(operation, transport)?;
        resources.host = Some(host.clone());
        resources.stop = stop;
        resources.cache = cache;
        Ok(resources)
    }
    pub(super) fn with_embedding_port(mut self, port: Option<Arc<HostPort>>) -> Self {
        self.embedding_port = port;
        self
    }
    /// The port the send's plugin and page calls cross; without one, such a call fails as a lost document.
    pub(super) fn with_plugin_port(mut self, port: Option<Arc<HostPort>>) -> Self {
        self.plugin_port = port;
        self
    }
    pub(super) fn with_prompt_only(mut self, prompt_only: bool) -> Self {
        self.prompt_only = prompt_only;
        self
    }
    /// The preview pump can serve buffered summary plugins without enabling general page calls.
    pub(super) fn with_preview_port(mut self, port: Option<Arc<HostPort>>) -> Self {
        self.preview = true;
        self.with_plugin_port(port)
    }
    /// What ends the send when a page call is lost; without it the call still ends the preparation cancelled.
    pub(super) fn with_page_loss(mut self, lost: Arc<dyn Fn() + Send + Sync>) -> Self {
        self.page_lost = Some(lost);
        self
    }
    pub(super) fn with_start_store(mut self, store: StartStore) -> Self {
        self.lua = self.lua.with_start_waits();
        self.start_store = Some(store);
        self
    }
    fn memory_http(&mut self) -> Result<Executor, Failure> {
        if let Some(executor) = self.executor.take() { return Ok(executor); }
        Executor::new(self.operation.clone(), http_limits(self.transport))
    }
    fn capture_summary(&mut self, snapshot: &PreparationSnapshot, names: &Names, renamed: Option<&str>, view: RequestView) -> Result<(), OwnerError> {
        self.plan_summary(snapshot, names, renamed)?;
        if let Some(config) = &mut self.memory {
            config.plan.capture_rules(snapshot, view, self.operation.budget()).map_err(|_| StageError::Invalid("memory-config".into()))?;
        }
        Ok(())
    }
    fn plan_summary(&mut self, snapshot: &PreparationSnapshot, names: &Names, renamed: Option<&str>) -> Result<(), OwnerError> {
        if self.memory.is_some() { return Ok(()); }
        let host = self.host.as_ref().ok_or_else(|| StageError::Invalid("memory-config".into()))?;
        // Reservation admitted this plan from the same records.
        let invalid = |_| StageError::Invalid("memory-config".into());
        let db = effective_settings(snapshot).map_err(invalid)?;
        let mut plan = aux_request::resolve_summary(snapshot, &db, host.user_agent()).map_err(invalid)?;
        if let Some(character) = renamed { plan.set_template_names(character, &names.user_name); }
        let budget = self.operation.budget();
        let mut config = AuxConfig::new(&Text::from_str(&names.user_name, budget)?, plan, budget)?;
        if let Some(limit) = super::memory::experimental_summary_rate(snapshot, &db) {
            config.rate = Some(TaskRate::new(limit, budget)?);
        }
        self.memory = Some(config);
        Ok(())
    }
    // Each effect has its own mode and streaming setting. Keep this plan out of the memory summary slot.
    fn trigger_config(&self, snapshot: &PreparationSnapshot, names: &Names, renamed: Option<&str>, request: &risunest_ir::stage::SubRequest, view: RequestView)
        -> Result<AuxConfig, StageError> {
        let invalid = || StageError::Invalid("trigger-llm-config".into());
        let budget = self.operation.budget();
        let Some(Value::Bool(streaming)) = request.options.get(b"useStreaming", budget)? else { return Err(invalid()); };
        let host = self.host.as_ref().ok_or_else(invalid)?;
        let db = effective_settings(snapshot).map_err(|_| invalid())?;
        let mut plan = super::triggers::llm_plan(snapshot, &db, &request.mode, *streaming, host.user_agent()).map_err(|_| invalid())?;
        if let Some(character) = renamed { plan.set_template_names(character, &names.user_name); }
        plan.capture_rules(snapshot, view, budget).map_err(|_| invalid())?;
        AuxConfig::new(&Text::from_str(&names.user_name, budget)?, plan, budget)
    }
    fn reserve(operation: &Operation) -> Result<Charge, Failure> {
        let bytes = size_of::<Self>().checked_add(size_of::<Work>().max(size_of::<CompletionValue>()))
            .and_then(|bytes| bytes.checked_add(size_of::<(PreparationSnapshot, Names)>()))
            .ok_or_else(http::limit)?;
        Ok(operation.budget().reserve_owned(bytes)?)
    }
}

struct Abandonment { operation: Operation, armed: bool }
impl Drop for Abandonment {
    fn drop(&mut self) { if self.armed { self.operation.cancel().cancel_as(CancelOrigin::Owner); } }
}

pub(super) enum FailureState {
    Task(StepOutput),
    Core(MachineCore),
    Progress(CoreYield),
    Work(Work),
    Prepared { snapshot: PreparationSnapshot, attempt: PreparationAttempt },
    Raw(RawMachineCompletion),
    None,
}

pub(super) enum CompletionValue {
    Prepared { snapshot: PreparationSnapshot, attempt: PreparationAttempt },
    Raw(RawMachineCompletion),
    Failed { error: OwnerError, state: FailureState },
}

pub(super) struct Completion {
    pub(super) value: CompletionValue,
    charge: Charge,
    pub(super) operation: Operation,
}

pub(super) struct PreparationRetention {
    _charge: Charge,
    operation: Operation,
}

impl PreparationRetention {
    #[cfg(test)]
    pub(super) fn budget(&self) -> Budget { self.operation.budget().clone() }
}

impl Completion {
    pub(super) fn into_parts(self) -> (CompletionValue, PreparationRetention) {
        let Self { value, charge, operation } = self;
        (value, PreparationRetention { _charge: charge, operation })
    }
    fn failed(error: OwnerError, state: FailureState, resources: Resources) -> Self {
        resources.operation.cancel().cancel_as(CancelOrigin::Owner);
        let Resources { executor, memory, charge, operation, .. } = resources;
        drop(executor); drop(memory);
        Self { value: CompletionValue::Failed { error, state }, charge, operation }
    }
    fn finished(value: CompletionValue, resources: Resources) -> Self {
        if let Err(error) = resources.operation.check() {
            let state = match value {
                CompletionValue::Prepared { snapshot, attempt } => FailureState::Prepared { snapshot, attempt },
                CompletionValue::Raw(raw) => FailureState::Raw(raw),
                CompletionValue::Failed { state, .. } => state,
            };
            return Self::failed(error.into(), state, resources);
        }
        let Resources { executor, memory, charge, operation, .. } = resources;
        drop(executor); drop(memory);
        Self { value, charge, operation }
    }
}

/// Ends once the page that started the send is gone, which can happen before owner registration or while the provider has
/// yet to answer.
async fn page_closed(page: Option<(aux_request::BanUpdates, Arc<AtomicBool>)>) {
    let Some((mut updates, reset)) = page else { return std::future::pending().await };
    let closed = async { while updates.changed().await.is_ok() {} };
    tokio::pin!(closed);
    // The supervisor closes the channel to wake a stalled call. Check the flag before polling a faster retry.
    std::future::poll_fn(|cx| {
        if reset.load(std::sync::atomic::Ordering::Acquire) { std::task::Poll::Ready(()) }
        else { std::future::Future::poll(closed.as_mut(), cx) }
    }).await
}

/// A summary enabled after reservation must not wait on a main-only pump.
fn serves_summaries(snapshot: &PreparationSnapshot, preview: bool) -> bool {
    snapshot.host.as_ref().is_some_and(|host| host.page_calls || host.has_edit_process() || (preview && host.needs_aux_exchange()))
}

async fn aux_call(request: &risunest_ir::stage::SubRequest, config: &mut AuxConfig, schema: Option<&mut RequestSchema>, transport: TransportLimits,
    operation: &Operation, stop: Option<&Cancellation>, v3_queued: Option<(usize, &mut HypaQueue)>, plugin_port: Option<&HostPort>, host: Option<&OwnerHost>,
    page_lost: Option<&(dyn Fn() + Send + Sync)>) -> Result<HostReply, OwnerError> {
    #[cfg(test)]
    if let Some(url) = host.and_then(|host| host.openai_test_url.as_deref()) { config.plan.set_openai_test_url(url); }
    let port_bytes = if plugin_port.is_some() { http::arc_bytes::<HostPort>()? } else { 0 };
    let controls = http::arc_bytes::<AtomicBool>()?.checked_add(http::arc_bytes::<AtomicU8>()?)
        .and_then(|bytes| bytes.checked_add(http::arc_bytes::<tokio::sync::Notify>().ok()?))
        .and_then(|bytes| bytes.checked_add(port_bytes))
        .and_then(|bytes| bytes.checked_add(size_of::<AuxContext<'_>>())).ok_or_else(http::limit)?;
    let _io_charge = operation.budget().reserve_owned(controls)?;
    let page = host.and_then(|host| host.ban_updates.as_ref());
    let reset = || page.is_some_and(|(_, reset)| reset.load(std::sync::atomic::Ordering::Acquire));
    let updates = page.map(|(receiver, _)| receiver);
    let page_closed = page_closed(page.cloned());
    tokio::pin!(page_closed);
    let hypa_v3 = v3_queued.is_some();
    if let (Some(rate), Some((queued, queue))) = (config.rate.as_mut(), v3_queued) {
        tokio::select! { biased;
            _ = &mut page_closed => {
                if let Some(lost) = page_lost { lost(); }
                operation.check()?;
                return Ok(HostReply::Cancelled);
            }
            started = rate.start(operation, stop) => {
                if !started? { return Ok(HostReply::Cancelled); }
            }
        }
        queue.show(host, HypaProgress::Summary(queued));
    }
    let io = Cancellation::new();
    let context = AuxContext { limits: transport, budget: operation.budget(), user_name: &config.user_name, character_name: None,
        hypa_v3, plugin_port: plugin_port.map(|port| Arc::new(port.preparing())) };
    let mut pending = Box::pin(aux_request::run_preparation(&mut config.plan, request, context, &io, updates.cloned(), schema));
    let (mut hard, mut soft) = (false, stop.is_some_and(Cancellation::is_cancelled));
    if soft { io.cancel_as(CancelOrigin::Caller); }
    loop {
        tokio::select! { biased;
            _ = operation.cancel().cancelled(), if !hard => { hard = true; io.cancel_as(CancelOrigin::Owner); }
            _ = &mut page_closed, if !hard => {
                if let Some(lost) = page_lost { lost(); }
                hard = true;
                io.cancel_as(CancelOrigin::Owner);
            }
            // Polled before the Stop, so that an answer that is complete by then is kept.
            reply = &mut pending => {
                if !hard && (reset() || updates.is_some_and(|receiver| receiver.has_changed().is_err())) {
                    if let Some(lost) = page_lost { lost(); }
                }
                operation.check()?;
                // A summary that arrived with the Stop is kept. The next request then observes the Stop.
                if hypa_v3 && stop.is_some_and(Cancellation::is_cancelled) && !matches!(reply, Ok(HostReply::Llm(Ok(_)))) {
                    return Ok(HostReply::Cancelled);
                }
                return reply.map_err(Into::into);
            }
            _ = async { match stop { Some(stop) => stop.cancelled().await, None => std::future::pending().await } }, if !soft => {
                soft = true; io.cancel_as(CancelOrigin::Caller);
            }
        }
    }
}

/// The model request of a script. A user Stop of the send does not reach it.
pub(super) async fn script_request(request: &risunest_ir::stage::SubRequest, config: &mut AuxConfig, transport: TransportLimits,
    operation: &Operation, port: Option<&HostPort>, host: &OwnerHost, lost: Option<&(dyn Fn() + Send + Sync)>) -> Result<HostReply, OwnerError> { let _span = risunest_ir::wait_span!("prep.script_request");
    let port = port.filter(|_| config.plan.uses_plugin_port());
    aux_call(request, config, None, transport, operation, None, None, port, Some(host), lost).await
}

/// `Memory` is the caller a user Stop interrupts, and the page finishes the others' work.
pub(super) enum EmbeddingCaller { Memory, Trigger, Lua, Tool, Emotion }
pub(super) const EMBEDDING_PAGE_LOST: &str = "Local embedding host is unavailable.";

pub(super) async fn embedding_call(request: EmbedRequest, port: Option<&HostPort>, operation: &Operation, stop: Option<&Cancellation>,
    caller: EmbeddingCaller) -> Result<HostReply, OwnerError> {
    let budget = operation.budget();
    let failed = |message: &str| -> Result<HostReply, OwnerError> { Ok(HostReply::Failed { message: Text::from_str(message, budget)? }) };
    if stop.is_some_and(Cancellation::is_cancelled) { return Ok(HostReply::Cancelled); }
    // Page-dependent work must distinguish an inference error from losing its host.
    let unavailable = || match caller {
        EmbeddingCaller::Lua | EmbeddingCaller::Tool | EmbeddingCaller::Emotion => Err(StageError::Cancelled.into()),
        _ => failed(EMBEDDING_PAGE_LOST),
    };
    let Some(port) = port else { return unavailable(); };
    let phase = match caller {
        // Both use a document-bound port that watches for loss of the page during inference.
        EmbeddingCaller::Tool | EmbeddingCaller::Emotion => EmbeddingPhase::Tool,
        _ => EmbeddingPhase::Preparation { finish_on_stop: !matches!(caller, EmbeddingCaller::Memory) },
    };

    let controls = http::arc_bytes::<AtomicBool>()?.checked_add(http::arc_bytes::<AtomicU8>()?)
        .and_then(|bytes| bytes.checked_add(http::arc_bytes::<tokio::sync::Notify>().ok()?)).ok_or_else(http::limit)?;
    let _charge = budget.reserve_owned(controls)?;
    let io = Cancellation::new();
    let pending = port.call(HostCall::Embed { model: request.model, texts: request.texts, phase }, &io, budget);
    tokio::pin!(pending);
    let reply = tokio::select! { biased;
        _ = operation.cancel().cancelled() => { io.cancel_as(CancelOrigin::Owner); pending.await }
        _ = async { match stop { Some(stop) => stop.cancelled().await, None => std::future::pending().await } } => {
            io.cancel_as(CancelOrigin::Caller);
            pending.await
        }
        reply = &mut pending => reply,
    };
    operation.check()?;
    if stop.is_some_and(Cancellation::is_cancelled) { return Ok(HostReply::Cancelled); }
    match reply {
        HostAnswer::Value(value) => Ok(HostReply::Value(value)),
        HostAnswer::Failed { message } => Ok(HostReply::Failed { message }),
        HostAnswer::Lost | HostAnswer::Cancelled => unavailable(),
        HostAnswer::Limit | HostAnswer::RequestLimit => failed("Local embedding exchange exceeded its size limit."),
        HostAnswer::Unchanged | HostAnswer::Fallback { .. } | HostAnswer::Invalid => failed("Invalid local embedding response."),
    }
}

async fn local_summary(text: Text, port: Option<&HostPort>, operation: &Operation, lost: Option<&(dyn Fn() + Send + Sync)>)
    -> Result<HostReply, OwnerError> {
    // A reached Supa or V2 batch finishes on Stop. Only hard cancellation interrupts this call.
    let budget = operation.budget();
    let Some(port) = port else {
        return Ok(HostReply::Failed { message: Text::from_str("Error: Local summary host is unavailable.", budget)? });
    };
    let answer = port.call(HostCall::LocalSummary(text), operation.cancel(), budget).await;
    operation.check()?;
    let message = match answer {
        HostAnswer::Value(Value::Text(text)) => return Ok(HostReply::Value(Value::Text(text))),
        HostAnswer::Failed { message } => message,
        HostAnswer::Lost | HostAnswer::Cancelled => {
            // HypaV2 may skip a failed batch, but a lost document must end the entire preparation.
            if let Some(lost) = lost { lost(); }
            return Err(StageError::Cancelled.into());
        }
        HostAnswer::Limit | HostAnswer::RequestLimit => Text::from_str("DistilBART exchange exceeded its size limit.", budget)?,
        _ => Text::from_str("Invalid DistilBART response.", budget)?,
    };
    Ok(HostReply::Failed { message })
}

/// The cause a plugin call ended by Stop records; the preparation then settles as that Stop.
pub(super) const PLUGIN_STOPPED: &str = "stopped";
const PLUGIN_LOST: &str = "Plugin sandbox terminated";

/// One `editprocess` chain over `text` in the WebView. The second value is the cause of a failed call and whether the
/// reply's message is shown.
async fn plugin_call(text: Text, port: Option<&HostPort>, operation: &Operation, stop: Option<&Cancellation>)
    -> Result<(HostReply, Option<(&'static str, bool)>), OwnerError> {
    let budget = operation.budget();
    let failed = |message: &str, cause: &'static str, shown: bool| -> Result<(HostReply, Option<(&'static str, bool)>), OwnerError> {
        Ok((HostReply::Failed { message: Text::from_str(message, budget)? }, Some((cause, shown))))
    };
    if stop.is_some_and(Cancellation::is_cancelled) { return Ok((HostReply::Cancelled, Some((PLUGIN_STOPPED, false)))); }
    let Some(port) = port else { return failed(PLUGIN_LOST, "lost", true); };

    let controls = http::arc_bytes::<AtomicBool>()?.checked_add(http::arc_bytes::<AtomicU8>()?)
        .and_then(|bytes| bytes.checked_add(http::arc_bytes::<tokio::sync::Notify>().ok()?)).ok_or_else(http::limit)?;
    let _charge = budget.reserve_owned(controls)?;
    let io = Cancellation::new();
    let pending = port.call(HostCall::Script { mode: Text::from_str("editprocess", budget)?, text }, &io, budget);
    tokio::pin!(pending);
    // Stop ends the wait at once: the WebView stops waiting for the function and drops what it returns later.
    let reply = tokio::select! { biased;
        _ = operation.cancel().cancelled() => { io.cancel_as(CancelOrigin::Owner); pending.await }
        _ = async { match stop { Some(stop) => stop.cancelled().await, None => std::future::pending().await } } => {
            io.cancel_as(CancelOrigin::Caller);
            pending.await
        }
        reply = &mut pending => reply,
    };
    operation.check()?;
    if stop.is_some_and(Cancellation::is_cancelled) { return Ok((HostReply::Cancelled, Some((PLUGIN_STOPPED, false)))); }
    match reply {
        HostAnswer::Unchanged => Ok((HostReply::Value(Value::Undefined), None)),
        HostAnswer::Value(value) => Ok((HostReply::Value(value), None)),
        HostAnswer::Failed { message } => Ok((HostReply::Failed { message }, Some(("thrown", true)))),
        HostAnswer::Lost | HostAnswer::Cancelled => failed(PLUGIN_LOST, "lost", true),
        HostAnswer::Limit | HostAnswer::RequestLimit => failed("plugin-limit", "limit", false),
        HostAnswer::Fallback { .. } | HostAnswer::Invalid => failed("plugin-result", "result", false),
    }
}

/// One dialog or image call of the page. A user Stop leaves it waiting, as TS keeps awaiting the dialog; a hard stop, or a
/// document change that loses the call, ends the send cancelled.
pub(super) async fn page_call(call: PageCall, character: Option<&serde_json::Value>, port: Option<&HostPort>, operation: &Operation, lost: Option<&(dyn Fn() + Send + Sync)>)
    -> Result<HostReply, OwnerError> {
    let budget = operation.budget();
    let gone = || -> Result<HostReply, OwnerError> {
        if let Some(lost) = lost { lost(); }
        Err(StageError::Cancelled.into())
    };
    let Some(port) = port else { return gone(); };
    let controls = http::arc_bytes::<AtomicBool>()?.checked_add(http::arc_bytes::<AtomicU8>()?)
        .and_then(|bytes| bytes.checked_add(http::arc_bytes::<tokio::sync::Notify>().ok()?)).ok_or_else(http::limit)?;
    let _charge = budget.reserve_owned(controls)?;
    let io = Cancellation::new();
    let pending = trigger_page_call(port, HostCall::page(call, character, budget)?, &io, budget);
    tokio::pin!(pending);
    let reply = tokio::select! { biased;
        _ = operation.cancel().cancelled() => { io.cancel_as(CancelOrigin::Owner); pending.await }
        reply = &mut pending => reply,
    };
    operation.check()?;
    match reply {
        Err(StageError::Cancelled) => gone(),
        result => result.map_err(OwnerError::Stage),
    }
}

pub(super) async fn trigger_page_call(port: &HostPort, call: HostCall, cancel: &Cancellation, budget: &Budget)
    -> Result<HostReply, StageError> {
    match port.call(call, cancel, budget).await {
        HostAnswer::Unchanged => Ok(HostReply::Value(Value::Undefined)),
        HostAnswer::Value(value) => Ok(HostReply::Value(value)),
        HostAnswer::Failed { message } => Ok(HostReply::Failed { message }),
        HostAnswer::Lost | HostAnswer::Cancelled => Err(StageError::Cancelled),
        HostAnswer::Limit | HostAnswer::RequestLimit => Err(StageError::Limit(Cow::Borrowed("page-call"))),
        HostAnswer::Fallback { .. } | HostAnswer::Invalid => Err(StageError::Invalid(Cow::Borrowed("page-call-result"))),
    }
}

/// `sleep(milliseconds)`: a user Stop leaves the timer running as TS does, and a hard stop ends the run.
async fn wait(milliseconds: u32, operation: &Operation) -> Result<HostReply, OwnerError> {
    trigger_wait(milliseconds, operation.cancel(), operation.budget()).await.map_err(Into::into)
}

pub(super) async fn trigger_wait(milliseconds: u32, cancel: &Cancellation, budget: &Budget) -> Result<HostReply, risunest_ir::Error> {
    tokio::select! { biased;
        _ = cancel.cancelled() => {}
        _ = tokio::time::sleep(Duration::from_millis(u64::from(milliseconds))) => {}
    }
    budget.check()?;
    Ok(HostReply::Value(Value::Undefined))
}

pub(super) async fn prepare(snapshot: PreparationSnapshot, mut resources: Resources) -> Completion { let _span = risunest_ir::wait_span!("prep.prepare");
    // A host failure or Stop can end preparation between messages, before finalization.
    let sink = resources.host.as_mut().and_then(OwnerHost::take_process_emotions_sink);
    let limits = resources.host.as_ref().and_then(OwnerHost::regex_limits).unwrap_or_else(|| crate::render_display_regex::run_limits(None));
    let emotions = ProcessEmotions::new(limits);
    let stage = if resources.preview { AdmissionStage::Preview { body: !resources.prompt_only } } else { AdmissionStage::Owned };
    // Boxed, because each caller up to the send's task would hold this state inline and copy it on its stack.
    let completion = Box::pin(drive(Work::Build(snapshot, stage, resources.cache.clone(), emotions.clone()), resources)).await;
    if let Some(sink) = sink {
        let names = emotions.take();
        if !names.is_empty() { sink(names); }
    }
    completion
}

#[cfg(test)]
pub(super) async fn run_core(core: MachineCore, resources: Resources) -> Completion {
    Box::pin(drive(Work::Start(core), resources)).await
}

/// A summary the run already received is paid for. A memory request that cannot run therefore fails only its own call,
/// so that the policy returns what it has; a cancelled operation still ends the machine.
fn failed_memory_call(error: OwnerError, operation: &Operation) -> Result<HostReply, OwnerError> {
    operation.check()?;
    let label = match &error {
        OwnerError::Http(Failure::Limit(name) | Failure::Invalid(name) | Failure::Unsupported(name)) => *name,
        OwnerError::Stage(StageError::Limit(name) | StageError::Invalid(name) | StageError::Unsupported(name)) => name.as_ref(),
        _ => return Err(error),
    };
    Ok(HostReply::Failed { message: Text::from_str(label, operation.budget())? })
}

// A call of a script or trigger that failed by name. The machine ends with it, so the send fails under that name and
// keeps what the effects before it changed. A cancelled call has no name and ends the run.
fn failed_script_call(error: OwnerError, operation: &Operation) -> Result<HostReply, OwnerError> {
    operation.check()?;
    Ok(HostReply::Unsupported(match error {
        OwnerError::Http(Failure::Invalid(name) | Failure::Unsupported(name)) => Cow::Borrowed(name),
        OwnerError::Stage(StageError::Invalid(name) | StageError::History(name) | StageError::Unsupported(name)) => name,
        OwnerError::Http(Failure::Limit(name)) => Cow::Owned(format!("limit:{name}")),
        OwnerError::Stage(StageError::Limit(name)) => Cow::Owned(format!("limit:{name}")),
        error => return Err(error),
    }))
}

// The store calls of a waiting start trigger block.
async fn with_waits<T: Send + 'static>(waits: &mut Option<StartWaits>, context: &mut Option<(PreparationSnapshot, Names)>,
    work: impl FnOnce(&mut StartWaits, &PreparationSnapshot) -> T + Send + 'static) -> Result<Option<T>, OwnerError> { let _span = risunest_ir::wait_span!("prep.with_waits");
    let Some((snapshot, names)) = context.take_if(|_| waits.is_some()) else { return Ok(None) };
    let mut held = waits.take().expect("checked above");
    let work = move || { let value = work(&mut held, &snapshot); (held, snapshot, value) };
    let (held, snapshot, value) = tokio::task::spawn_blocking(work).await.map_err(|_| OwnerError::Join)?;
    (*waits, *context) = (Some(held), Some((snapshot, names)));
    Ok(Some(value))
}

/// Whether TypeScript lets others go on while a start trigger waits for this request. A notice waits for nobody.
fn lets_others_go_on(request: &HostRequest, core: &MachineCore) -> bool {
    match request {
        HostRequest::Page(PageCall::Normal(_) | PageCall::Error(_)) => false,
        HostRequest::Page(_) | HostRequest::Wait { .. } | HostRequest::Llm(_) | HostRequest::Lua { .. } => true,
        HostRequest::Embed(_) | HostRequest::Http(_) => core.waiting_on_trigger_search(),
        _ => false,
    }
}

/// After a wait the start trigger reads what the store holds by then, unless a script has read it already.
async fn go_on(work: &mut Work, waits: &mut Option<StartWaits>, context: &mut Option<(PreparationSnapshot, Names)>, resources: &mut Resources, read: bool)
    -> Result<(), OwnerError> {
    let (Work::Resume { core, .. } | Work::ResumeEmbedding { core, .. } | Work::ResumeHttp { core, .. }) = work else { return Ok(()) };
    let budget = resources.operation.budget().clone();
    if read {
        let budget = budget.clone();
        with_waits(waits, context, move |waits, snapshot| waits.read(&[], true, snapshot, &budget).map(drop)).await?.transpose()?;
    }
    let (Some(waits), Some((snapshot, _))) = (waits, context) else { return Ok(()) };
    let (stored, changed) = waits.settle(snapshot, &budget)?;
    resources.lua.outdate(&changed);
    let beside = super::wait_reads::beside_trigger(&changed);
    if !beside.is_empty() { resources.lua.observe(&beside, &budget)?; }
    Ok(core.observe(stored, changed, &budget)?)
}

async fn drive(mut work: Work, mut resources: Resources) -> Completion {
    let page = resources.plugin_port.as_deref().map(HostPort::preparing);
    let mut context = None;
    let mut hypa_queue = HypaQueue::default();
    let mut embedding_rate = None;
    let mut summaries: Option<SummaryBatch> = None;
    // Subrequests render before the preparation writes have been collected into a record plan.
    let mut renamed = None;
    let mut waits = None;
    let mut abandonment = Abandonment { operation: resources.operation.clone(), armed: true };
    loop {
        #[cfg(test)]
        if let Some(mut gate) = tests::take_step_gate(resources.operation.cancel(), 1) { gate.admission(resources.operation.budget()).await; }
        let task = match StepTask::new(work, &resources.operation) {
            Ok(task) => task,
            Err(TaskRejection { work, error }) => return Completion::failed(error.into(), FailureState::Work(work), resources),
        };
        let queued = std::time::Instant::now();
        let handle = tokio::task::spawn_blocking(move || {
            drop(risunest_ir::spans::Wait::since("queue", queued));
            let _span = risunest_ir::span!("step");
            task.run()
        });
        #[cfg(test)]
        if let Some(mut gate) = tests::take_step_gate(resources.operation.cancel(), 2) { gate.before(resources.operation.budget()); }
        let output = match settle_step(handle, &resources.operation).await {
            SettledStep::Finished(output) => output,
            SettledStep::Stopped { output, error } => return Completion::failed(error, output.map_or(FailureState::None, FailureState::Task), resources),
        };
        let StepOutput { value, charge, operation } = output;
        let progress = match value {
            TaskValue::Built { snapshot, start } => match start {
                Ok(prepare::OwnedStart { names, budget: _, progress }) => {
                    waits = match resources.start_store.take().map(|store| StartWaits::new(store, &snapshot, resources.operation.budget())).transpose() {
                        Ok(waits) => waits,
                        Err(error) => return Completion::failed(error.into(), FailureState::None, resources),
                    };
                    context = Some((snapshot, names));
                    progress
                }
                Err(error) => {
                    abandonment.armed = false;
                    return Completion::finished(CompletionValue::Prepared { snapshot, attempt: PreparationAttempt {
                        result: Err(error), variables: Default::default(), preview_history: None, #[cfg(test)] process_emotions: Vec::new(),
                        stoppable_embedding_failure: false, dynamic_assets: false } }, resources);
                }
            },
            TaskValue::Core(progress) => progress,
            TaskValue::Http { executor, result } => {
                resources.executor = Some(executor);
                match result {
                    HttpResume::Rejected { core, error } => return Completion::failed(error.into(), FailureState::Core(core), resources),
                    HttpResume::Resumed { progress, outer: Ok(()) } => progress,
                    HttpResume::Resumed { progress, outer: Err(error) } => return Completion::failed(error.into(), FailureState::Progress(progress), resources),
                }
            }
            TaskValue::Finalized { snapshot, attempt } => {
                abandonment.armed = false;
                return Completion::finished(CompletionValue::Prepared { snapshot, attempt }, resources);
            }
            TaskValue::Rejected { work, error } => {
                return Completion::failed(error.into(), FailureState::Work(work), resources);
            }
        };
        if let Some(redraw) = resources.host.as_ref().and_then(|host| host.redraw.as_ref()) {
            for row in progress.take_redraws() { redraw(row); }
        }
        if !matches!(&progress, CoreYield::NeedsHost { core, .. } if core.queued_hypa_v3().is_some()) {
            hypa_queue.close();
        }
        if !matches!(&progress, CoreYield::NeedsHost { request: HostRequest::LlmNext, .. }) {
            if let Some(batch) = summaries.take() { resources.memory = batch.close().await; }
        }
        match progress {
            CoreYield::Done(mut raw) => {
                drop(charge); drop(operation);
                if let Some((snapshot, names)) = context.take() {
                    // Prompt preview returns before the provider resolves token bias.
                    if resources.prompt_only {
                        if let Ok(risunest_prompt::machine::PromptOutcome::Ready(output)) = &mut raw.outcome { output.biases.clear(); }
                    }
                    let prepared_inlays = page.as_ref().map(HostPort::prepared_inlays).unwrap_or_default();
                    let preview_body = resources.preview && !resources.prompt_only;
                    work = Work::Finalize { raw, snapshot, names, prepared_inlays, preview_body };
                    continue;
                }
                abandonment.armed = false;
                return Completion::finished(CompletionValue::Raw(raw), resources);
            }
            CoreYield::NeedsHost { mut core, request } => {
                // The operation is sequential: no machine task runs while this one host request is pending.
                if let Err(error) = resources.operation.check() {
                    return Completion::failed(error.into(), FailureState::Core(core), resources);
                }
                let waiting = core.trigger_wait().filter(|_| waits.is_some() && lets_others_go_on(&request, &core));
                let (waits_for_others, script) = (waiting.is_some(), matches!(&request, HostRequest::Lua { .. }));
                let listener = matches!(&request, HostRequest::Lua { mode: LuaMode::EditRequest, .. });
                if let (Some(mut waiting), Some(held)) = (waiting, &mut waits) {
                    let writes = std::mem::take(&mut waiting.writes);
                    held.begin(waiting);
                    if script { held.call(writes, listener); }
                    else if !writes.is_empty() {
                        if let Err(error) = with_waits(&mut waits, &mut context, move |waits, snapshot| waits.keep(&writes, snapshot)).await {
                            return Completion::failed(error, FailureState::Core(core), resources);
                        }
                    }
                }
                #[cfg(test)]
                let request = match (request, resources.host.as_ref().and_then(|host| host.stage_summaries)) {
                    (HostRequest::LlmBatch(requests), Some(stage)) => HostRequest::LlmStagedBatch(stage(requests)),
                    (request, _) => request,
                };
                let _host = risunest_ir::wait_span!(match &request {
                    HostRequest::Lua { .. } => "host.lua", HostRequest::Inlay(_) => "host.inlay", HostRequest::Http(_) => "host.http",
                    HostRequest::Page(_) => "host.page", HostRequest::Embed(_) => "host.embed", _ => "host.other" });
                match request {
                    HostRequest::Inlay(request) if context.is_some() => {
                        let (snapshot, _) = context.as_ref().unwrap();
                        let reader = resources.host.as_ref().and_then(|host| host.inlays.as_ref());
                        match super::inlay_read::answer(request, snapshot, core.image_input, reader, resources.plugin_port.as_deref(),
                            &resources.operation, resources.stop.as_ref(), resources.page_lost.as_deref()).await {
                            Ok(reply) => {
                                if matches!(reply, HostReply::Cancelled) { core.inlay_stopped(); }
                                work = Work::Resume { core, reply };
                            }
                            // Resume the suspended machine so it returns the start trigger's already produced writes.
                            Err(OwnerError::Stage(StageError::Limit(label))) => {
                                core.inlay_limit(label);
                                work = Work::Resume { core, reply: HostReply::Cancelled };
                            }
                            Err(error) => return Completion::failed(error, FailureState::Core(core), resources),
                        }
                    }
                    HostRequest::Embed(request) if core.waiting_on_local_embedding() && context.is_some() => {
                        // Hanurai, legacy Hypa, HypaV2 and trigger searches finish inference after a user Stop, while
                        // HypaV3 can interrupt this dependency. The call tells the page, whose own rule is the one of the
                        // settings at reservation. Renderer loss and hard cancellation still close the port.
                        let interrupts = core.waiting_on_hypa_v3_embedding();
                        let stop = resources.stop.as_ref().filter(|_| interrupts);
                        if let Some(queued) = core.queued_hypa_v3().filter(|_| interrupts
                            && !stop.is_some_and(Cancellation::is_cancelled)) {
                            hypa_queue.show(resources.host.as_ref(), HypaProgress::Similarity(queued));
                        }
                        let caller = if interrupts { EmbeddingCaller::Memory } else { EmbeddingCaller::Trigger };
                        let reply = embedding_call(request, resources.embedding_port.as_deref(), &resources.operation, stop, caller).await;
                        match reply.or_else(|error| failed_memory_call(error, &resources.operation)) {
                            Ok(reply) => work = Work::ResumeEmbedding { core, reply, stop: stop.cloned() },
                            Err(error) => return Completion::failed(error, FailureState::Core(core), resources),
                        }
                    }
                    HostRequest::LocalChat { model, messages } if core.waiting_on_hypa_v3_summary() && context.is_some() => {
                        let stop = resources.stop.as_ref();
                        if let Some(queued) = core.queued_hypa_v3().filter(|_| !stop.is_some_and(Cancellation::is_cancelled)) {
                            hypa_queue.show(resources.host.as_ref(), HypaProgress::Summary(queued));
                        }
                        let reply = local_chat(model, messages, resources.embedding_port.as_deref(), &resources.operation, stop).await;
                        match reply.or_else(|error| failed_memory_call(error, &resources.operation)) {
                            Ok(reply) => work = Work::Resume { core, reply },
                            Err(error) => return Completion::failed(error, FailureState::Core(core), resources),
                        }
                    }
                    HostRequest::LocalSummary { text } if core.waiting_on_summary() && !core.waiting_on_hypa_v3_summary()
                        && context.is_some() => {
                        let reply = local_summary(text, resources.embedding_port.as_deref(), &resources.operation, resources.page_lost.as_deref()).await;
                        match reply.or_else(|error| failed_memory_call(error, &resources.operation)) {
                            Ok(reply) => work = Work::Resume { core, reply },
                            Err(error) => return Completion::failed(error, FailureState::Core(core), resources),
                        }
                    }
                    HostRequest::Http(request) if resources.host.is_none() && resources.executor.is_some()
                        || resources.host.is_some() && (core.waiting_on_memory_http() || core.waiting_on_count()) => {
                        let mut executor = match resources.memory_http() {
                            Ok(executor) => executor,
                            Err(error) => return Completion::failed(error.into(), FailureState::Core(core), resources),
                        };
                        let stop = resources.stop.as_ref().filter(|_| resources.host.is_none() || core.waiting_on_hypa_v3_embedding());
                        if let Some(queued) = core.queued_hypa_v3().filter(|_| core.waiting_on_hypa_v3_embedding()) {
                            let started = async {
                                if embedding_rate.is_none() {
                                    let invalid = || StageError::Invalid("memory-config".into());
                                    let (snapshot, _) = context.as_ref().ok_or_else(invalid)?;
                                    let db = effective_settings(snapshot).map_err(|_| invalid())?;
                                    let limit = super::memory::experimental_embedding_rate(snapshot, &db).ok_or_else(invalid)?;
                                    embedding_rate = Some(TaskRate::new(limit, resources.operation.budget())?);
                                }
                                embedding_rate.as_mut().unwrap().start(&resources.operation, stop).await
                            }.await;
                            match started {
                                Ok(true) => hypa_queue.show(resources.host.as_ref(), HypaProgress::Similarity(queued)),
                                Ok(false) => {
                                    resources.executor = Some(executor);
                                    work = Work::Resume { core, reply: HostReply::Cancelled };
                                    continue;
                                }
                                Err(error) => return Completion::failed(error, FailureState::Core(core), resources),
                            }
                        }
                        let named = core.waiting_on_memory_http() || core.waiting_on_count();
                        match executor.execute(request, stop).await.map_err(OwnerError::from) {
                            Ok(reply) => work = Work::ResumeHttp { core, executor, reply },
                            Err(error) => {
                                // The executor ended with its failed exchange, so the next request opens another.
                                drop(executor);
                                match if named { failed_memory_call(error, &resources.operation) } else { Err(error) } {
                                    Ok(reply) => work = Work::Resume { core, reply },
                                    Err(error) => return Completion::failed(error, FailureState::Core(core), resources),
                                }
                            }
                        }
                    }
                    request @ (HostRequest::LlmBatch(_) | HostRequest::LlmStagedBatch(_) | HostRequest::LlmNext) if resources.host.is_some()
                        && core.waiting_on_hypa_v3_summary() && context.is_some() => {
                        let (snapshot, names) = context.as_ref().unwrap();
                        let batch = match (request, summaries.take()) {
                            (HostRequest::LlmNext, Some(batch)) => Ok(batch),
                            (request, _) => SummaryBatch::new(request, core.request_view().writes, snapshot, &mut resources),
                        };
                        let mut batch = match batch {
                            Ok(batch) => batch,
                            Err(error) => return Completion::failed(error, FailureState::Core(core), resources),
                        };
                        match batch.next(&mut resources, snapshot, names, renamed.as_deref(), &mut hypa_queue).await {
                            Ok(reply) => {
                                summaries = Some(batch);
                                work = Work::Resume { core, reply };
                            }
                            Err(error) => {
                                batch.close().await;
                                return Completion::failed(error, FailureState::Core(core), resources);
                            }
                        }
                    }
                    HostRequest::Llm(request) if resources.host.is_none() && resources.memory.is_some()
                        || resources.host.is_some() && core.waiting_on_summary() && context.is_some() => {
                        let summary_port = if let Some((snapshot, names)) = context.as_ref() {
                            if let Err(error) = resources.capture_summary(snapshot, names, renamed.as_deref(), core.request_view()) {
                                return Completion::failed(error, FailureState::Core(core), resources);
                            }
                            resources.plugin_port.as_deref().filter(|_| serves_summaries(snapshot, resources.preview))
                        } else { None };
                        let v3_queued = core.waiting_on_hypa_v3_summary().then(|| core.queued_hypa_v3().unwrap_or_default());
                        let stop = resources.stop.as_ref().filter(|_| v3_queued.is_some() || resources.host.is_none());
                        let config = resources.memory.as_mut().unwrap();
                        let reply = aux_call(&request, config, core.auxiliary_schema(), resources.transport,
                            &resources.operation, stop, v3_queued.map(|queued| (queued, &mut hypa_queue)),
                            summary_port, resources.host.as_ref(), resources.page_lost.as_deref()).await;
                        if v3_queued == Some(0) { config.rate = None; }
                        match reply.or_else(|error| failed_memory_call(error, &resources.operation)) {
                            Ok(reply) => work = Work::Resume { core, reply },
                            Err(error) => return Completion::failed(error, FailureState::Core(core), resources),
                        }
                    }
                    HostRequest::Llm(request) if resources.host.is_some() && context.is_some() && !core.waiting_on_summary() => {
                        let (snapshot, names) = context.as_ref().unwrap();
                        // Start triggers pass no abort signal. A user Stop keeps their writes, a hard stop cancels the call.
                        let result = match resources.trigger_config(snapshot, names, renamed.as_deref(), &request, core.request_view()) {
                            Ok(mut config) => {
                                let port = resources.plugin_port.as_deref().filter(|_| config.plan.uses_plugin_port());
                                aux_call(&request, &mut config, core.auxiliary_schema(), resources.transport, &resources.operation,
                                    None, None, port, resources.host.as_ref(), resources.page_lost.as_deref()).await
                            }
                            Err(error) => Err(error.into()),
                        };
                        match result {
                            Ok(reply) => {
                                core.served_trigger_llm(&reply);
                                work = Work::Resume { core, reply };
                            }
                            Err(OwnerError::Stage(StageError::Limit(_))) => {
                                core.trigger_llm_limit();
                                work = Work::Resume { core, reply: HostReply::Cancelled };
                            }
                            Err(error) => match failed_script_call(error, &resources.operation) {
                                Ok(reply) => work = Work::Resume { core, reply },
                                Err(error) => return Completion::failed(error, FailureState::Core(core), resources),
                            },
                        }
                    }
                    // The wait for the Lua thread blocks, so it runs where the machine steps run; a stop is observed once
                    // the call returns.
                    mut request @ HostRequest::Lua { .. } if context.is_some() => {
                        core.seed_lua(&mut resources.lua);
                        if let (Some(waits), HostRequest::Lua { view, .. }) = (&mut waits, &mut request) {
                            let late = if waits_for_others && !listener { Vec::new() } else { waits.late() };
                            let budget = resources.operation.budget();
                            let read = if late.is_empty() { Ok(()) } else { resources.lua.observe(&late.iter().collect::<Vec<_>>(), budget) };
                            if let Err(error) = read.and_then(|()| waits.show(view, budget)) {
                                return Completion::failed(error.into(), FailureState::Core(core), resources);
                            }
                        }
                        let (snapshot, names) = context.take().unwrap();
                        let mut reads = waits.take();
                        let (mut records, operation) = (std::mem::take(&mut resources.lua), resources.operation.clone());
                        let notice = resources.host.as_ref().and_then(OwnerHost::request_listener_notice);
                        let lua_request = resources.host.as_ref().and_then(|host| host.lua_request.clone());
                        let redraw = resources.host.as_ref().and_then(|host| host.redraw.clone());
                        let module_lua = core.module_lua.clone();
                        let (host, plugin_port) = (resources.host.clone(), resources.plugin_port.clone());
                        let (port, lost) = (page.clone(), resources.page_lost.clone());
                        let (embedding, cache, transport) = (resources.embedding_port.clone(), resources.cache.clone(), resources.transport);
                        let run = move || {
                            let models = host.as_ref().map(|host| ModelHost { host, port: plugin_port.as_deref(), lost: lost.as_deref() });
                            let services = lua_admission::Services { snapshot: &snapshot, budget: operation.budget(), cancel: operation.cancel(), models,
                                page: port.as_ref(), page_gone: false, request: lua_request.as_ref(), embedding: embedding.as_deref(), cache: cache.as_ref(), transport,
                                redraw: redraw.as_ref() };
                            let mut answer = lua_admission::answer(request, &snapshot, &mut records, module_lua.as_slice(), operation.budget(), notice,
                                &mut |call| match &mut reads {
                                    Some(reads) => reads.serve(call, &snapshot, operation.budget(), |call| services.serve(call)),
                                    None => services.serve(call),
                                });
                            if let (Some(reads), Ok((reply, _))) = (&mut reads, &mut answer) { reads.finish(reply); }
                            if matches!(answer, Err(StageError::Cancelled)) && !operation.cancel().is_cancelled() {
                                if let Some(lost) = &lost { lost(); }
                            }
                            (snapshot, names, records, reads, answer)
                        };
                        #[cfg(test)]
                        let run = {
                            // Task locals do not cross the blocking boundary.
                            let origin = http::OPENAI_MEMORY_LOOPBACK.try_with(Clone::clone).ok();
                            move || match origin {
                                Some(origin) => http::OPENAI_MEMORY_LOOPBACK.sync_scope(origin, run),
                                None => run(),
                            }
                        };
                        let handle = tokio::task::spawn_blocking(run);
                        let Ok((snapshot, names, records, reads, answer)) = handle.await else {
                            return Completion::failed(OwnerError::Join, FailureState::Core(core), resources);
                        };
                        context = Some((snapshot, names));
                        waits = reads;
                        resources.lua = records;
                        if let Err(error) = resources.operation.check() {
                            return Completion::failed(error.into(), FailureState::Core(core), resources);
                        }
                        match answer {
                            Ok((reply, ran)) => {
                                if let HostReply::Lua(lua) = &reply {
                                    if let Some(name) = lua.effects.iter().rev().find_map(|effect| match effect {
                                        risunest_ir::stage::Effect::CharacterField { field, value } if field.equals_ascii(b"name") => Some(value),
                                        _ => None,
                                    }) {
                                        renamed = Some(super::preparation_effects::saved_text(name));
                                    }
                                }
                                if ran { core.served_lua(&reply); }
                                work = Work::Resume { core, reply };
                            }
                            Err(error) => match failed_script_call(error.into(), &resources.operation) {
                                Ok(reply) => work = Work::Resume { core, reply },
                                Err(error) => return Completion::failed(error, FailureState::Core(core), resources),
                            },
                        }
                    }
                    HostRequest::PluginHook { kind: PluginHookKind::Script(ScriptMode::EditProcess), payload: Value::Text(text) } => {
                        match plugin_call(text, resources.plugin_port.as_deref(), &resources.operation, resources.stop.as_ref()).await {
                            Ok((reply, failure)) => {
                                if let Some((cause, shown)) = failure { core.plugin_failed(cause, shown); }
                                work = Work::Resume { core, reply };
                            }
                            Err(error) => return Completion::failed(error, FailureState::Core(core), resources),
                        }
                    }
                    HostRequest::Page(call) => match page_call(call, context.as_ref().map(|(snapshot, _)| &snapshot.history.character),
                        page.as_ref(), &resources.operation, resources.page_lost.as_deref()).await
                        .or_else(|error| failed_script_call(error, &resources.operation)) {
                        Ok(reply) => work = Work::Resume { core, reply },
                        Err(error) => return Completion::failed(error, FailureState::Core(core), resources),
                    },
                    HostRequest::Wait { milliseconds } => match wait(milliseconds, &resources.operation).await {
                        Ok(reply) => work = Work::Resume { core, reply },
                        Err(error) => return Completion::failed(error, FailureState::Core(core), resources),
                    },
                    // The machine ends with the name and keeps what it changed before.
                    request => work = Work::Resume { core, reply: HostReply::Unsupported(prepare::unanswered_name(&request)) },
                }
                if waits_for_others {
                    if let Err(error) = go_on(&mut work, &mut waits, &mut context, &mut resources, !script).await {
                        return Completion::failed(error, FailureState::Work(work), resources);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "preparation_owner_tests.rs"]
pub(super) mod tests;
