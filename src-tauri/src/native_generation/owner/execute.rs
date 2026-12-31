//! The send itself: hooks, attempts, tool rounds.

use super::*;
use super::request_triggers::{RequestView, Rules};

fn preflight(limits: &OwnerLimits, config: &ReadyConfig, cancel: &Cancellation) -> Result<(TransportContext, Budget), Diagnostic> {
    let limit = |detail| Diagnostic { failure: descriptor("limit", Some(detail), Some("preflight")), message: None, prefix: None };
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
            let mut diagnostic = transport_failure(&error);
            diagnostic.failure.stage = Some("preflight".into());
            return Err(diagnostic);
        }
    }
    let context = TransportContext::new(limits.compat, cancel.clone()).map_err(|_| limit("invalid-compat-limits"))?;
    let budget = Budget::new(limits.response, cancel.flag()).map_err(|_| limit("invalid-response-limits"))?;
    Ok((context, budget))
}

// Drives the one admitted dispatch. Normal is decided only after the exact output receipt was accepted.
pub(crate) async fn execute_ready_ollama(ready: ReadyOllama, access: Arc<dyn OwnerStore>, limits: OwnerLimits) -> OwnerExecution { let _span = risunest_ir::wait_span!("execute.execute_ready_ollama");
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
    // The address of a fallback is checked when the send gets to it.
    fn preflight(&mut self, limits: &OwnerLimits, cancel: &Cancellation) -> Result<(TransportContext, Budget), Diagnostic> {
        let checked = preflight(limits, &self.config, cancel)?;
        if self.fallbacks.has_next() {
            self.fallbacks.prompt.bind(&mut self.prepared, &mut self.config, &checked.0.budget, true)
                .map_err(|error| transport_failure(&error))?;
        }
        Ok(checked)
    }
}

// Every access outcome returns the same owned data. A detached task/output destroys data before its lease.
async fn retained_segment<T: Send + 'static>(access: &Arc<dyn OwnerStore>, receive: &Arc<ReceiveWait>, data: PreparedData,
    work: impl FnOnce(&mut PersistentStore, &PreparedData) -> StoreResult<T> + Send + 'static)
    -> (Option<PreparedData>, StoreResult<T>) { let _span = risunest_ir::wait_span!("execute.retained_segment");
    let (access, receive) = (access.clone(), receive.clone());
    let queued = std::time::Instant::now();
    let handle = tokio::task::spawn_blocking(move || {
        drop(risunest_ir::spans::Wait::since("queue", queued));
        let result = receive.run(&*access, |store, _| work(store, &data));
        (data, result)
    });
    match handle.await {
        Ok((data, result)) => (Some(data), result),
        Err(_) => (None, Err(invalid("segment-failed"))),
    }
}

pub(in crate::native_generation) enum ReplacerFailure {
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
    pub(in crate::native_generation) fn diagnostic(self, stage: &str) -> Diagnostic {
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

pub(in crate::native_generation) enum EditFailure {
    Replacer(ReplacerFailure),
    Trigger(ir::stage::StageError),
}

impl EditFailure {
    pub(in crate::native_generation) fn diagnostic(self) -> Diagnostic {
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

pub(super) fn replacer_diagnostic(stage: &str, detail: &str, message: Option<Vec<u16>>) -> Diagnostic {
    let failure = descriptor("plugin", Some(detail), Some(stage));
    Diagnostic { failure, message, prefix: None }
}

fn hook_messages(messages: &[PromptMessage], previous: Option<&ir::Value>, budget: &Budget) -> Result<ir::Value, CompatError> {
    if let Some(previous) = previous { return ir::chat::copy_value(previous, 0, budget); }
    let mut payload = ir::OwnedVec::new(budget)?;
    for message in messages {
        payload.push(message.to_value(budget)?)?;
    }
    Ok(ir::Value::Array(payload))
}

pub(in crate::native_generation) async fn ask_replacer(call: HostCall, port: Option<&HostPort>, cancel: &Cancellation, budget: &Budget)
    -> Result<HostAnswer, ReplacerFailure> {
    let reply = match port { Some(port) => port.call(call, cancel, budget).await, None => HostAnswer::Lost };
    budget.check()?;
    Ok(reply)
}

pub(in crate::native_generation) fn replacer_result(reply: HostAnswer) -> Result<Option<ir::Value>, ReplacerFailure> {
    match reply {
        HostAnswer::Unchanged => Ok(None),
        HostAnswer::Value(value) => Ok(Some(value)),
        HostAnswer::Failed { message } => Err(ReplacerFailure::Failed { detail: "thrown", message: Some(units(&message)) }),
        HostAnswer::Lost => Err(ReplacerFailure::Failed { detail: "lost",
            message: Some("Plugin sandbox terminated".encode_utf16().collect()) }),
        HostAnswer::Cancelled => Err(ReplacerFailure::Cancelled),
        HostAnswer::Limit => Err(ReplacerFailure::Failed { detail: "limit", message: None }),
        HostAnswer::RequestLimit => Err(ReplacerFailure::Failed { detail: REQUEST_LIMIT, message: None }),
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

pub(in crate::native_generation) enum AfterRequest {
    Unchanged,
    Replace(Text),
    // Ordinary Send stores the text of an invalid primitive and still ends with the callback result error.
    Fallback(Text),
}

pub(super) async fn replace_after_request(value: &ir::Value, port: Option<&HostPort>, cancel: &Cancellation, budget: &Budget)
    -> Result<AfterRequest, ReplacerFailure> {
    let ir::Value::Text(text) = value else { return Err(ReplacerFailure::Failed { detail: "input", message: None }) };
    replace_after_text(text, "model", port, cancel, budget).await
}

pub(in crate::native_generation) async fn replace_after_text(text: &Text, mode: &str, port: Option<&HostPort>, cancel: &Cancellation, budget: &Budget)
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
    values.as_mut_slice().iter_mut().map(|value| PromptMessage::from_request_value(
        std::mem::replace(value, ir::Value::Undefined), budget)).collect()
}

pub(in crate::native_generation) fn check_first_system(first_system: bool, messages: &[PromptMessage]) -> Result<(), Failure> {
    if first_system {
        risunest_providers::common::reformat::first_system_prefix(messages).map_err(|message| {
            super::provider_http::diagnostic("type", Stage::Request, Some("reformat"), None, Some(message.encode_utf16().collect()))
        })?;
    }
    Ok(())
}

pub(in crate::native_generation) fn copy_attempt_messages(messages: &[PromptMessage], budget: &Budget) -> Result<Vec<PromptMessage>, CompatError> {
    // Formatting owns and can mutate its input.
    messages.iter().map(|message| PromptMessage::from_request_value(message.to_value(budget)?, budget)).collect()
}

// A model owns its original prompt and the messages of the preceding attempt as its JSON holds them. The caller
// refreshes the selected conversation after the plugin returns and before running the rules.
pub(in crate::native_generation) struct RequestEdit<'a> {
    messages: &'a mut Vec<PromptMessage>,
    previous: &'a mut Option<ir::Value>,
    context: &'a TransportContext,
    raw: Option<ir::Value>,
}

pub(in crate::native_generation) async fn begin_request_edit<'a>(messages: &'a mut Vec<PromptMessage>, previous: &'a mut Option<ir::Value>,
    port: Option<&HostPort>, context: &'a TransportContext, first: bool, mode: &str, before_request: bool)
    -> Result<RequestEdit<'a>, ReplacerFailure> {
    RequestEdit::new(messages, previous, context, first, before_request)?.replace(port, mode).await
}

impl<'a> RequestEdit<'a> {
    fn new(messages: &'a mut Vec<PromptMessage>, previous: &'a mut Option<ir::Value>, context: &'a TransportContext,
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
            return Ok(read_replacer_messages(ir::chat::copy_value(previous, 0, budget)?, budget)?);
        }
        Ok(if retry_available { copy_attempt_messages(messages, budget)? } else { std::mem::take(messages) })
    }

    pub(in crate::native_generation) async fn finish(mut self, rules: Option<Box<Rules>>, retry_available: bool)
        -> Result<(Vec<PromptMessage>, Option<Box<Rules>>), EditFailure> {
        let Some(rules) = rules else {
            return self.without_trigger(retry_available).map(|prompt| (prompt, None)).map_err(EditFailure::Replacer);
        };
        let input_error = |error: CompatError| EditFailure::Trigger(error.into());
        let raw = self.take_raw().map_err(input_error)?;
        let (rules, raw) = super::request_triggers::apply_owned(rules, raw, &self.context.budget, &self.context.cancel)
            .await.map_err(EditFailure::Trigger)?;
        let budget = &self.context.budget;
        budget.check().map_err(input_error)?;
        let prompt = finish_hook_attempt(raw, self.previous, budget, retry_available).map_err(input_error)?;
        Ok((prompt, Some(rules)))
    }
}

fn finish_hook_attempt(raw: ir::Value, previous: &mut Option<ir::Value>, budget: &Budget, retry_available: bool)
    -> Result<Vec<PromptMessage>, CompatError> {
    // Keep the returned JSON shape for the next callback. The provider reader can normalize optional fields.
    if retry_available { *previous = ir::json::reparsed(&raw, budget)?; }
    read_replacer_messages(raw, budget)
}

impl CheckpointSink {
    async fn main_hook_attempt(&mut self, messages: &mut Vec<PromptMessage>, previous: &mut Option<ir::Value>,
        context: &TransportContext, first: bool, retry_available: bool, request_triggers: bool,
        schema: Option<(&mut RequestSchema, &mut serde_json::Value)>)
        -> Result<Vec<PromptMessage>, BeforeFailure> { let _span = risunest_ir::wait_span!("execute.main_hook_attempt");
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
        let worker = super::request_triggers::worker_budget(budget, &cancel).map_err(input_error)?;
        let current = Box::new(current);
        let (transformed, conversation) = self.response_worker(move || {
            if cancel.is_cancelled() { return Err(Refusal::Cancelled); }
            let runtime = super::rng::RunEntropy::new(&response.draws());
            let rules = Rules::capture(&current, RequestView::default(), &worker).map_err(owner_response::stage_error)?;
            if let Some(rules) = rules.map(|rules| rules.with_limits(Some(response.output_limits()))) {
                rules.apply(&mut raw, runtime, &worker).map_err(owner_response::stage_error)?;
            }
            Ok((raw, current.history.conversation))
        }).await.map_err(BeforeFailure::Trigger)?;
        budget.check().map_err(input_error)?;
        refresh(conversation)?;
        finish_hook_attempt(transformed, edit.previous, budget, retry_available).map_err(input_error)
    }
}

// A step that gave up because other writers kept the store says so. Any other failure names the step.
fn interruption(error: &StoreError, step: &'static str) -> &'static str { if error.is_busy() { "store-busy" } else { step } }

async fn wait_for_retry(cancel: &Cancellation, wait_ms: u32) -> Result<(), Failure> {
    tokio::select! { biased;
        _ = cancel.cancelled() => Err(Failure::Cancelled),
        _ = tokio::time::sleep(Duration::from_millis(u64::from(wait_ms))) => Ok(()),
    }
}

async fn drive(ready: ReadyOllama, access: Arc<dyn OwnerStore>, limits: OwnerLimits) -> OwnerExecution { let _span = risunest_ir::wait_span!("exec.drive");
    let ReadyOllama { variables, owner, lifecycle, prepared, config, fallbacks, response, after_request, preparation_retention, host_port,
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
        Err(error) => {
            let failure = descriptor("interrupted", Some(interruption(&error, "variables")), Some("preparation"));
            execution.diagnostic = Some(Diagnostic { failure: failure.clone(), message: None, prefix: None });
            execution.result = settle_now(&access, &owner, lifecycle, TerminalDecision::Failed { failure }).await;
            return execution;
        }
    }
    let mut data = data.expect("successful variables task returned its actual data");
    let info = OutputInfo { model: data.config.label(), input_tokens: data.prepared.input_tokens.clone(),
        output_tokens: data.prepared.output_tokens.clone(), max_context: data.prepared.max_context.clone(), stage3: 0, stage4_started: None,
        prompt_info: data.prepared.prompt_info.take(), tool_calls: Vec::new(), finish: Vec::new(),
        token_breakdown: data.prepared.token_breakdown.take(), empty: false };
    let records = Arc::new(ToolCallRecords::default());
    let selected = !data.prepared.tools.entries.is_empty();
    if selected { lifecycle.retain_tool_calls(Some(records.clone())); }
    // A preview can already contain a Start image through a Lua editOutput listener.
    let prepared_inlays = host_port.as_deref().map(HostPort::take_prepared_inlays)
        .filter(|ids| !ids.is_empty()).map(Arc::<[String]>::from);
    execution.error_info = Some(ErrorInfo::new(&info, data.fallbacks.base_label.clone(), ready.status.message_id.clone()));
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
        Err(diagnostic) => {
            let failure = diagnostic.failure.clone();
            execution.diagnostic = Some(diagnostic);
            execution.result = settle_now(&access, &owner, lifecycle, TerminalDecision::Failed { failure }).await;
            return execution;
        }
    };
    if body_intercepters { context.interceptors = host_port.clone(); }
    context.reply_id = Some(ready.status.message_id.into());
    let dispatched = Instant::now();
    risunest_ir::spans::mark("dispatched");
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
            let detail = if is_code(&error, "receive-pending") { "receive-pending" } else { interruption(&error, "dispatch-claim") };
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
    response.waits = Some({
        let (access, owner) = (access.clone(), owner.clone());
        Arc::new(move |seen: i64, messages: Option<&WaitedMessages>, fences: &[_]|
            run_segment(&*access, |store| store.generation_waited(&owner, seen, messages, fences)))
    });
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
            let stop = tools::StopWait::new(lifecycle.cancel.clone(), STREAM_STOP_LIMIT);
            let graph = prepared.tools.has_graphmem().then(|| tools::GraphMem {
                access: access.clone(), owner: owner.clone(), port: host_port.clone(),
                records: records.clone(), hard_cancel: lifecycle.hard_cancel.clone(), stop: stop.clone(),
            });
            match list_tools(send_tools, std::mem::take(&mut prepared.tools), host_port.clone(), graph, &context).await {
                Ok((mut tools, offered)) => {
                    tools.begin_calls(&lifecycle.hard_cancel, &stop);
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
            ready_at: tokio::time::Instant::now(), idle_at: tokio::time::Instant::now(), unread: false, kept: false,
            pass: None, prefix: Arc::default(),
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
            if let Some(session) = &mut tool_session { config.offer_tools(&mut session.offered); }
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
                                    Err(error) => break transport::Delivery::new(&context, &mut sink).settle(Err(super::provider_http::diagnostic(
                                        "interrupted", Stage::Request, Some(interruption(&error, "stream-claim")), None, None))),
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
                    if let Some(session) = &mut tool_session { config.return_tools(&mut session.offered); }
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
            Err(error) => {
                let failure = descriptor("interrupted", Some(interruption(&error, "retry-claim")), Some("dispatch"));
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
    let receiving = sink.accepted;
    let transport_failed = |settlement: &Settlement| match settlement {
        Settlement::Failed(failure) => reply_failure(failure, receiving),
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
            if let Some((output, choices)) = offer.unsaved_reply() {
                save_reply(&access, &owner, &lifecycle.id, output, sink.tool_graph(), stream.is_none().then_some(choices)).await;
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
pub(in crate::native_generation) async fn list_tools(send_tools: SendTools, selection: super::tool_entries::ToolSelection, port: Option<Arc<HostPort>>,
    graph: Option<tools::GraphMem>, context: &TransportContext) -> Result<(Tools, Vec<ir::provider::ToolSpec>), Failure> { let _span = risunest_ir::wait_span!("execute.list_tools");
    let SendTools { registry, rng, .. } = send_tools;
    // Stop during discovery prevents starting another client, even after a shared handshake returns.
    let host = tools::ToolHost { port, cancel: context.cancel.clone() };
    let budget = Budget::new(*context.budget.limits(), host.cancel.flag()).map_err(|error| transport::at(Stage::Request, error))?;
    let mut tools = Tools::new(registry, selection.selected, selection.call_only, selection.entries, rng, Some(host), graph)
        .map_err(super::tool_driver::tools_failure)?;
    let listed = tools.list(&budget).await.map_err(super::tool_driver::tools_failure)?;
    let offered = listed.into_iter().map(tools::Listed::into_spec).collect();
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
            let interrupted = |detail| super::provider_http::diagnostic("interrupted", Stage::Request, Some(detail), None, None);
            let current = self.dispatch.lock().unwrap_or_else(PoisonError::into_inner).clone().ok_or_else(|| interrupted("follow-up-claim"))?;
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
                Err(error) => Err(interrupted(interruption(&error, "follow-up-claim"))),
            }
        })
    }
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
