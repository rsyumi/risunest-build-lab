use super::{
    inputs::{self, PreparationError, PreparationSnapshot},
    memory_http::{Executor, Operation},
    ollama_decode::Cancellation,
    ollama_transport::TransportLimits,
    owner_response::{descriptor, stage_error, Refusal},
    prepare, preparation_owner, profile,
};
use crate::persistent_store::generation::FailureDescriptor;
use risunest_ir::{provider::HttpRequestSpec, stage::{HostRequest, StageError}, Budget, Text};
use risunest_providers::catalog;
use risunest_tokenizer::counter::google::{Answer, GoogleCloud};
use std::sync::{Arc, OnceLock};
use tokio::sync::Semaphore;

/// `tokenize(result)`, which TS runs on every reply it applies, completed streams included, before it looks at
/// auto-continue. Under the Google count API it asks for the reply text when the session's answers do not cover it.
pub(super) struct OutputCount {
    cloud: GoogleCloud,
    text: Text,
    request: HttpRequestSpec,
    #[cfg(test)]
    origin: Option<url::Url>,
}

/// The count TS asks for `result` under the current settings, or `None` when its answer is kept or another tokenizer
/// counts it. A kept answer that TS cannot build an array from throws again, as the request's would.
pub(super) fn request(snapshot: &PreparationSnapshot, result: Text, budget: &Budget) -> Result<Option<OutputCount>, Refusal> {
    let refused = |error: PreparationError| match error {
        PreparationError::Unsupported(name) => Refusal::Failed(descriptor("unsupported-output", Some(&name), Some("output"))),
        _ => Refusal::Failed(descriptor("invalid", Some("output-count"), Some("output"))),
    };
    let model = &snapshot.preset["aiModel"];
    if !model.as_str().is_some_and(|id| catalog::is_direct_gemini(id) || id.starts_with("pluginmodel:::")
        || id.starts_with("xcustom:::")) { return Ok(None); }
    let db = inputs::effective_settings(snapshot).map_err(refused)?;
    let Some(cloud) = profile::google_count(snapshot, &db, budget).map_err(refused)? else { return Ok(None) };
    if let Some(total) = cloud.cached(&result, budget).map_err(stage_error)? {
        total.length().map_err(stage_error)?;
        return Ok(None);
    }
    let HostRequest::Http(request) = cloud.request(&result, budget).map_err(stage_error)? else {
        return Err(Refusal::Failed(descriptor("invalid", Some("output-count"), Some("output"))));
    };
    Ok(Some(OutputCount { cloud, text: result, request, #[cfg(test)] origin: None }))
}

impl OutputCount {
    /// Sends the count to a test's loopback server in place of Google.
    #[cfg(test)]
    pub(super) fn send_to(mut self, origin: Option<url::Url>) -> Self {
        self.origin = origin;
        self
    }
}

/// Sends the count for the applied reply before its row is committed, so the row keeps TS's stage timing. A 200 keeps
/// its answer for the session and any other status leaves the text to Gemma, whose count nothing reads. A request that
/// fails is the error TS throws after the row; a Stop keeps the row, as TS does.
pub(super) async fn send(count: OutputCount, transport: TransportLimits, stop: &Cancellation) -> Result<(), FailureDescriptor> {
    static SLOTS: OnceLock<Arc<Semaphore>> = OnceLock::new();
    let failed = || descriptor("tokenizer", Some("google_count_failed"), Some("output"));
    let refused = |error: StageError| match stage_error(error) { Refusal::Failed(failure) => failure, Refusal::Cancelled => failed() };
    #[cfg(test)]
    let origin = count.origin.clone();
    let OutputCount { cloud, text, request, .. } = count;
    let operation = Operation::new(SLOTS.get_or_init(|| Arc::new(Semaphore::new(64))).clone(), prepare::PREPARATION_LIMITS)
        .map_err(|_| failed())?;
    let mut executor = Executor::new(operation.clone(), preparation_owner::http_limits(transport)).map_err(|_| failed())?;
    let exchange = executor.execute(request, Some(stop));
    #[cfg(test)]
    let envelope = match origin {
        Some(origin) => super::memory_http::OPENAI_MEMORY_LOOPBACK.scope(origin, exchange).await,
        None => exchange.await,
    };
    #[cfg(not(test))]
    let envelope = exchange.await;
    let reply = executor.resume(envelope.map_err(|_| failed())?, |reply| reply).map_err(|_| failed())?;
    match cloud.answer(&text, reply, operation.budget()) {
        Ok(Answer::Api(total)) => total.length().map(drop).map_err(refused),
        Ok(Answer::Gemma) | Err(StageError::Cancelled) => Ok(()),
        // A failed `fetch` throws out of `tokenize`.
        Err(StageError::Host(_)) => Err(failed()),
        Err(error) => Err(refused(error)),
    }
}
