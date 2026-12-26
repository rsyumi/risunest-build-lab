use super::{
    cbs::PluginProvider,
    host_port::{HostAnswer, HostPort, ProviderReply, REQUEST_LIMIT},
    inputs::{budget_error, PreparationError},
    ollama_transport::{self as transport, Delivery, Failure, Outcome, OutputSink, Stage, TransportContext, TransportLimits},
    provider_http::diagnostic,
};
use risunest_ir::{chat::PromptMessage, Budget, Error, Text, Value};
use risunest_providers::{catalog::{self, Source}, common::BuildError, plugin::Projected};

pub(super) use risunest_providers::plugin::FIELDS;

pub(super) struct PluginConfig {
    name: String,
    registered: bool,
    projected: Projected,
}

impl PluginConfig {
    /// Without a captured provider the page answers that the selected one is missing.
    pub(super) fn capture(source: &dyn Source, budget: &Budget, model: &str, mode: &'static str, provider: Option<&PluginProvider>)
        -> Result<Self, PreparationError> {
        let flags = if let Some(record) = provider.and_then(|provider| provider.model_for(model)) {
            PluginProvider::flags(record)
        } else {
            let id = Text::from_str(model, budget).map_err(budget_error)?;
            catalog::describe(&id, source, budget).map_err(super::profile::build_error)?.flags
        };
        let projected = Projected::capture(source, flags, budget).map_err(budget_error)?.with_mode(mode);
        let name = provider.map_or_else(|| super::preparation_effects::saved_text(&projected.current_provider), |provider| provider.name.clone());
        Ok(Self { name, registered: provider.is_some_and(|provider| provider.registered), projected })
    }

    pub(super) fn retained_bytes(&self) -> usize { self.name.len() + self.projected.retained_bytes() }

    pub(super) fn retry_count(&self) -> u32 { self.projected.retry_count }
    pub(super) fn first_system_only(&self) -> bool { self.projected.first_system_only() }
    pub(super) fn model_label(&self) -> String { super::preparation_effects::saved_text(&self.projected.ai_model) }
}

fn failure(error: HostAnswer) -> Failure {
    let plugin = |detail, message| diagnostic("plugin", Stage::Request, Some(detail), None, message);
    match error {
        HostAnswer::Cancelled => Failure::Cancelled,
        HostAnswer::Limit => plugin("limit", None),
        HostAnswer::RequestLimit => plugin(REQUEST_LIMIT, None),
        HostAnswer::Lost => plugin("lost", Some("Plugin sandbox terminated".encode_utf16().collect())),
        HostAnswer::Failed { message } => plugin("thrown", Some(super::owner::units(&message))),
        _ => plugin("result", None),
    }
}

fn rejected(text: &Text, detail: &'static str) -> Failure {
    diagnostic("decode", Stage::BufferedJson, Some(detail), None, Some(super::owner::units(text)))
}

const REJECTED: &str = "plugin-rejected";
const REJECTED_FOR_GOOD: &str = "plugin-no-retry";

fn request(error: Error) -> Failure { transport::at(Stage::Request, error) }

fn build_failure(error: BuildError, config: &PluginConfig, budget: &Budget) -> Failure {
    match error {
        BuildError::Budget(error) => request(error),
        BuildError::Thrown(text) => diagnostic("type", Stage::Request, Some("plugin-request"), None, Some(super::owner::units(&text))),
        BuildError::Unsupported(name) => diagnostic("unsupported", Stage::Request, Some(name), None, None),
        BuildError::Fail(_) => {
            let message = format!("Plugin Error from {}: {{}}", super::preparation_effects::saved_text(&config.projected.current_provider));
            Text::from_str(&message, budget).map_or_else(request, |text| rejected(&text, REJECTED))
        }
    }
}

pub(super) enum Reply<'a> {
    Buffered(Text),
    Stream { reply: ProviderReply<'a> },
}

enum Unit { Success(Text), Open { chunked: bool }, Delta(Text), End }

async fn receive(reply: &mut ProviderReply<'_>, budget: &Budget, streaming: bool) -> Result<Unit, Failure> {
    let (mut value, chunk) = reply.next_chunk().await.map_err(failure)?;
    let kind = value.take(b"kind", budget).map_err(request)?;
    let kind = match &kind { Some(Value::Text(kind)) => kind.as_unicode(), _ => None };
    let text = value.take(b"value", budget).map_err(request)?;
    match (streaming, chunk, kind, text) {
        (false, false, Some("success"), Some(Value::Text(text))) => Ok(Unit::Success(text)),
        (false, false, Some("fail"), Some(Value::Text(text))) => {
            let no_retry = matches!(value.take(b"noRetry", budget).map_err(request)?, Some(Value::Bool(true)));
            Err(rejected(&text, if no_retry { REJECTED_FOR_GOOD } else { REJECTED }))
        }
        (false, chunked, Some("open"), None) => Ok(Unit::Open { chunked }),
        (true, true, Some("delta"), Some(Value::Text(text))) => Ok(Unit::Delta(text)),
        (true, false, Some("end"), None) => Ok(Unit::End),
        (true, false, Some("error"), Some(Value::Text(text))) => Err(diagnostic("decode", Stage::StreamJson,
            Some("stream-reply"), None, Some(super::owner::units(&text)))),
        _ => Err(failure(HostAnswer::Invalid)),
    }
}

pub(super) async fn start<'a>(messages: Vec<PromptMessage>, config: &PluginConfig, port: Option<&'a HostPort>,
    context: &'a TransportContext, sink: &mut dyn OutputSink) -> Result<Reply<'a>, Failure> {
    let result = start_request(messages, config, port, context, true).await?;
    // A read error after Open belongs to the accepted stream, even before any delta.
    if matches!(result, Reply::Stream { .. }) { sink.stream_opened(); }
    Ok(result)
}

pub(super) async fn start_request<'a>(messages: Vec<PromptMessage>, config: &PluginConfig, port: Option<&'a HostPort>,
    context: &'a TransportContext, read_stream: bool) -> Result<Reply<'a>, Failure> {
    let budget = &context.budget;
    let port = port.ok_or_else(|| failure(HostAnswer::Lost))?;
    let name = Text::from_str(&config.name, budget).map_err(request)?;
    // An absent legacy provider returns the page's localized missing-provider result before applyParameters.
    let argument = if config.registered {
        config.projected.argument(messages, budget).map_err(|error| build_failure(error, config, budget))?
    } else { Value::Null };
    let mut reply = port.provider_in_turn(name, argument, read_stream, &context.cancel, budget).await.map_err(failure)?;
    match receive(&mut reply, budget, false).await? {
        Unit::Success(text) => Ok(Reply::Buffered(text)),
        Unit::Open { chunked: false } if read_stream => Err(failure(HostAnswer::Invalid)),
        Unit::Open { .. } => Ok(Reply::Stream { reply }),
        _ => unreachable!(),
    }
}

pub(super) async fn first_delta(reply: &mut ProviderReply<'_>, context: &TransportContext) -> Result<Option<Text>, Failure> {
    receive(reply, &context.budget, true).await.map(|unit| match unit {
        Unit::Delta(text) => Some(text),
        Unit::End => None,
        _ => unreachable!(),
    })
}

pub(super) fn retryable(failure: &Failure) -> bool {
    matches!(failure, Failure::Provider { detail: Some(REJECTED), .. })
}

/// The provider answered with a failure that it does not want to be asked about again.
pub(super) fn refuses_retry(failure: &Failure) -> bool {
    matches!(failure, Failure::Provider { detail: Some(REJECTED_FOR_GOOD), .. })
}

async fn publish(latest: &Text, delivery: &mut Delivery<'_>, limits: TransportLimits, budget: &Budget) -> Result<(), Failure> {
    let text = latest.copy(budget).map_err(request)?;
    delivery.publish_snapshot(Value::Text(text), limits, false, false).await
}

async fn stream(mut reply: ProviderReply<'_>, first: Option<Text>, limits: TransportLimits, context: &TransportContext,
    delivery: &mut Delivery<'_>) -> Result<(), Failure> {
    let budget = &context.budget;
    let Some(mut latest) = first else {
        // An explicit empty delta still runs editoutput. A stream with no deltas has no value to process.
        return delivery.publish_snapshot(Value::Undefined, limits, false, true).await;
    };
    let too_long = |length: usize| length >= limits.max_output_value_units;
    if too_long(latest.len_units()) { return Err(Failure::Limit("output-value-units")); }
    let mut pending = true;
    loop {
        super::ollama_transport::next_read(budget)?;
        let unit = {
            let pull = receive(&mut reply, budget, true);
            tokio::pin!(pull);
            loop {
                let Some(ready) = pending.then(|| delivery.stream_ready()).flatten() else { break pull.await };
                tokio::select! { biased;
                    _ = ready => {
                        if delivery.stream_stopping() { break Err(Failure::Cancelled); }
                        publish(&latest, delivery, limits, budget).await?;
                        pending = delivery.stream_kept()?;
                    }
                    unit = &mut pull => break unit,
                }
            }
        };
        let unit = match unit {
            Ok(Unit::Delta(delta)) if too_long(latest.len_units().saturating_add(delta.len_units())) => Err(Failure::Limit("output-value-units")),
            unit => unit,
        };
        match unit {
            Ok(Unit::Delta(delta)) => {
                latest.append(&delta).map_err(request)?;
                delivery.stream_updated();
                pending = true;
            }
            Ok(Unit::End) => return delivery.publish_snapshot(Value::Text(latest), limits, false, true).await,
            Err(error) => {
                drop(reply);
                if pending && !context.cancel.is_cancelled() { publish(&latest, delivery, limits, budget).await?; }
                return Err(error);
            }
            _ => unreachable!(),
        }
    }
}

pub(super) async fn generate_streamed(reply: ProviderReply<'_>, first: Option<Text>, limits: TransportLimits,
    context: &TransportContext, sink: &mut dyn OutputSink) -> Outcome {
    let mut delivery = Delivery::new(context, sink);
    let result = stream(reply, first, limits, context, &mut delivery).await;
    delivery.settle(result)
}
