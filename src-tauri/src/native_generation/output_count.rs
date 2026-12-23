use super::{
    inputs::{PreparationError, PreparationSnapshot},
    memory_http::{Executor, Operation},
    ollama_decode::Cancellation,
    ollama_transport::TransportLimits,
    operation::FollowUp,
    owner_response::{descriptor, stage_error, AutoContinue, Refusal},
    prepare, preparation_owner, profile,
};
use crate::persistent_store::generation::FailureDescriptor;
use risunest_ir::{provider::HttpRequestSpec, stage::{HostReply, HostRequest, StageError}, Budget, Text};
use risunest_providers::embeddings::Failure;
use risunest_tokenizer::counter::google::{Answer, GoogleCloud};
use std::sync::{Arc, OnceLock};
use tokio::sync::Semaphore;

/// Keep the semantic result until the owner can count it. The reply must be durable before a slow
/// tokenizer or an unanswered Google request can be interrupted by Stop.
pub(super) struct OutputCount {
    cloud: Option<GoogleCloud>,
    text: Text,
    budget: Budget,
    automatic: Option<AutoContinue>,
    #[cfg(test)]
    origin: Option<url::Url>,
}

pub(super) fn request(snapshot: &PreparationSnapshot, text: Text, budget: &Budget)
    -> Result<Option<OutputCount>, Refusal> {
    let automatic = AutoContinue::capture(snapshot, &text, budget)?;
    // The model comes from the preset. Google credentials, its count setting and custom models are root fields.
    let cloud = profile::google_count(snapshot, &snapshot.root, budget).map_err(|error| match error {
        PreparationError::Unsupported(name) => Refusal::Failed(descriptor("unsupported-output", Some(&name), Some("output"))),
        _ => Refusal::Failed(descriptor("invalid", Some("output-count"), Some("output"))),
    })?;
    if cloud.is_none() && automatic.is_none() { return Ok(None); }
    Ok(Some(OutputCount { cloud, text, budget: budget.clone(), automatic, #[cfg(test)] origin: None }))
}

enum CountStep {
    Done(Option<FollowUp>),
    Google { cloud: GoogleCloud, text: Text, request: HttpRequestSpec, automatic: Option<AutoContinue> },
}

impl OutputCount {
    /// Sends the count to a test's loopback server in place of Google.
    #[cfg(test)]
    pub(super) fn send_to(mut self, origin: Option<url::Url>) -> Self {
        self.origin = origin;
        self
    }

    fn start(self) -> Result<CountStep, Refusal> {
        let Self { cloud, text, budget, automatic, .. } = self;
        let tokens = match cloud {
            None => None,
            Some(cloud) => match cloud.cached(&text, &budget).map_err(stage_error)? {
                Some(total) => Some(total.length().map_err(stage_error)?),
                None => {
                    let HostRequest::Http(request) = cloud.request(&text, &budget).map_err(stage_error)? else {
                        return Err(Refusal::Failed(descriptor("invalid", Some("output-count"), Some("output"))));
                    };
                    return Ok(CountStep::Google { cloud, text, request, automatic });
                }
            },
        };
        Ok(CountStep::Done(match automatic { Some(plan) => plan.follow_up(&text, tokens)?, None => None }))
    }
}

pub(super) async fn send(count: OutputCount, transport: TransportLimits, stop: &Cancellation) -> Result<Option<FollowUp>, FailureDescriptor> {
    if stop.is_cancelled() { return Ok(None); }
    let result = run(count, transport, stop).await;
    if stop.is_cancelled() { return Ok(None); }
    match result {
        Ok(follow_up) => Ok(follow_up),
        Err(Refusal::Cancelled) => Ok(None),
        Err(Refusal::Failed(failure)) => Err(failure),
    }
}

async fn exchange(request: HttpRequestSpec, transport: TransportLimits, stop: &Cancellation) -> Result<(Operation, HostReply), Failure> {
    static SLOTS: OnceLock<Arc<Semaphore>> = OnceLock::new();
    let operation = Operation::new(SLOTS.get_or_init(|| Arc::new(Semaphore::new(64))).clone(), prepare::PREPARATION_LIMITS)?;
    let mut executor = Executor::new(operation.clone(), preparation_owner::http_limits(transport))?;
    let envelope = executor.execute(request, Some(stop)).await?;
    let reply = executor.resume(envelope, |reply| reply)?;
    Ok((operation, reply))
}

/// The Google count an output trigger waits for. The response worker owns its thread, so it waits here.
pub(super) fn answer_trigger(request: HttpRequestSpec, transport: TransportLimits, stop: &Cancellation, #[cfg(test)] origin: Option<url::Url>)
    -> Result<HostReply, StageError> {
    let exchange = exchange(request, transport, stop);
    #[cfg(test)]
    let exchanged = match origin {
        Some(origin) => futures::executor::block_on(super::memory_http::OPENAI_MEMORY_LOOPBACK.scope(origin, exchange)),
        None => futures::executor::block_on(exchange),
    };
    #[cfg(not(test))]
    let exchanged = futures::executor::block_on(exchange);
    if stop.is_cancelled() { return Err(StageError::Cancelled); }
    exchanged.map(|(_, reply)| reply).map_err(super::memory_retrieval::terminal_failure)
}

async fn run(count: OutputCount, transport: TransportLimits, stop: &Cancellation) -> Result<Option<FollowUp>, Refusal> {
    let failed = || Refusal::Failed(descriptor("tokenizer", Some("google_count_failed"), Some("output")));
    let worker = |_| Refusal::Failed(descriptor("stage", Some("response-worker"), Some("output")));
    #[cfg(test)]
    let origin = count.origin.clone();
    let (cloud, text, request, automatic) = match tokio::task::spawn_blocking(move || count.start()).await.map_err(worker)?? {
        CountStep::Done(follow_up) => return Ok(follow_up),
        CountStep::Google { cloud, text, request, automatic } => (cloud, text, request, automatic),
    };
    if stop.is_cancelled() { return Ok(None); }
    let exchange = exchange(request, transport, stop);
    #[cfg(test)]
    let exchanged = match origin {
        Some(origin) => super::memory_http::OPENAI_MEMORY_LOOPBACK.scope(origin, exchange).await,
        None => exchange.await,
    };
    #[cfg(not(test))]
    let exchanged = exchange.await;
    let (operation, reply) = exchanged.map_err(|_| failed())?;
    if stop.is_cancelled() { return Ok(None); }
    tokio::task::spawn_blocking(move || {
        // A 200 populates the session memo. Only an automatic continuation needs Gemma on a non-200.
        let tokens = match cloud.answer(&text, reply, operation.budget()) {
            Ok(Answer::Api(total)) => Some(total.length().map_err(stage_error)?),
            Ok(Answer::Gemma) => None,
            Err(StageError::Host(_)) => return Err(failed()),
            Err(error) => return Err(stage_error(error)),
        };
        match automatic { Some(plan) => plan.follow_up(&text, tokens), None => Ok(None) }
    }).await.map_err(worker)?
}
