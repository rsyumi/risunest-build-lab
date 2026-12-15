use super::{
    aux_request::{self, AuxContext, AuxPlan, Overrides},
    host_port::{HostAnswer, HostCall, HostPort},
    inputs::{effective_settings, PreparationError, PreparationSnapshot},
    memory_http::{self as http, Executor, Operation, ReplyEnvelope},
    ollama_decode::{CancelOrigin, Cancellation},
    ollama_transport::TransportLimits,
    owner::OwnerHost,
    lua_admission::{self, LuaRecords},
    prepare::{self, CoreYield, MachineCore, Names, PreparationAttempt, RawMachineCompletion},
};
use crate::persistent_store::commands::hypa::native_cache::NativeCache;
use risunest_ir::{stage::{EmbedRequest, HostReply, HostRequest, PageCall, PluginHookKind, ScriptMode, StageError}, Budget, Charge, Text, Value};
use risunest_providers::embeddings::Failure;
use std::{borrow::Cow, mem::size_of, sync::{Arc, OnceLock, atomic::{AtomicBool, AtomicU8}}, time::Duration};
use tokio::{sync::Semaphore, task::JoinHandle};

pub(super) fn admit(live: Arc<()>) -> Result<Operation, Failure> {
    static SLOTS: OnceLock<Arc<Semaphore>> = OnceLock::new();
    Operation::new_with_liveness(SLOTS.get_or_init(|| Arc::new(Semaphore::new(64))).clone(), prepare::PREPARATION_LIMITS, live)
}

/// The limits of the HTTP requests a Send makes besides its provider request.
pub(super) fn http_limits(transport: TransportLimits) -> http::Limits {
    http::Limits {
        url_bytes: transport.max_url_bytes, header_bytes: transport.decode.max_header_bytes,
        response_bytes: transport.max_buffered_bytes, decode_owned: super::owner::MAX_DECODED_BYTES as usize * 3,
        decode_work: 1 << 30, copy_quantum: transport.decode.output_quantum, decode: transport.decode,
    }
}

pub(super) struct AuxConfig {
    user_name: Text, plan: AuxPlan,
    _charge: Charge,
}

impl AuxConfig {
    pub(super) fn new(user_name: &Text, plan: AuxPlan, budget: &Budget) -> Result<Self, StageError> {
        let bytes = size_of::<Self>().checked_add(plan.retained_bytes()).ok_or(StageError::Limit(Cow::Borrowed("memory-config")))?;
        let charge = budget.reserve_owned(bytes)?;
        Ok(Self { user_name: user_name.copy(budget)?, plan, _charge: charge })
    }
}

#[derive(Debug)]
pub(super) enum OwnerError { Http(Failure), Stage(StageError), Join }

impl From<Failure> for OwnerError { fn from(error: Failure) -> Self { Self::Http(error) } }
impl From<StageError> for OwnerError { fn from(error: StageError) -> Self { Self::Stage(error) } }
impl From<risunest_ir::Error> for OwnerError { fn from(error: risunest_ir::Error) -> Self { Self::Http(error.into()) } }

pub(super) enum Work {
    Build(PreparationSnapshot, Option<NativeCache>),
    Start(MachineCore),
    Resume { core: MachineCore, reply: HostReply },
    ResumeEmbedding { core: MachineCore, reply: HostReply, stop: Option<Cancellation> },
    ResumeHttp { core: MachineCore, executor: Executor, reply: ReplyEnvelope },
    Finalize { raw: RawMachineCompletion, snapshot: PreparationSnapshot, names: Names },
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
                Work::Build(snapshot, cache) => {
                    let start = prepare::start_owned(&snapshot, &operation, cache);
                    TaskValue::Built { snapshot, start }
                }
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
                Work::Finalize { raw, snapshot, names } => {
                    let attempt = raw.finish(&snapshot, names, operation.budget());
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
    embedding_port: Option<Arc<HostPort>>,
    plugin_port: Option<Arc<HostPort>>,
    /// The records the send's Lua calls read, copied once for the process's Lua thread.
    lua: LuaRecords,
    charge: Charge,
    operation: Operation,
    /// Stops the send hard when the document that shows its dialogs is gone.
    page_lost: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl Resources {
    pub(super) fn new(operation: Operation, limits: http::Limits, transport: TransportLimits, memory: Option<AuxConfig>,
        stop: Option<Cancellation>) -> Result<Self, Failure> {
        let charge = Self::reserve(&operation)?;
        let executor = Executor::new(operation.clone(), limits)?;
        Ok(Self { executor: Some(executor), memory, cache: None, host: None, transport, stop, embedding_port: None, plugin_port: None, lua: LuaRecords::preparation(), charge, operation, page_lost: None })
    }
    pub(super) fn no_memory(operation: Operation, transport: TransportLimits) -> Result<Self, Failure> {
        let charge = Self::reserve(&operation)?;
        Ok(Self { executor: None, memory: None, cache: None, host: None, transport, stop: None, embedding_port: None, plugin_port: None, lua: LuaRecords::preparation(), charge, operation, page_lost: None })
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
    /// What ends the send when a page call is lost; without it the call still ends the preparation cancelled.
    pub(super) fn with_page_loss(mut self, lost: Arc<dyn Fn() + Send + Sync>) -> Self {
        self.page_lost = Some(lost);
        self
    }
    fn memory_http(&mut self) -> Result<Executor, Failure> {
        if let Some(executor) = self.executor.take() { return Ok(executor); }
        Executor::new(self.operation.clone(), http_limits(self.transport))
    }
    fn capture_summary(&mut self, snapshot: &PreparationSnapshot, names: &Names) -> Result<(), OwnerError> {
        if self.memory.is_some() { return Ok(()); }
        let host = self.host.as_ref().ok_or_else(|| StageError::Invalid("memory-config".into()))?;
        // Reservation admitted this plan from the same records.
        let plan = effective_settings(snapshot).ok().and_then(|db| aux_request::resolve("memory", Overrides { no_multi_gen: true, ..Default::default() },
            snapshot, &db, snapshot.host.as_ref(), host.user_agent()).ok()).ok_or_else(|| StageError::Invalid("memory-config".into()))?;
        let budget = self.operation.budget();
        self.memory = Some(AuxConfig::new(&Text::from_str(&names.user_name, budget)?, plan, budget)?);
        Ok(())
    }
    // Each effect has its own mode and streaming setting. Keep this plan out of the memory summary slot.
    fn trigger_config(&self, snapshot: &PreparationSnapshot, names: &Names, request: &risunest_ir::stage::SubRequest)
        -> Result<AuxConfig, StageError> {
        let invalid = || StageError::Invalid("trigger-llm-config".into());
        let budget = self.operation.budget();
        let Some(Value::Bool(streaming)) = request.options.get(b"useStreaming", budget)? else { return Err(invalid()); };
        let host = self.host.as_ref().ok_or_else(invalid)?;
        let db = effective_settings(snapshot).map_err(|_| invalid())?;
        let plan = super::triggers::llm_plan(snapshot, &db, &request.mode, *streaming, host.user_agent()).map_err(|_| invalid())?;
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

async fn aux_call(request: &risunest_ir::stage::SubRequest, config: &mut AuxConfig, transport: TransportLimits,
    operation: &Operation, stop: Option<&Cancellation>, hypa_v3: bool, plugin_port: Option<&HostPort>, host: Option<&OwnerHost>,
    page_lost: Option<&(dyn Fn() + Send + Sync)>) -> Result<HostReply, OwnerError> {
    let port_bytes = if plugin_port.is_some() { http::arc_bytes::<HostPort>()? } else { 0 };
    let controls = http::arc_bytes::<AtomicBool>()?.checked_add(http::arc_bytes::<AtomicU8>()?)
        .and_then(|bytes| bytes.checked_add(http::arc_bytes::<tokio::sync::Notify>().ok()?))
        .and_then(|bytes| bytes.checked_add(port_bytes))
        .and_then(|bytes| bytes.checked_add(size_of::<AuxContext<'_>>())).ok_or_else(http::limit)?;
    let _io_charge = operation.budget().reserve_owned(controls)?;
    let io = Cancellation::new();
    let context = AuxContext { limits: transport, budget: operation.budget(), user_name: &config.user_name, character_name: None,
        hypa_v3, plugin_port: plugin_port.map(HostPort::preparing) };
    let page = host.and_then(|host| host.ban_updates.as_ref());
    let reset = || page.is_some_and(|(_, reset)| reset.load(std::sync::atomic::Ordering::Acquire));
    let updates = page.map(|(receiver, _)| receiver);
    let pending = aux_request::run_preparation(&mut config.plan, request, context, &io, updates.cloned());
    // A page can disappear before owner registration or while the provider has yet to answer.
    let closed = async {
        let Some(mut receiver) = updates.cloned() else { return std::future::pending::<()>().await };
        while receiver.changed().await.is_ok() {}
    };
    tokio::pin!(pending, closed);
    // The supervisor closes the channel to wake a stalled call. Check the flag before polling a faster retry.
    let mut page_closed = std::future::poll_fn(|cx| {
        if reset() { std::task::Poll::Ready(()) } else { std::future::Future::poll(closed.as_mut(), cx) }
    });
    let (mut hard, mut soft) = (false, false);
    loop {
        tokio::select! { biased;
            _ = operation.cancel().cancelled(), if !hard => { hard = true; io.cancel_as(CancelOrigin::Owner); }
            _ = &mut page_closed, if !hard => {
                if let Some(lost) = page_lost { lost(); }
                hard = true;
                io.cancel_as(CancelOrigin::Owner);
            }
            _ = async { match stop { Some(stop) => stop.cancelled().await, None => std::future::pending().await } }, if !soft => {
                soft = true; io.cancel_as(CancelOrigin::Caller);
            }
            reply = &mut pending => {
                if !hard && (reset() || updates.is_some_and(|receiver| receiver.has_changed().is_err())) {
                    if let Some(lost) = page_lost { lost(); }
                }
                operation.check()?;
                if hypa_v3 && stop.is_some_and(Cancellation::is_cancelled) { return Ok(HostReply::Cancelled); }
                return reply.map_err(Into::into);
            }
        }
    }
}

pub(super) enum EmbeddingCaller { Memory, Trigger, Lua }

pub(super) async fn embedding_call(request: EmbedRequest, port: Option<&HostPort>, operation: &Operation, stop: Option<&Cancellation>,
    caller: EmbeddingCaller) -> Result<HostReply, OwnerError> {
    let budget = operation.budget();
    let failed = |message: &str| -> Result<HostReply, OwnerError> { Ok(HostReply::Failed { message: Text::from_str(message, budget)? }) };
    if stop.is_some_and(Cancellation::is_cancelled) { return Ok(HostReply::Cancelled); }
    // A Lua catch handler may recover from an inference error, but cannot continue after losing its page.
    let unavailable = || match caller {
        EmbeddingCaller::Lua => Err(StageError::Cancelled.into()),
        _ => failed("Local embedding host is unavailable."),
    };
    let Some(port) = port else { return unavailable(); };
    let finish_on_stop = !matches!(caller, EmbeddingCaller::Memory);

    let controls = http::arc_bytes::<AtomicBool>()?.checked_add(http::arc_bytes::<AtomicU8>()?)
        .and_then(|bytes| bytes.checked_add(http::arc_bytes::<tokio::sync::Notify>().ok()?)).ok_or_else(http::limit)?;
    let _charge = budget.reserve_owned(controls)?;
    let io = Cancellation::new();
    let pending = port.call(HostCall::Embed { model: request.model, texts: request.texts, finish_on_stop }, &io, budget);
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
        HostAnswer::Limit => failed("Local embedding exchange exceeded its size limit."),
        HostAnswer::Unchanged | HostAnswer::Fallback { .. } | HostAnswer::Invalid => failed("Invalid local embedding response."),
    }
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
        HostAnswer::Limit => failed("plugin-limit", "limit", false),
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
    let pending = port.call(HostCall::page(call, character, budget)?, &io, budget);
    tokio::pin!(pending);
    let reply = tokio::select! { biased;
        _ = operation.cancel().cancelled() => { io.cancel_as(CancelOrigin::Owner); pending.await }
        reply = &mut pending => reply,
    };
    operation.check()?;
    match reply {
        HostAnswer::Unchanged => Ok(HostReply::Value(Value::Undefined)),
        HostAnswer::Value(value) => Ok(HostReply::Value(value)),
        HostAnswer::Failed { message } => Ok(HostReply::Failed { message }),
        HostAnswer::Lost | HostAnswer::Cancelled => gone(),
        HostAnswer::Limit => Err(StageError::Limit(Cow::Borrowed("page-call")).into()),
        HostAnswer::Fallback { .. } | HostAnswer::Invalid => Err(StageError::Invalid(Cow::Borrowed("page-call-result")).into()),
    }
}

/// `sleep(milliseconds)`: a user Stop leaves the timer running as TS does, and a hard stop ends the run.
async fn wait(milliseconds: u32, operation: &Operation) -> Result<HostReply, OwnerError> {
    tokio::select! { biased;
        _ = operation.cancel().cancelled() => {}
        _ = tokio::time::sleep(Duration::from_millis(u64::from(milliseconds))) => {}
    }
    operation.check()?;
    Ok(HostReply::Value(Value::Undefined))
}

pub(super) async fn prepare(snapshot: PreparationSnapshot, resources: Resources) -> Completion {
    let cache = resources.cache.clone();
    drive(Work::Build(snapshot, cache), resources).await
}

pub(super) async fn run_core(core: MachineCore, resources: Resources) -> Completion {
    drive(Work::Start(core), resources).await
}

async fn drive(mut work: Work, mut resources: Resources) -> Completion {
    let mut context = None;
    let mut abandonment = Abandonment { operation: resources.operation.clone(), armed: true };
    loop {
        #[cfg(test)]
        if let Some(mut gate) = tests::take_step_gate(resources.operation.cancel(), 1) { gate.admission(resources.operation.budget()).await; }
        let task = match StepTask::new(work, &resources.operation) {
            Ok(task) => task,
            Err(TaskRejection { work, error }) => return Completion::failed(error.into(), FailureState::Work(work), resources),
        };
        let handle = tokio::task::spawn_blocking(move || task.run());
        #[cfg(test)]
        if let Some(mut gate) = tests::take_step_gate(resources.operation.cancel(), 2) { gate.before(resources.operation.budget()); }
        let output = match settle_step(handle, &resources.operation).await {
            SettledStep::Finished(output) => output,
            SettledStep::Stopped { output, error } => return Completion::failed(error, output.map_or(FailureState::None, FailureState::Task), resources),
        };
        let StepOutput { value, charge, operation } = output;
        let progress = match value {
            TaskValue::Built { snapshot, start } => match start {
                Ok(prepare::OwnedStart { names, budget: _, progress }) => { context = Some((snapshot, names)); progress }
                Err(error) => {
                    abandonment.armed = false;
                    return Completion::finished(CompletionValue::Prepared { snapshot, attempt: PreparationAttempt {
                        result: Err(error), variables: Default::default(), stoppable_embedding_failure: false } }, resources);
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
        match progress {
            CoreYield::Done(raw) => {
                drop(charge); drop(operation);
                if let Some((snapshot, names)) = context.take() {
                    work = Work::Finalize { raw, snapshot, names };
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
                        // HypaV3 can interrupt this dependency. A trigger search's call asks a page that stops on Stop to
                        // finish it. Renderer loss and hard cancellation still close the port.
                        let stop = resources.stop.as_ref().filter(|_| core.waiting_on_hypa_v3_embedding());
                        let caller = if core.waiting_on_trigger_search() { EmbeddingCaller::Trigger } else { EmbeddingCaller::Memory };
                        match embedding_call(request, resources.embedding_port.as_deref(), &resources.operation, stop, caller).await {
                            Ok(reply) => work = Work::ResumeEmbedding { core, reply, stop: stop.cloned() },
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
                        let reply = executor.execute(request, stop).await;
                        match reply {
                            Ok(reply) => work = Work::ResumeHttp { core, executor, reply },
                            Err(error) => { drop(executor); return Completion::failed(error.into(), FailureState::Core(core), resources); }
                        }
                    }
                    HostRequest::Llm(request) if resources.host.is_none() && resources.memory.is_some()
                        || resources.host.is_some() && core.waiting_on_summary() && context.is_some() => {
                        let summary_port = if let Some((snapshot, names)) = context.as_ref() {
                            if let Err(error) = resources.capture_summary(snapshot, names) {
                                return Completion::failed(error, FailureState::Core(core), resources);
                            }
                            // A summary enabled after reservation must not wait on a main-only pump.
                            resources.plugin_port.as_deref().filter(|_| snapshot.host.as_ref().is_some_and(|host| host.page_calls || host.has_edit_process()))
                        } else { None };
                        let hypa_v3 = core.waiting_on_hypa_v3_summary();
                        let stop = resources.stop.as_ref().filter(|_| hypa_v3 || resources.host.is_none());
                        let reply = aux_call(&request, resources.memory.as_mut().unwrap(), resources.transport,
                            &resources.operation, stop, hypa_v3, summary_port, resources.host.as_ref(), resources.page_lost.as_deref()).await;
                        match reply {
                            Ok(reply) => work = Work::Resume { core, reply },
                            Err(error) => return Completion::failed(error, FailureState::Core(core), resources),
                        }
                    }
                    HostRequest::Llm(request) if resources.host.is_some() && context.is_some() && !core.waiting_on_summary() => {
                        let (snapshot, names) = context.as_ref().unwrap();
                        // Start triggers pass no abort signal. A user Stop keeps their writes, a hard stop cancels the call.
                        let result = match resources.trigger_config(snapshot, names, &request) {
                            Ok(mut config) => aux_call(&request, &mut config, resources.transport, &resources.operation,
                                None, false, None, resources.host.as_ref(), resources.page_lost.as_deref()).await,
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
                            Err(error) => return Completion::failed(error, FailureState::Core(core), resources),
                        }
                    }
                    // The wait for the Lua thread blocks, so it runs where the machine steps run; a stop is observed once
                    // the call returns.
                    request @ HostRequest::Lua { .. } if context.is_some() => {
                        let (snapshot, names) = context.take().unwrap();
                        let (mut records, operation) = (std::mem::take(&mut resources.lua), resources.operation.clone());
                        let notice = resources.host.as_ref().and_then(OwnerHost::request_listener_notice);
                        let module_lua = core.module_lua.clone();
                        let (port, lost) = (resources.plugin_port.clone(), resources.page_lost.clone());
                        let (embedding, cache, transport) = (resources.embedding_port.clone(), resources.cache.clone(), resources.transport);
                        let handle = tokio::task::spawn_blocking(move || {
                            let services = lua_admission::Services { snapshot: &snapshot, budget: operation.budget(), cancel: operation.cancel(),
                                page: port.as_deref(), embedding: embedding.as_deref(), cache: cache.as_ref(), transport };
                            let answer = lua_admission::answer(request, &snapshot, &mut records, module_lua.as_slice(), operation.budget(), notice,
                                &mut |call| services.serve(call));
                            if matches!(answer, Err(StageError::Cancelled)) && !operation.cancel().is_cancelled() {
                                if let Some(lost) = lost { lost(); }
                            }
                            (snapshot, names, records, answer)
                        });
                        let Ok((snapshot, names, records, answer)) = handle.await else {
                            return Completion::failed(OwnerError::Join, FailureState::Core(core), resources);
                        };
                        context = Some((snapshot, names));
                        resources.lua = records;
                        if let Err(error) = resources.operation.check() {
                            return Completion::failed(error.into(), FailureState::Core(core), resources);
                        }
                        match answer {
                            Ok((reply, ran)) => {
                                if ran { core.served_lua(&reply); }
                                work = Work::Resume { core, reply };
                            }
                            Err(error) => return Completion::failed(error.into(), FailureState::Core(core), resources),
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
                        resources.plugin_port.as_deref(), &resources.operation,
                        resources.page_lost.as_deref()).await {
                        Ok(reply) => work = Work::Resume { core, reply },
                        Err(error) => return Completion::failed(error, FailureState::Core(core), resources),
                    },
                    HostRequest::Wait { milliseconds } => match wait(milliseconds, &resources.operation).await {
                        Ok(reply) => work = Work::Resume { core, reply },
                        Err(error) => return Completion::failed(error, FailureState::Core(core), resources),
                    },
                    request => work = Work::Resume { core, reply: HostReply::Unsupported(Cow::Borrowed(prepare::host_refusal(&request))) },
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "preparation_owner_tests.rs"]
pub(super) mod tests;
