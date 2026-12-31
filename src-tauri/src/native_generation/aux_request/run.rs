//! Attempts of an auxiliary request, their retries and what they deliver.

use super::*;
use crate::native_mcp::McpOwner;

pub(in crate::native_generation) struct AuxContext<'a> {
    pub(in crate::native_generation) limits: TransportLimits,
    pub(in crate::native_generation) budget: &'a Budget,
    pub(in crate::native_generation) user_name: &'a Text,
    pub(in crate::native_generation) character_name: Option<&'a Text>,
    pub(in crate::native_generation) hypa_v3: bool,
    pub(in crate::native_generation) plugin_port: Option<Arc<HostPort>>,
}

/// `requestChatData` for one planned request: its attempts and retries, until a reply, a failure TS returns, or
/// `cancel`. A throw TS observes is [`HostReply::Failed`].
pub(in crate::native_generation) async fn run(plan: &mut AuxPlan, request: &SubRequest, context: AuxContext<'_>, cancel: &Cancellation)
    -> Result<HostReply, StageError> {
    run_preparation(plan, request, context, cancel, None, None).await
}

pub(in crate::native_generation) async fn run_preparation(plan: &mut AuxPlan, request: &SubRequest, context: AuxContext<'_>, cancel: &Cancellation,
    updates: Option<BanUpdates>, schema: Option<&mut prepare::RequestSchema>) -> Result<HostReply, StageError> {
    run_targets(plan, request, context, cancel, updates, schema).await.map(|answer| answer.reply)
}

#[derive(Default)]
pub(super) struct ReplyFlags {
    pub(super) json_result: bool,
    pub(super) server_error: Option<bool>,
    pub(super) no_retry: bool,
    /// Why each result of a buffered reply ended, as the provider names it.
    pub(super) finish: Arc<[Option<String>]>,
}

pub(super) struct Answer {
    pub(super) reply: HostReply,
    pub(super) model: Option<String>,
    pub(super) flags: ReplyFlags,
}

impl Answer {
    fn terminal(reply: HostReply) -> Self { Self { reply, model: None, flags: ReplyFlags::default() } }
}

pub(in crate::native_generation) fn plugin_error(detail: Option<&str>, message: Option<Vec<u16>>, budget: &Budget) -> Result<HostReply, StageError> {
    let message = match message {
        Some(message) => Text::from_units(&message, budget)?,
        None if detail == Some(REQUEST_LIMIT) => return Err(StageError::Limit("page-request".into())),
        None if detail == Some("limit") => Text::from_str("Plugin response exceeded the size limit", budget)?,
        None => Text::from_str("Invalid plugin response", budget)?,
    };
    Ok(HostReply::Failed { message })
}

fn replacer_error(error: super::owner::ReplacerFailure, budget: &Budget) -> Result<Answer, StageError> {
    use super::owner::ReplacerFailure;
    match error {
        ReplacerFailure::Cancelled => aborted(budget),
        ReplacerFailure::Failed { detail, message } => plugin_error(Some(detail), message, budget),
    }.map(Answer::terminal)
}

// The follow-up requests of a page's own request have no journal.
struct Unclaimed;

impl FollowUps for Unclaimed {
    fn claim(&mut self) -> tools::Pending<'_, Result<bool, Failure>> { Box::pin(async { Ok(true) }) }
}

/// One listing serves every target, as `requestChatData` passes the same `tools` to each of them. A model can also call a
/// tool that the request did not offer, which an additional parameter can declare, and gets the answer to an unknown name.
async fn tool_session(tools: &AuxTools, port: Option<Arc<HostPort>>, context: &TransportContext) -> Result<ToolSession, Failure> {
    // The app's owner drops the clients that a selection leaves out, so only one of the modules reaches it.
    let (selection, registry) = match tools {
        AuxTools::None => (ToolSelection::default(), McpOwner::default()),
        AuxTools::RisuAccess => {
            let entries = vec![Entry { key: RISU_ACCESS.into(), kind: Kind::Internal(Internal::RisuAi) }];
            (ToolSelection { selected: vec![RISU_ACCESS.into()], call_only: Vec::new(), entries }, McpOwner::default())
        }
        AuxTools::Modules(selection) => (selection.clone(), McpOwner::app()),
    };
    let send_tools = owner::SendTools { registry, rng: Box::new(risunest_ir::rng::OsEntropy), alerts: None };
    let (mut tools, offered) = Box::pin(owner::list_tools(send_tools, selection, port, None, context)).await?;
    tools.begin_calls(&context.cancel, &tools::StopWait::none(&context.cancel));
    let mut session = ToolSession::new(tools, Box::new(Unclaimed), Arc::default());
    session.offered = offered;
    Ok(session)
}

const ERROR_NAME: &str = "Error: ";

pub(super) async fn run_targets(plan: &mut AuxPlan, request: &SubRequest, context: AuxContext<'_>, cancel: &Cancellation,
    mut updates: Option<BanUpdates>, schema: Option<&mut prepare::RequestSchema>) -> Result<Answer, StageError> {
    if request_mode(&request.mode) != plan.mode { return Err(invalid("aux-request-mode")); }
    let budget = context.budget;
    if cancel.is_cancelled() { return Ok(Answer::terminal(aborted(budget)?)); }
    if schema.is_none() && plan.schema.is_none() && plan.defers_schema() {
        return Err(invalid(if plan.mode == "memory" { "memory-config" } else { "trigger-llm-config" }));
    }
    let mut rules = match std::mem::replace(&mut plan.rules, RequestRules::Pending) {
        RequestRules::None => { plan.rules = RequestRules::None; None }
        RequestRules::Captured(rules) => Some(rules),
        RequestRules::Pending => return Err(invalid("aux-request-rules")),
    };
    let port = context.plugin_port.as_deref();
    let interceptors = if plan.body_intercepters { context.plugin_port.clone() } else { None };
    if port.is_none() && plan.needs_plugin_port() {
        return Ok(Answer::terminal(HostReply::Failed { message: Text::from_str("Plugin sandbox terminated", budget)? }));
    }
    let transport = TransportContext { budget: budget.clone(), cancel: cancel.clone(), interceptors, reply_id: None, listed: false };
    let mut session = match tool_session(&plan.tools, context.plugin_port.clone(), &transport).await {
        Ok(session) => session,
        // `requestChatData` throws when a client of the modules does not start, before it asks any model. The page words its
        // errors with their name, which whoever throws this one again adds itself.
        Err(Failure::Sdk { message, .. }) if matches!(plan.tools, AuxTools::Modules(_)) => {
            let start = if message.units().take(ERROR_NAME.len()).eq(ERROR_NAME.encode_utf16()) { ERROR_NAME.len() } else { 0 };
            return Ok(Answer::terminal(HostReply::Failed { message: message.slice(start, message.len_units(), budget)? }));
        }
        Err(failure) => return failed(failure, &plan.http_error_prefix, budget).map(Answer::terminal),
    };
    let edit_request = plan.before_request || rules.is_some();
    let count = plan.targets.len();
    let mut schema = schema.or(plan.schema.as_mut());
    for (index, target) in plan.targets.iter_mut().enumerate() {
        // Every fallback model and every attempt may cost as much as the first.
        budget.clone().restart_interval()?;
        let mut attempts = match &mut target.attempt {
            Attempt::Compatible(provider) => {
                provider.offer_tools(&mut session.offered);
                if let CompatibleProvider::Gemini(config) = provider {
                    config.clear_retry_request();
                    config.store_images(context.plugin_port.as_ref(), plan.images.as_ref());
                }
                provider.attempts()
            }
            Attempt::BlockedPlugin(remaining) => BufferedAttempts::OpenAi { remaining: *remaining },
            _ => BufferedAttempts::OpenAi { remaining: 0 },
        };
        // Each fallback starts from the original prompt. Retries keep both replacer and trigger edits.
        let mut messages = if edit_request || target.first_system || matches!(target.attempt,
            Attempt::Compatible(_) | Attempt::Ollama(OllamaTarget { format: Some(_), .. })) {
            super::owner::copy_attempt_messages(&request.messages, budget)?
        } else { Vec::new() };
        if !plan.direct && !edit_request { prepare::unescape_messages(&mut messages, budget)?; }
        let mut previous = None;
        let mut first = true;
        loop {
            if updates.as_ref().is_some_and(|rx| rx.has_changed().is_err()) { return Err(StageError::Cancelled); }
            if cancel.is_cancelled() { return Ok(Answer::terminal(aborted(budget)?)); }
            budget.clone().restart_interval()?;
            // Even an initially empty list can change while the request is in flight.
            let retain = !plan.direct && (attempts.may_retry() || updates.is_some() || !plan.banned.is_empty());
            let wire_retry = matches!(&target.attempt, Attempt::Compatible(CompatibleProvider::Gemini(config)) if config.has_retry_request());
            let prompt = if wire_retry {
                // A Google wire repeat is internal to one requestChatDataMain call.
                Vec::new()
            } else if edit_request {
                use super::owner::{begin_request_edit, EditFailure};
                let edit = match begin_request_edit(&mut messages, &mut previous, port, &transport, first, plan.mode, plan.before_request).await {
                    Ok(edit) => edit,
                    Err(error) => return replacer_error(error, budget),
                };
                match edit.finish(rules.take(), retain).await {
                    Ok((prompt, kept)) => { rules = kept; prompt }
                    Err(EditFailure::Replacer(error)) => return replacer_error(error, budget),
                    Err(EditFailure::Trigger(error)) => return Err(error),
                }
            } else if retain { super::owner::copy_attempt_messages(&messages, budget)? }
            else { std::mem::take(&mut messages) };
            first = false;
            // A formatter throw precedes provider dispatch and must never become a retryable provider failure.
            if !wire_retry && target.first_system {
                if let Err(message) = reformat::first_system_prefix(&prompt) {
                    return Ok(Answer::terminal(HostReply::Failed { message: Text::from_str(message, budget)? }));
                }
            }
            let mut flags = ReplyFlags::default();
            check_attempt(plan.guard.as_ref(), cancel).await?;
            let mut reply = match &mut target.attempt {
                Attempt::Ollama(target) => {
                    let prepared = match &target.format {
                        Some(format) => match format.apply(prompt, budget) {
                            Ok(messages) => Some(messages),
                            Err(BuildError::Budget(error)) => return Err(error.into()),
                            Err(BuildError::Fail(message) | BuildError::Thrown(message)) =>
                                return Ok(Answer::terminal(HostReply::Failed { message })),
                            Err(BuildError::Unsupported(name)) => return Err(StageError::Unsupported(Cow::Borrowed(name))),
                        },
                        None => edit_request.then_some(prompt),
                    };
                    let config = MemoryRequestConfig {
                        user_name: context.user_name.copy(budget)?, character_name: context.character_name, direct: plan.direct,
                        prepared: prepared.as_deref(),
                        cloud: target.cloud.as_ref(),
                        ollama: CapturedOllamaConfig { host: &target.host, model: &target.model, streaming: target.streaming,
                            think: target.think, additional: target.additional.as_ref(), browser_user_agent: &target.user_agent },
                    };
                    if target.streaming {
                        Box::pin(stream_ollama(request, &config, context.limits, &transport, plan.progress.as_ref())).await?
                    } else {
                        sub_request::execute(request, &config, context.limits, &transport, context.hypa_v3).await?
                    }
                }
                Attempt::BlockedPlugin(_) => {
                    // requestChatDataMain rejects this model without invoking the provider or naming a response model.
                    if edit_request && attempts.may_retry() {
                        attempts.count_attempt();
                        continue;
                    }
                    HostReply::Llm(Err(ProviderFailure { category: FailureCategory::Sdk, stage: None, http_status: None,
                        sdk_message: Some(Text::from_str(BLOCKED_PLUGIN_MESSAGE, budget)?), body_failure: None }))
                }
                Attempt::Thrown(message) => HostReply::Failed { message: Text::from_units(message, budget)? },
                Attempt::Compatible(provider) => match send(provider, prompt, &mut session, &context, &plan.http_error_prefix, &transport,
                    &mut attempts, &mut flags, plan.direct, request.collect_plugin_stream, plan.progress.as_ref(),
                    schema.as_deref_mut().filter(|_| target.deferred_schema)).await? {
                    Dispatch::Retry => continue,
                    Dispatch::Done(reply) => reply,
                },
            };
            let mut model = match &target.attempt {
                Attempt::Compatible(CompatibleProvider::Plugin(config)) => Some(config.model_label()),
                _ => None,
            };
            let advance = match &mut reply {
                HostReply::Llm(Ok(output)) if output.shape == OutputShape::Text => {
                    let text = output.texts.first_mut().ok_or_else(|| invalid("aux-output"))?;
                    if plan.after_request {
                        use super::owner::AfterRequest;
                        match super::owner::replace_after_text(text, plan.mode, port, cancel, budget).await {
                            Ok(AfterRequest::Unchanged) => {}
                            Ok(AfterRequest::Replace(value)) => *text = value,
                            // A failed main Send can show the primitive. It is never a usable summary or prompt.
                            Ok(AfterRequest::Fallback(_)) => return plugin_error(None, None, budget).map(Answer::terminal),
                            Err(error) => return replacer_error(error, budget),
                        }
                    }
                    let echo = !plan.before_request && !plan.after_request
                        && matches!(target.attempt, Attempt::Compatible(CompatibleProvider::Echo(_)));
                    let retry = loop {
                        let current = updates.as_mut().and_then(|rx| rx.borrow_and_update().clone());
                        let banned = current.as_deref().unwrap_or(&plan.banned).matches(text, budget)?;
                        drop(current);
                        // An edit during matching invalidates the verdict before a paid retry.
                        if let Some(rx) = updates.as_ref() {
                            if rx.has_changed().map_err(|_| StageError::Cancelled)? { continue; }
                        }
                        if !banned || !echo { break banned; }
                        // Echo is deterministic. Hold its answer and retest only after a settings change.
                        if let Some(updates) = updates.as_mut() {
                            tokio::select! { biased;
                                _ = cancel.cancelled() => return Ok(Answer { reply: aborted(budget)?, model: None, flags }),
                                changed = updates.changed() => changed.map_err(|_| StageError::Cancelled)?,
                            }
                        } else {
                            drop(reply);
                            cancel.cancelled().await;
                            return Ok(Answer { reply: aborted(budget)?, model: None, flags });
                        }
                    };
                    if retry {
                        attempts.count_attempt();
                        continue;
                    }
                    let blank = plan.blank_fallback && text.trim(budget)?.len_units() == 0;
                    if !blank && model.is_none() { model = target.explicit.clone(); }
                    if let Attempt::Ollama(ollama) = &target.attempt {
                        model.get_or_insert_with(|| if ollama.cloud.is_some() { "ollama-cloud".into() } else { "ollama-hosted".into() });
                    }
                    blank
                }
                // A noRetry result ends the entire fallback list and names an explicitly selected model before its own.
                HostReply::Llm(Err(_)) if flags.no_retry => {
                    model = target.explicit.clone().or(model);
                    false
                }
                // The hooks and the rules on a reply apply only to one buffered text.
                HostReply::Llm(Ok(_)) => {
                    if model.is_none() { model = target.explicit.clone(); }
                    false
                }
                // Ollama HTTP errors throw in requestChatData. HypaV3 represents that throw as a failed dependency.
                HostReply::Llm(Err(failure)) => model.is_none() && !matches!(target.attempt, Attempt::Ollama(_))
                    && failure.category != FailureCategory::Cancelled,
                _ => false,
            };
            // A tool can have changed the library. Its request never moves on to another model.
            if advance && index + 1 < count && !session.tools_ran() {
                if let Attempt::Compatible(provider) = &mut target.attempt { provider.return_tools(&mut session.offered); }
                let delay = attempts.fallback_wait_ms(flags.server_error == Some(true));
                if delay != 0 && wait(cancel, delay).await.is_err() {
                    return Ok(Answer { reply: aborted(budget)?, model: None, flags: ReplyFlags::default() });
                }
                break;
            }
            return Ok(Answer { reply, model, flags });
        }
    }
    Err(invalid("aux-request-model"))
}

fn invalid(reason: &'static str) -> StageError { StageError::Invalid(Cow::Borrowed(reason)) }

pub(super) fn aborted(budget: &Budget) -> Result<HostReply, StageError> {
    Ok(sub_request::returned_cancelled(Text::from_str("Aborted", budget)?))
}

const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);

// The caller reads the terminal snapshot. Without a progress view, defer intermediate delivery until the provider finishes.
struct Accept<'a> { progress: Option<&'a Progress>, ready_at: tokio::time::Instant }

impl<'a> Accept<'a> {
    pub(super) fn new(progress: Option<&'a Progress>) -> Self { Self { progress, ready_at: tokio::time::Instant::now() } }
}

#[async_trait]
impl OutputSink for Accept<'_> {
    fn stream_ready_at(&self) -> Option<tokio::time::Instant> { Some(self.ready_at) }
    async fn stream_due(&mut self, pending: bool) -> StreamDue {
        if !pending || self.progress.is_none() { std::future::pending::<()>().await; }
        tokio::time::sleep_until(self.ready_at).await;
        StreamDue::Snapshot
    }
    async fn credit(&mut self) -> Result<(), ConsumerStop> { Ok(()) }
    async fn offer(&mut self, snapshot: Arc<Snapshot>) -> OfferResult {
        if let (Some(progress), false, Ir::Text(text)) = (self.progress, snapshot.terminal, &snapshot.value) {
            progress(saved_text(text));
            self.ready_at = tokio::time::Instant::now() + PROGRESS_INTERVAL;
        }
        OfferResult::Accepted
    }
}

async fn stream_ollama(request: &SubRequest, config: &MemoryRequestConfig<'_>, limits: TransportLimits, transport: &TransportContext,
    progress: Option<&Progress>) -> Result<HostReply, StageError> {
    let budget = &transport.budget;
    let cancel = &transport.cancel;
    if cancel.is_cancelled() { return aborted(budget); }
    let body = sub_request::body(request, config, true, budget)?;
    let mut sink = Accept::new(progress);
    let mut delivery = Delivery::new(transport, &mut sink);
    let result = ollama_transport::streamed_sub_request(&body, &config.ollama, config.cloud, limits, &mut delivery, transport).await;
    match result {
        Ok(()) => completed(delivery.settle(Ok(())).last_accepted, None, budget, cancel),
        Err(error) => sub_request::failure(error, Text::from_str(THROWN_ABORT, budget)?, false, budget),
    }
}

fn completed(reply: Option<Arc<Snapshot>>, speakers: Option<Vec<MessageRole>>, budget: &Budget, cancel: &Cancellation)
    -> Result<HostReply, StageError> {
    if cancel.is_cancelled() { return aborted(budget); }
    let reply = reply.ok_or_else(|| invalid("aux-delivery"))?;
    let (texts, shape) = match (&reply.value, reply.multiline_role) {
        (Ir::Text(text), None) => (vec![text.copy(budget)?], if reply.buffered { OutputShape::Text } else { OutputShape::Streamed }),
        (Ir::Undefined, None) if !reply.buffered && reply.terminal => (vec![Text::from_str("", budget)?], OutputShape::Streamed),
        (Ir::Array(lines), Some(role)) if reply.buffered => {
            let mut texts = Vec::with_capacity(lines.as_slice().len());
            for line in lines.as_slice() {
                let Ir::Text(text) = line else { return Err(invalid("aux-output")); };
                texts.push(text.copy(budget)?);
            }
            let roles = speakers.unwrap_or_else(|| vec![role; texts.len()]);
            if roles.len() != texts.len() { return Err(invalid("aux-output")); }
            (texts, OutputShape::Multiline(roles))
        }
        _ => return Err(invalid("aux-output")),
    };
    Ok(HostReply::Llm(Ok(ProviderOutput { texts, shape,
        thoughts: Vec::new(), tool_calls: Vec::new(), usage: None, finish: None })))
}

async fn wait(cancel: &Cancellation, wait_ms: u32) -> Result<(), Failure> {
    tokio::select! { biased;
        _ = cancel.cancelled() => Err(Failure::Cancelled),
        _ = tokio::time::sleep(Duration::from_millis(u64::from(wait_ms))) => Ok(()),
    }
}

enum Dispatch { Retry, Done(HostReply) }

/// The stream of a caller that rejects one by its shape, without granting a read.
fn unread_stream(budget: &Budget) -> Result<HostReply, StageError> {
    Ok(HostReply::Llm(Ok(ProviderOutput { texts: vec![Text::from_str("", budget)?], shape: OutputShape::Streamed,
        thoughts: Vec::new(), tool_calls: Vec::new(), usage: None, finish: None })))
}

async fn send(provider: &mut CompatibleProvider, prompt: Vec<PromptMessage>, session: &mut ToolSession, context: &AuxContext<'_>, http_error_prefix: &str,
    transport: &TransportContext, attempts: &mut BufferedAttempts, flags: &mut ReplyFlags, direct: bool,
    collect_plugin_stream: bool, progress: Option<&Progress>, schema: Option<&mut prepare::RequestSchema>) -> Result<Dispatch, StageError> {
    let budget = context.budget;
    let cancel = &transport.cancel;
    if cancel.is_cancelled() { return aborted(budget).map(Dispatch::Done); }
    // Claude answers a batch with a stream. No batch is created for a caller that does not read one.
    if !collect_plugin_stream && matches!(provider, CompatibleProvider::Anthropic(config) if config.is_batch()) {
        return unread_stream(budget).map(Dispatch::Done);
    }
    let mut sink = Accept::new(progress);
    let mut speakers = None;
    let (outcome, overloaded, allow_retry) = if let CompatibleProvider::NovelList(config) = provider {
        let (outcome, roles) = Box::pin(super::novellist_transport::generate_speakers(prompt, config, context.limits, transport, &mut sink)).await;
        speakers = Some(roles);
        flags.json_result = matches!(outcome.settlement,
            Settlement::Failed(Failure::Provider { detail: Some("novellist-json"), .. }));
        (outcome, false, true)
    } else if let CompatibleProvider::Plugin(config) = provider {
        use plugin_transport::Reply;
        match Box::pin(plugin_transport::start_request(prompt, config, context.plugin_port.as_deref(), transport, collect_plugin_stream, &mut None)).await {
            Ok(Reply::Stream { .. }) if !collect_plugin_stream => {
                if cancel.is_cancelled() { return aborted(budget).map(Dispatch::Done); }
                return unread_stream(budget).map(Dispatch::Done);
            }
            Ok(Reply::Stream { mut reply }) => {
                let first = Box::pin(plugin_transport::first_delta(&mut reply, transport, &mut sink)).await;
                let outcome = match first {
                    Ok(first) => Box::pin(plugin_transport::generate_streamed(reply, first, context.limits, transport, &mut sink)).await,
                    Err(error) => Delivery::new(transport, &mut sink).settle(Err(error)),
                };
                (outcome, false, false)
            }
            result => {
                let result = result.map(|reply| match reply { Reply::Buffered(text) => text, _ => unreachable!() });
                let retry = result.as_ref().is_err_and(plugin_transport::retryable);
                flags.no_retry = result.as_ref().is_err_and(plugin_transport::refuses_retry);
                (super::provider_http::deliver(result, context.limits, transport, &mut sink).await, false, retry)
            }
        }
    } else {
        let tools = provider.attempt_tools(Some(&mut *session));
        provider.generate_with_tools(prompt, tools, schema, context.limits, transport, &mut sink).await
    };
    if let Some(port) = &context.plugin_port {
        for alert in session.take_alerts() {
            port.call(HostCall::Dialog(PageCall::Error(Ir::Text(Text::from_str(&alert, budget)?))), cancel, budget).await;
        }
    }
    if !allow_retry {
        // Kobold failures and Horde poll failures return noRetry. A failed Horde fetch throws instead.
        if let (CompatibleProvider::TextTemplate(config), Settlement::Failed(Failure::Provider { category, .. })) =
            (&*provider, &outcome.settlement) {
            if config.is_horde() && *category == "network" {
                return Ok(Dispatch::Done(HostReply::Failed { message: Text::from_str("Failed to fetch", budget)? }));
            }
            flags.no_retry = true;
        }
    } else {
        flags.server_error = if overloaded { Some(true) }
            else if matches!(provider, CompatibleProvider::Anthropic(config) if !config.is_streaming())
                && matches!(outcome.settlement, Settlement::Failed(Failure::Provider { category: "http", .. })) { Some(false) }
            else { None };
        // Direct calls skip the outer retry policy. Google can repeat its own wire request.
        let retry = !(direct || session.tools_ran())
            || matches!(provider, CompatibleProvider::Gemini(config) if config.has_retry_request());
        if let (true, Settlement::Failed(failure)) = (retry, &outcome.settlement) {
            let offered = outcome.last_accepted.is_some() || outcome.in_flight.is_some();
            // requestChatData waits after a server error even if the failure exhausts the retry count.
            let overload_wait = attempts.overload_wait_ms(overloaded);
            let next = attempts.after_failure(failure, overloaded, offered);
            let wait_ms = match next { Next::Retry { wait_ms } => overload_wait.saturating_add(wait_ms), Next::Stop => overload_wait };
            if wait_ms != 0 { let _ = wait(cancel, wait_ms).await; }
            // The signal is read only when the loop tries again.
            if next != Next::Stop { return Ok(Dispatch::Retry); }
        }
    }
    let gemini = matches!(provider, CompatibleProvider::Gemini(_));
    let reply = match outcome.settlement {
        Settlement::Normal => {
            if let Some(reply) = &outcome.last_accepted {
                flags.finish = match &reply.value {
                    // Each choice keeps its place, also when none names a reason. The speakers of NovelList have no reasons.
                    Ir::Array(choices) if reply.finish.is_empty() && speakers.is_none() => vec![None; choices.as_slice().len()].into(),
                    _ => reply.finish.clone(),
                };
            }
            completed(outcome.last_accepted, speakers, budget, cancel)
        }
        // requestGoogle calls fetchNative, which rejects when the signal aborts the request.
        Settlement::Cancelled(_) if gemini => Ok(HostReply::Failed { message: Text::from_str(THROWN_ABORT, budget)? }),
        Settlement::Cancelled(_) => aborted(budget),
        Settlement::ConsumerCancelled => Err(invalid("aux-delivery")),
        Settlement::Failed(Failure::Provider { category: "type", detail: Some("cohere-request" | "chat-template" | "json-schema" | "thrown" | "tool-loop"), message: Some(message), .. }) =>
            Ok(HostReply::Failed { message: Text::from_units(&message, budget)? }),
        Settlement::Failed(Failure::Provider { detail: Some("unsupported-reply"), .. }) if matches!(provider,
            CompatibleProvider::TextTemplate(_) | CompatibleProvider::NovelAi(_) | CompatibleProvider::NovelList(_)
            | CompatibleProvider::LegacyInstruct(_) | CompatibleProvider::Cohere(_)) =>
            Ok(HostReply::Failed { message: Text::from_str("Invalid provider response", budget)? }),
        // A send shows `String(error)` of the error that ends a batch, and a caller here gets the error itself.
        Settlement::Failed(Failure::Provider { detail: None, message: Some(message), .. }) if matches!(provider,
            CompatibleProvider::Anthropic(config) if config.is_batch()) => {
            let class: Vec<u16> = "Error: ".encode_utf16().collect();
            let message: &[u16] = if message == class[..5] { &[] } else { message.strip_prefix(class.as_slice()).unwrap_or(&message) };
            Ok(HostReply::Failed { message: Text::from_units(message, budget)? })
        }
        // A thrown fetch or stream read cannot advance to another fallback model.
        Settlement::Failed(failure) if !allow_retry && !flags.no_retry => match failed(failure, http_error_prefix, budget)? {
            HostReply::Llm(Err(ProviderFailure { sdk_message: Some(message), .. })) => Ok(HostReply::Failed { message }),
            HostReply::Unsupported(reason) => Ok(HostReply::Failed { message: Text::from_str(&reason, budget)? }),
            reply => Ok(reply),
        },
        Settlement::Failed(failure) => failed(failure, http_error_prefix, budget),
    }?;
    Ok(Dispatch::Done(reply))
}

const THROWN_ABORT: &str = "This operation was aborted";

// The `{ type: 'fail' }` result TS returns for a failed compatible request. It has no transport stage, so the
// memory policies read it as a returned failure rather than a thrown HTTP error.
fn failed(failure: Failure, http_error_prefix: &str, budget: &Budget) -> Result<HostReply, StageError> {
    let (category, status, message) = match failure {
        Failure::Provider { category: "plugin", detail, message, .. } => return plugin_error(detail, message, budget),
        Failure::Provider { category: "type", detail: Some("plugin-request" | "anthropic-request"), message: Some(message), .. } =>
            return Ok(HostReply::Failed { message: Text::from_units(&message, budget)? }),
        Failure::Provider { category, detail, status, message: Some(message), prefix, .. } => {
            let category = match category { "http" => FailureCategory::Http, "network" => FailureCategory::Network,
                "decode" => FailureCategory::Decode, _ => return Ok(HostReply::Unsupported(Cow::Borrowed(detail.unwrap_or(category)))) };
            let mut units: Vec<u16> = if prefix.is_some() { http_error_prefix.encode_utf16().collect() } else { Vec::new() };
            units.extend(message);
            (category, status, Text::from_units(&units, budget)?)
        }
        // The native readers do not read this reply.
        Failure::Provider { category, detail, .. } => return Ok(HostReply::Unsupported(Cow::Borrowed(detail.unwrap_or(category)))),
        Failure::Network { .. } => (FailureCategory::Network, None, Text::from_str("Failed to fetch", budget)?),
        Failure::Decode(_) => (FailureCategory::Decode, None, Text::from_str("Response decoding failed", budget)?),
        Failure::InvalidHost => (FailureCategory::InvalidHost, None, Text::from_str("Invalid URL", budget)?),
        Failure::Userinfo => (FailureCategory::Userinfo, None, Text::from_str("Request URL includes credentials", budget)?),
        Failure::Type { operation, .. } =>
            (FailureCategory::Type(Cow::Borrowed(operation)), None, Text::from_str(&format!("Invalid request ({operation})"), budget)?),
        Failure::Sdk { message, .. } => (FailureCategory::Sdk, None, message),
        Failure::Http { status_code, message, .. } => (FailureCategory::Http, Some(status_code), message),
        Failure::Cancelled => return aborted(budget),
        Failure::Limit(kind) => return Err(StageError::Limit(Cow::Borrowed(kind))),
        Failure::Allocation => return Err(Error::Allocation.into()),
        Failure::Compat { error, .. } => return Err(error.into()),
        Failure::ConsumerCancelled | Failure::Consumer { .. } | Failure::DeliveryUnknown => return Err(invalid("aux-delivery")),
    };
    Ok(HostReply::Llm(Err(ProviderFailure { category, stage: None, http_status: status, sdk_message: Some(message), body_failure: None })))
}
