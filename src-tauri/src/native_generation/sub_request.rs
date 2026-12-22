use super::{
    ollama_decode::Cancellation,
    ollama_transport::{self as transport, BufferedOllamaRequest, CapturedOllamaConfig, CloudRequest, Failure, Stage, Think, ThinkLevel, TransportLimits},
    prepare,
};
use risunest_ir::{chat::{copy_value, PromptMessage, Role}, provider::{FailureCategory, FailureStage, OutputShape, ProviderFailure, ProviderOutput},
    stage::{HostReply, StageError, SubRequest}, Budget, Error, OwnedVec, Text, Value};
use std::borrow::Cow;

// Resolved from the admitted Ollama sub-model and the send's captured effective user identity.
pub(crate) struct MemoryRequestConfig<'a> {
    pub user_name: Text,
    pub direct: bool,
    pub character_name: Option<&'a Text>,
    // A hook or formatter has already prepared the content for the provider.
    pub prepared: Option<&'a [PromptMessage]>,
    pub ollama: CapturedOllamaConfig<'a>,
    pub(super) cloud: Option<&'a CloudRequest>,
}

fn property(object: &mut OwnedVec<(Text, Value)>, key: &str, value: Value, budget: &Budget) -> Result<(), StageError> {
    object.push((Text::from_str(key, budget)?, value))?;
    Ok(())
}
pub(super) fn body(request: &SubRequest, config: &MemoryRequestConfig<'_>, streaming: bool, budget: &Budget) -> Result<Value, StageError> {
    let mut messages = OwnedVec::new(budget)?;
    for message in config.prepared.unwrap_or(&request.messages) {
        budget.work(1)?;
        if matches!(message.role, Role::Function | Role::Other) { continue; }
        let mut wire = OwnedVec::new(budget)?;
        property(&mut wire, "role", Value::Text(Text::from_str(message.role.name(), budget)?), budget)?;
        let content = match message.own_content() {
            Some(content) => copy_value(content, 0, budget)?,
            None if config.direct || config.prepared.is_some() => Value::Text(message.content.copy(budget)?),
            None => Value::Text(prepare::unescape_text(&message.content, budget)?),
        };
        property(&mut wire, "content", content, budget)?;
        messages.push(Value::Object(wire))?;
    }
    let mut body = OwnedVec::new(budget)?;
    property(&mut body, "model", Value::Text(Text::from_str(config.ollama.model, budget)?), budget)?;
    property(&mut body, "messages", Value::Array(messages), budget)?;
    property(&mut body, "stream", Value::Bool(streaming), budget)?;
    if let Some(think) = config.ollama.think {
        let value = match think {
            Think::Boolean(value) => Value::Bool(value),
            Think::Level(level) => Value::Text(Text::from_str(match level { ThinkLevel::Low => "low", ThinkLevel::Medium => "medium", ThinkLevel::High => "high" }, budget)?),
        };
        property(&mut body, "think", value, budget)?;
    }
    Ok(Value::Object(body))
}

pub(super) fn returned_cancelled(message: Text) -> HostReply {
    HostReply::Llm(Err(ProviderFailure { category: FailureCategory::Cancelled, stage: Some(FailureStage::Request),
        sdk_message: Some(message), http_status: None, body_failure: None }))
}

pub(super) fn completed(value: Value, cancel: &Cancellation, aborted: Text, hypa_v3: bool, budget: &Budget)
    -> Result<HostReply, StageError> {
    // requestChatData checks the signal again only after the provider has returned successfully.
    if cancel.is_cancelled() { return Ok(returned_cancelled(aborted)); }
    let text = match value {
        Value::Text(text) => text,
        // The transport can return an array after unstringlizing an Ollama response. HypaV3 must receive
        // this as a failed dependency so the memory policy can publish earlier summaries.
        _ if hypa_v3 => return Ok(HostReply::Failed {
            message: Text::from_str("Invalid Ollama summary response (message.content must be text)", budget)?,
        }),
        _ => return Err(StageError::Invalid(Cow::Borrowed("memory-output"))),
    };
    Ok(HostReply::Llm(Ok(ProviderOutput { texts: vec![text], shape: OutputShape::Text,
        thoughts: Vec::new(), tool_calls: Vec::new(), usage: None, finish: None })))
}

pub(super) fn failure(failure: Failure, aborted: Text, hypa_v3: bool, budget: &Budget) -> Result<HostReply, StageError> {
    let message = match failure {
        Failure::Cancelled => aborted,
        Failure::Http { status_code, message, .. } if hypa_v3 => {
            return Ok(HostReply::Llm(Err(ProviderFailure { category: FailureCategory::Http, stage: Some(FailureStage::Headers),
                sdk_message: Some(message), http_status: Some(status_code), body_failure: None })));
        }
        Failure::Http { message, .. } | Failure::Sdk { message, .. } => message,
        Failure::Compat { error: Error::Syntax { byte }, .. } => Text::from_str(&format!("Invalid JSON at byte {byte}"), budget)?,
        Failure::Compat { stage: Stage::Headers | Stage::Transform, error: Error::Type { operation: "object-to-primitive" } } =>
            Text::from_str("Cannot convert object to primitive value", budget)?,
        Failure::Compat { error, .. } => return Err(error.into()),
        Failure::Limit(kind) => return Err(StageError::Limit(Cow::Borrowed(kind))),
        Failure::Allocation => return Err(Error::Allocation.into()),
        Failure::Network { .. } => Text::from_str("Failed to fetch", budget)?,
        Failure::Provider { category: "plugin", detail, message, .. } => return super::aux_request::plugin_error(detail, message, budget),
        Failure::Provider { .. } => return Err(StageError::Invalid(Cow::Borrowed("memory-provider"))),
        Failure::Type { operation, .. } => Text::from_str(&format!("Invalid Ollama response ({operation})"), budget)?,
        Failure::Decode(_) => Text::from_str("Response decoding failed", budget)?,
        Failure::InvalidHost => Text::from_str("Invalid URL", budget)?,
        Failure::Userinfo => Text::from_str("Request URL includes credentials", budget)?,
        Failure::ConsumerCancelled | Failure::Consumer { .. } | Failure::DeliveryUnknown =>
            return Err(StageError::Invalid(Cow::Borrowed("memory-delivery"))),
    };
    Ok(HostReply::Failed { message })
}

// The operation budget belongs to the host; caller cancellation is a separate dependency outcome.
pub(crate) async fn execute(request: &SubRequest, config: &MemoryRequestConfig<'_>, limits: TransportLimits,
    context: &transport::TransportContext, hypa_v3: bool) -> Result<HostReply, StageError> {
    let budget = &context.budget;
    let cancel = &context.cancel;
    let returned_abort = Text::from_str("Aborted", budget)?;
    if cancel.is_cancelled() { return Ok(returned_cancelled(returned_abort)); }
    let thrown_abort = Text::from_str("This operation was aborted", budget)?;
    let body = body(request, config, false, budget)?;
    let wire = BufferedOllamaRequest { body: &body, messages: config.prepared.unwrap_or(&request.messages),
        user_name: &config.user_name, character_name: config.character_name };
    match transport::buffered(wire, &config.ollama, config.cloud, limits, context).await {
        Ok(value) => completed(value, cancel, returned_abort, hypa_v3, budget),
        Err(error) => failure(error, thrown_abort, hypa_v3, budget),
    }
}
