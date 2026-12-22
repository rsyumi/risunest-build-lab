use super::{
    cbs::HostCapture,
    host_port::HostPort,
    inputs::{truth, unsupported, PreparationError, PreparationSnapshot},
    ollama_transport::{self as transport, Failure, Stage, TransportContext},
    owner::{self, CompatibleProvider, Diagnostic, OwnerHost, OwnerLimits, ReadyConfig},
    preparation_effects::saved_text,
    preparation_owner::{self, CompletionValue, OwnerError, Resources},
    prepare::{unescape_messages, PreparedOllamaTurn, PreparedSend, RequestSchema},
    service,
};
use risunest_ir::{chat::PromptMessage, json, Budget, OwnedVec, Value as Ir};
use serde::Deserialize;
use serde_json::Value;
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum PreviewKind { Prompt, Body }

/// What a preview of one send shows. The body holds the provider key as the TS preview does, so it goes only to the
/// caller and has no `Debug`.
pub(super) enum Outcome {
    /// `previewFormated` as JSON: the prompt machine's message list before the request reformats it.
    Prompt(String),
    /// `previewBody`: the provider's own preview string.
    Body(String),
    /// The start trigger set `stopSending`.
    Stopped,
    Preparation(PreparationError),
    Request(Diagnostic),
}

// Refuse missing capabilities before preparation can run any plugin.
pub(super) fn admit(snapshot: &PreparationSnapshot, kind: PreviewKind, has_port: bool) -> Result<(), PreparationError> {
    if !has_port {
        if snapshot.host.as_ref().is_some_and(HostCapture::has_edit_process) {
            return Err(unsupported("plugins.editProcess"));
        }
        if kind == PreviewKind::Body && snapshot.host.as_ref().is_some_and(HostCapture::has_before_request) {
            return Err(unsupported("plugins.beforeRequest"));
        }
    }
    if super::memory::summary_page_calls(snapshot) { return Err(unsupported("plugins")); }
    // The owned run keeps embeddings in the device store's cache.
    if super::memory::hanurai_active(snapshot) || super::memory::hypa_v2_active(snapshot)
        || super::memory::hypa_v3_similarity_active(snapshot) || super::memory::legacy_hypa_preview_needs_cache(snapshot) {
        return Err(unsupported("memory-cache"));
    }
    Ok(())
}

/// The owned preparation of the send `snapshot` describes, with fresh draws and no cache, embedding port or stop. Its
/// variable and memory plans are dropped.
pub(super) async fn prepare(snapshot: PreparationSnapshot, kind: PreviewKind, host: &OwnerHost, port: Option<Arc<HostPort>>) -> Outcome {
    let operation = match preparation_owner::admit(Arc::new(())) {
        Ok(operation) => operation,
        Err(error) => return Outcome::Preparation(service::owner_error(&OwnerError::Http(error))),
    };
    let cancel = operation.cancel().clone();
    let resources = match Resources::for_snapshot(operation, OwnerLimits::production().transport, host, None, None) {
        Ok(resources) => resources.with_plugin_port(port.clone()),
        Err(error) => return Outcome::Preparation(service::owner_error(&OwnerError::Http(error))),
    };
    let preparing = preparation_owner::prepare(snapshot, resources);
    tokio::pin!(preparing);
    let result = if let Some(port) = &port {
        tokio::select! { biased;
            _ = port.closed() => { cancel.cancel(); preparing.await }
            result = &mut preparing => result,
        }
    } else { preparing.await };
    let (value, _retention) = result.into_parts();
    let diagnostic = service::completion_diagnostic(&value);
    let CompletionValue::Prepared { snapshot, attempt } = value else {
        return Outcome::Preparation(diagnostic.unwrap_or_else(|| PreparationError::Invalid("preparation-terminal".into())));
    };
    let mut prepared = match attempt.result {
        Ok(PreparedSend::Turn(prepared)) => prepared,
        Ok(PreparedSend::Stopped) => return Outcome::Stopped,
        Err(error) => return Outcome::Preparation(error),
    };
    let limits = OwnerLimits::production();
    let context = match TransportContext::new(limits.compat, cancel.clone()) {
        Ok(context) => context,
        Err(_) => return Outcome::Preparation(PreparationError::Invalid("preview-limits".into())),
    };
    if kind == PreviewKind::Prompt {
        let messages = prepared.before_request.as_deref().or(prepared.buffered_messages.as_deref()).unwrap_or_default();
        return prompt(messages, &context.budget).map(Outcome::Prompt)
            .unwrap_or_else(|failure| Outcome::Request(owner::transport_failure(&failure)));
    }
    let config = match service::preview_config(&mut prepared, &snapshot, host) {
        Ok(config) => config,
        Err(error) => return Outcome::Preparation(error),
    };
    let rendering = render_body(&snapshot, &mut prepared, config, port.as_deref(), &context);
    let result = if let Some(port) = &port {
        tokio::select! { biased;
            _ = port.closed() => { cancel.cancel(); Err(owner::transport_failure(&Failure::Cancelled)) }
            result = rendering => result,
        }
    } else { rendering.await };
    result.map(Outcome::Body).unwrap_or_else(Outcome::Request)
}

async fn render_body(snapshot: &PreparationSnapshot, prepared: &mut PreparedOllamaTurn, config: ReadyConfig,
    port: Option<&HostPort>, context: &TransportContext) -> Result<String, Diagnostic> {
    let budget = &context.budget;
    let replace = |messages| owner::replace_before_request(messages, port, context);
    let raw = match config {
        ReadyConfig::Ollama(config) => {
            let replaced = if let Some(messages) = prepared.before_request.take() {
                Some(replace(messages).await.map_err(|error| error.diagnostic("replacer-before"))?)
            } else { None };
            transport::format_messages(prepared, replaced, budget).map_err(|failure| owner::transport_failure(&failure))?;
            transport::preview(prepared, &config.captured(), config.cloud(), &ollama_source(&snapshot.root),
                ollama_stream(snapshot).as_ref(), OwnerLimits::production().transport, budget)
        }
        ReadyConfig::Compatible { provider, messages, before_request, first_system, .. } => {
            let messages = if before_request {
                replace(messages).await.map_err(|error| error.diagnostic("replacer-before"))?
            } else { messages };
            owner::check_first_system(first_system, &messages).map_err(|failure| owner::transport_failure(&failure))?;
            match provider {
                // `requestEcho` ignores `previewBody`: it waits, then the preview shows its answer.
                CompatibleProvider::Echo(config) => config.preview(budget).await.map(|text| saved_text(&text)),
                provider => Box::pin(body(provider, messages, before_request, prepared.schema.as_mut(), context)).await,
            }
        }
    }.map_err(|failure| owner::transport_failure(&failure))?;
    // The page applies afterRequest to the same escaped body it receives for display.
    Ok(escaped(snapshot, raw))
}

fn prompt(messages: &[PromptMessage], budget: &Budget) -> Result<String, Failure> {
    let at = |error| transport::at(Stage::Request, error);
    let mut values = OwnedVec::new(budget).map_err(at)?;
    for message in messages { values.push(message.to_value(budget).map_err(at)?).map_err(at)?; }
    let text = json::stringify(&Ir::Array(values), budget).map_err(at)?
        .ok_or(Failure::Type { stage: Stage::Request, operation: "serialize-request" })?;
    Ok(text.as_unicode().expect("JSON.stringify escapes isolated units").to_owned())
}

// The owned dispatch's unescape, then the family's own request build.
async fn body(mut provider: CompatibleProvider, mut messages: Vec<PromptMessage>, before_request: bool,
    schema: Option<&mut RequestSchema>, context: &TransportContext) -> Result<String, Failure> {
    let budget = &context.budget;
    if !before_request { unescape_messages(&mut messages, budget).map_err(|error| transport::at(Stage::Request, error))?; }
    if let CompatibleProvider::OpenAiCompatible(config) = &mut provider {
        config.resolve_openrouter(OwnerLimits::production().transport, context).await?;
    }
    provider.apply_schema(schema, true, budget)?;
    let text = match &provider {
        CompatibleProvider::OpenAiCompatible(config) => super::openai_transport::preview(messages, config, budget)?,
        CompatibleProvider::Anthropic(config) => super::anthropic_transport::preview(messages, config, budget)?,
        CompatibleProvider::Gemini(config) => config.preview(messages, budget)?,
        CompatibleProvider::Mistral(config) => config.preview(messages, budget)?,
        CompatibleProvider::TextTemplate(config) => config.preview(messages, budget)?,
        CompatibleProvider::NovelAi(config) => config.preview(budget)?,
        CompatibleProvider::NovelList(config) => config.preview(messages, budget)?,
        CompatibleProvider::LegacyInstruct(config) => config.preview(budget)?,
        CompatibleProvider::Echo(_) => unreachable!("an Echo preview has no request body"),
        CompatibleProvider::Cohere(config) => config.preview(messages, budget)?,
        CompatibleProvider::Plugin(_) => return Ok(r#"{"error":"Plugin is not supported in preview mode"}"#.to_owned()),
    };
    text.as_unicode().map(str::to_owned).ok_or(Failure::Type { stage: Stage::Request, operation: "serialize-request" })
}

// `requestChatData` applies `risuEscape` to a successful result when the chatroom escapes its output, and the body
// preview is such a result.
fn escaped(snapshot: &PreparationSnapshot, body: String) -> String {
    if !truth(&snapshot.history.character["escapeOutput"]) { return body; }
    body.chars().map(|unit| match unit { '{' => '\u{e9b8}', '}' => '\u{e9b9}', '(' => '\u{e9ba}', ')' => '\u{e9bb}', unit => unit }).collect()
}

// `db.ollamaModelSource`, which database loading defaults from the selected models.
fn ollama_source(root: &Value) -> Value {
    match root.get("ollamaModelSource") {
        Some(source) if !source.is_null() => source.clone(),
        _ => Value::from(if root["aiModel"] == "ollama-cloud" || root["subModel"] == "ollama-cloud" { "cloud" } else { "local" }),
    }
}

// `db.useStreaming && arg.useStreaming` as `requestChatDataMain` sets it: the stored value when it is falsy, otherwise the
// reserved delivery, which `escapeOutput` turns off; none when it is not stored.
fn ollama_stream(snapshot: &PreparationSnapshot) -> Option<Value> {
    snapshot.root.get("useStreaming").map(|value| if truth(value) { Value::Bool(snapshot.requested_streaming()) } else { value.clone() })
}
