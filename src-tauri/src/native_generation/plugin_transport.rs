use super::{
    cbs::PluginProvider,
    host_port::{HostAnswer, HostPort, ProviderReply},
    inputs::{unsupported, PreparationError},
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
    pub(super) fn capture(source: &dyn Source, budget: &Budget, model: &str, mode: &'static str, provider: &PluginProvider)
        -> Result<Self, PreparationError> {
        let flags = if model == "custom" {
            let id = Text::from_str(model, budget).map_err(|_| unsupported("requestBudget"))?;
            catalog::describe(&id, source, budget).map_err(super::profile::build_error)?.flags
        } else {
            PluginProvider::flags(provider.model_for(model).ok_or_else(|| unsupported("model"))?)
        };
        let projected = Projected::capture(source, flags, budget).map_err(|_| unsupported("requestBudget"))?.with_mode(mode);
        Ok(Self { name: provider.name.clone(), registered: provider.registered, projected })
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
        HostAnswer::Lost => plugin("lost", Some("Plugin sandbox terminated".encode_utf16().collect())),
        HostAnswer::Failed { message } => plugin("thrown", Some(super::owner::units(&message))),
        _ => plugin("result", None),
    }
}

fn rejected(text: &Text) -> Failure {
    diagnostic("decode", Stage::BufferedJson, Some("plugin-rejected"), None, Some(super::owner::units(text)))
}

fn request(error: Error) -> Failure { transport::at(Stage::Request, error) }

fn build_failure(error: BuildError, config: &PluginConfig, budget: &Budget) -> Failure {
    match error {
        BuildError::Budget(error) => request(error),
        BuildError::Thrown(text) => diagnostic("type", Stage::Request, Some("plugin-request"), None, Some(super::owner::units(&text))),
        BuildError::Unsupported(name) => diagnostic("unsupported", Stage::Request, Some(name), None, None),
        BuildError::Fail(_) => {
            let message = format!("Plugin Error from {}: {{}}", super::preparation_effects::saved_text(&config.projected.current_provider));
            Text::from_str(&message, budget).map_or_else(request, |text| rejected(&text))
        }
    }
}

pub(super) enum Reply<'a> {
    Buffered(Text),
    Stream { reply: ProviderReply<'a>, first: Option<Text> },
}

enum Unit { Success(Text), Open { chunked: bool }, Delta(Text), End }

async fn receive(reply: &mut ProviderReply<'_>, budget: &Budget, streaming: bool) -> Result<Unit, Failure> {
    let (mut value, chunk) = reply.next_chunk().await.map_err(failure)?;
    let kind = value.take(b"kind", budget).map_err(request)?;
    let kind = match &kind { Some(Value::Text(kind)) => kind.as_unicode(), _ => None };
    let text = value.take(b"value", budget).map_err(request)?;
    match (streaming, chunk, kind, text) {
        (false, false, Some("success"), Some(Value::Text(text))) => Ok(Unit::Success(text)),
        (false, false, Some("fail"), Some(Value::Text(text))) => Err(rejected(&text)),
        (false, chunked, Some("open"), None) => Ok(Unit::Open { chunked }),
        (true, true, Some("delta"), Some(Value::Text(text))) => Ok(Unit::Delta(text)),
        (true, false, Some("end"), None) => Ok(Unit::End),
        (true, false, Some("error"), Some(Value::Text(text))) => Err(diagnostic("decode", Stage::StreamJson,
            Some("stream-reply"), None, Some(super::owner::units(&text)))),
        _ => Err(failure(HostAnswer::Invalid)),
    }
}

async fn request_provider<'a>(messages: Vec<PromptMessage>, config: &PluginConfig, port: Option<&'a HostPort>,
    context: &'a TransportContext) -> Result<(Unit, ProviderReply<'a>), Failure> {
    let budget = &context.budget;
    let port = port.ok_or_else(|| failure(HostAnswer::Lost))?;
    let name = Text::from_str(&config.name, budget).map_err(request)?;
    // An absent legacy provider returns the page's localized missing-provider result before applyParameters.
    let argument = if config.registered {
        config.projected.argument(messages, budget).map_err(|error| build_failure(error, config, budget))?
    } else { Value::Null };
    let mut reply = port.provider(name, argument, &context.cancel, budget).map_err(failure)?;
    let first = receive(&mut reply, budget, false).await?;
    Ok((first, reply))
}

// These callers reject streams by shape. Do not wait for a first delta, which may never arrive.
pub(super) async fn buffered(messages: Vec<PromptMessage>, config: &PluginConfig, port: Option<&HostPort>,
    context: &TransportContext) -> Result<Option<Text>, Failure> {
    match request_provider(messages, config, port, context).await?.0 {
        Unit::Success(text) => Ok(Some(text)),
        Unit::Open { .. } => Ok(None),
        _ => unreachable!(),
    }
}

pub(super) async fn start<'a>(messages: Vec<PromptMessage>, config: &PluginConfig, port: Option<&'a HostPort>,
    context: &'a TransportContext) -> Result<Reply<'a>, Failure> {
    let budget = &context.budget;
    let (first, mut reply) = request_provider(messages, config, port, context).await?;
    match first {
        Unit::Success(text) => Ok(Reply::Buffered(text)),
        Unit::Open { chunked: false } => Err(failure(HostAnswer::Invalid)),
        Unit::Open { chunked: true } => {
            let first = match receive(&mut reply, budget, true).await? {
                Unit::Delta(text) => Some(text),
                Unit::End => None,
                _ => unreachable!(),
            };
            Ok(Reply::Stream { reply, first })
        }
        _ => unreachable!(),
    }
}

pub(super) fn retryable(failure: &Failure) -> bool {
    matches!(failure, Failure::Provider { detail: Some("plugin-rejected"), .. })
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
    let mut pending = true;
    loop {
        if latest.len_units() >= limits.max_output_value_units { return Err(Failure::Limit("output-value-units")); }
        let unit = {
            let pull = receive(&mut reply, budget, true);
            tokio::pin!(pull);
            if let Some(ready) = pending.then(|| delivery.stream_ready()).flatten() {
                tokio::select! { biased;
                    _ = ready => {
                        publish(&latest, delivery, limits, budget).await?;
                        pending = false;
                        pull.await
                    }
                    unit = &mut pull => unit,
                }
            } else { pull.await }
        };
        match unit {
            Ok(Unit::Delta(delta)) => {
                latest.append(&delta).map_err(request)?;
                pending = true;
            }
            Ok(Unit::End) => return delivery.publish_snapshot(Value::Text(latest), limits, false, true).await,
            Err(error) => {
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
