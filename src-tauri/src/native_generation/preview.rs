use super::{
    cbs::HostCapture,
    inputs::{truth, unsupported, PreparationError, PreparationSnapshot},
    ollama_transport::{self as transport, Failure, Stage},
    owner::{self, CompatibleProvider, Diagnostic, OwnerHost, OwnerLimits, ReadyConfig},
    preparation_owner::{self, CompletionValue, OwnerError, Resources},
    prepare::{unescape_messages, PreparedSend},
    service,
};
use risunest_ir::{chat::PromptMessage, json, Budget, OwnedVec, Value as Ir};
use serde::Deserialize;
use serde_json::Value;
use std::sync::{atomic::AtomicBool, Arc};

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

// What only a run with a store write or a host exchange can do; TS previews these. Static, before preparation.
pub(super) fn admit(snapshot: &PreparationSnapshot, kind: PreviewKind) -> Result<(), PreparationError> {
    if snapshot.host.as_ref().is_some_and(HostCapture::has_edit_process) {
        return Err(unsupported("plugins.editProcess"));
    }
    if kind == PreviewKind::Body && snapshot.host.as_ref().is_some_and(HostCapture::has_before_request) {
        return Err(unsupported("plugins.beforeRequest"));
    }
    // The owned run keeps embeddings in the device store's cache.
    if super::memory::hanurai_active(snapshot) || super::memory::hypa_v2_active(snapshot)
        || super::memory::hypa_v3_similarity_active(snapshot) || super::memory::legacy_hypa_remote_active(snapshot) {
        return Err(unsupported("memory-cache"));
    }
    Ok(())
}

/// The owned preparation of the send `snapshot` describes, with fresh draws and no cache, embedding port or stop. Its
/// variable and memory plans are dropped.
pub(super) async fn prepare(snapshot: PreparationSnapshot, kind: PreviewKind, host: &OwnerHost, port: Option<Arc<super::host_port::HostPort>>) -> Outcome {
    let operation = match preparation_owner::admit(Arc::new(())) {
        Ok(operation) => operation,
        Err(error) => return Outcome::Preparation(service::owner_error(&OwnerError::Http(error))),
    };
    let cancel = operation.cancel().clone();
    let document = port.clone();
    let resources = match Resources::for_snapshot(operation, OwnerLimits::production().transport, host, None, None) {
        Ok(resources) => resources.with_plugin_port(port),
        Err(error) => return Outcome::Preparation(service::owner_error(&OwnerError::Http(error))),
    };
    let preparing = preparation_owner::prepare(snapshot, resources);
    tokio::pin!(preparing);
    let result = if let Some(port) = document {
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
    let budget = match Budget::new(limits.compat, Arc::new(AtomicBool::new(false))) {
        Ok(budget) => budget,
        Err(_) => return Outcome::Preparation(PreparationError::Invalid("preview-limits".into())),
    };
    let result = match kind {
        PreviewKind::Prompt => {
            let messages = prepared.before_request.as_deref().or(prepared.buffered_messages.as_deref()).unwrap_or_default();
            prompt(messages, &budget).map(Outcome::Prompt)
        }
        PreviewKind::Body => match service::preview_config(&mut prepared, &snapshot, host) {
            Ok(ReadyConfig::Ollama(config)) => transport::preview(&prepared, &config.captured(), config.cloud(),
                &ollama_source(&snapshot.root), ollama_stream(&snapshot).as_ref(), limits.transport, &budget),
            // `requestEcho` ignores `previewBody`: it waits, then the preview shows its answer.
            Ok(ReadyConfig::Compatible { provider: CompatibleProvider::Echo(config), .. }) => config.preview(&budget).await
                .map(|text| String::from_utf16_lossy(&text.units().collect::<Vec<_>>())),
            Ok(ReadyConfig::Compatible { provider, messages, before_request }) => body(provider, messages, before_request, &budget),
            Err(error) => return Outcome::Preparation(error),
        }.map(|text| Outcome::Body(escaped(&snapshot, text))),
    };
    result.unwrap_or_else(|failure| Outcome::Request(owner::transport_failure(&failure)))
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
fn body(provider: CompatibleProvider, mut messages: Vec<PromptMessage>, before_request: bool, budget: &Budget) -> Result<String, Failure> {
    if !before_request { unescape_messages(&mut messages, budget).map_err(|error| transport::at(Stage::Request, error))?; }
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
