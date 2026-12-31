//! The embedding work a page asks for outside a Send, as its `HypaProcesser` does it: a search over documents through
//! the cache a Send uses, or the vectors alone. The page that asked runs a local model through the port of its call.

use super::{
    host_port::{HostAnswerPart, HostExchange, HostPort},
    memory_http::{Executor, Operation},
    memory_retrieval::{self, terminal_failure},
    owner::OwnerLimits,
    preparation_owner::{admit, embedding_call, http_limits, EmbeddingCaller, OwnerError},
    rng::{Dependency, DependencyCut},
    trigger_similarity::{local, settings},
};
use crate::{
    native_script::input_host::{self, HostEnd},
    persistent_store::{commands::hypa::native_cache::NativeCache, StoreError, StoreResult},
};
use risunest_ir::{json, stage::{HostRequest, StageError, Step}, Budget, OwnedVec, Text, Value as Ir};
use risunest_memory::{hanurai::{Retrieval, RetrievalOutput, ScoredDocument}, hypa_v1::{EmbeddingInput, EmbeddingPurpose, EmbeddingVector}};
use risunest_sync_wire::stamp::DecimalU64;
use serde::{Deserialize, Serialize};
use serde_json::{value::RawValue, Value};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use tauri::AppHandle;

fn invalid(name: &'static str) -> StageError { StageError::Invalid(name.into()) }

// A retrieval step can open the device store or commit a batch of vectors.
async fn advance<R: Retrieval + Send + 'static>(mut retrieval: R, operation: &Operation,
    next: impl FnOnce(&mut R, &Budget) -> Result<Step<RetrievalOutput>, StageError> + Send + 'static)
    -> Result<(R, Step<RetrievalOutput>), StageError> {
    let operation = operation.clone();
    tokio::task::spawn_blocking(move || {
        let step = next(&mut retrieval, operation.budget())?;
        Ok((retrieval, step))
    }).await.map_err(|_| invalid("embedding-task"))?
}

/// Embeds the documents the cache does not hold and ranks all of them for `query`. `requested` tells whether a
/// provider was asked.
#[allow(clippy::too_many_arguments)]
pub(super) async fn search(settings: &Value, documents: Vec<Text>, query: Text, operation: &Operation, cache: NativeCache,
    port: Option<&HostPort>, requested: &mut bool) -> Result<Vec<ScoredDocument>, StageError> {
    retrieve(settings, documents, Some(query), operation, cache, port, requested).await
}

/// Without a query it ends once the cache holds the documents.
#[allow(clippy::too_many_arguments)]
async fn retrieve(settings: &Value, documents: Vec<Text>, mut query: Option<Text>, operation: &Operation, cache: NativeCache,
    port: Option<&HostPort>, requested: &mut bool) -> Result<Vec<ScoredDocument>, StageError> {
    let budget = operation.budget();
    let retrieval = super::memory::search_retrieval(settings, DependencyCut::default(), Dependency::TriggerSearch, Some((operation, cache)), budget)?;
    let (mut retrieval, mut step) = advance(retrieval, operation, move |search, budget| search.prepare(documents, budget)).await?;
    loop {
        (retrieval, step) = match step {
            Step::Done(RetrievalOutput::Prepared) => {
                let Some(query) = query.take() else { return Ok(Vec::new()) };
                advance(retrieval, operation, move |search, budget| search.query(query, budget)).await?
            }
            Step::Done(RetrievalOutput::Scored(rows)) => return Ok(rows),
            Step::NeedsHost(HostRequest::Embed(request)) => {
                // The page's HypaProcesser finishes a started search on Stop. Hard cancellation still closes the port.
                let reply = embedding_call(request, port, operation, None, EmbeddingCaller::Emotion).await.map_err(|error| match error {
                    OwnerError::Http(error) => terminal_failure(error),
                    OwnerError::Stage(error) => error,
                    OwnerError::Join => invalid("embedding-task"),
                })?;
                advance(retrieval, operation, move |search, budget| search.resume(reply, budget)).await?
            }
            Step::NeedsHost(HostRequest::Http(request)) => {
                let mut executor = Executor::new(operation.clone(), http_limits(OwnerLimits::production().transport))
                    .map_err(terminal_failure)?;
                *requested = true;
                let response = executor.execute(request, None).await.map_err(terminal_failure)?;
                advance(retrieval, operation, move |search, budget| {
                    executor.resume(response, |reply| search.resume(reply, budget)).map_err(terminal_failure)?
                }).await?
            }
            Step::NeedsHost(_) => return Err(invalid("embedding-host")),
        };
    }
}

/// What `HypaProcesser` throws for a failed search.
pub(super) struct Failure {
    pub(super) message: String,
    /// It throws the message itself and not an `Error`.
    pub(super) thrown_text: bool,
}

impl Failure {
    /// `requested` tells whether a provider was asked.
    pub(super) fn new(error: StageError, settings: &Value, requested: bool) -> Self {
        let message = match error {
            StageError::Host(message) => String::from_utf16_lossy(&message),
            StageError::Invalid(name) | StageError::Unsupported(name) | StageError::Limit(name) => format!("Embedding failed ({name})"),
            _ => "Embedding failed".to_owned(),
        };
        // Voyage failures are always an Error, as are those of the page's own model.
        let voyage = settings["hypaModel"].as_str().is_some_and(super::memory::voyage_model);
        Self { message, thrown_text: requested && !voyage }
    }
}

fn operations() -> &'static Mutex<input_host::Operations> {
    static OPERATIONS: OnceLock<Mutex<input_host::Operations>> = OnceLock::new();
    OPERATIONS.get_or_init(Default::default)
}

/// Ends the calls of the outgoing document when the main document starts.
pub(crate) fn reset() { operations().lock().unwrap_or_else(PoisonError::into_inner).reset(); }

// It holds the page's keys, so it has no `Debug`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Request {
    /// The id the host exchanges of this call name.
    operation: String,
    /// The settings `HypaProcesser` reads, with its own model, URL and key in place of the stored ones.
    settings: Value,
    /// The JSON text of `{documents, query}` for a search, of `{documents}` to embed them ahead of one, and of
    /// `{texts, purpose}` for the vectors. A command string cannot carry the isolated surrogates this can.
    input: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Reply {
    /// `[text, score]` in ranked order. A surplus vector has no text, and a score JSON cannot hold is null.
    Scored(Box<RawValue>),
    Prepared,
    Vectors(Vec<Option<Vec<f64>>>),
    /// `thrown_text`: `HypaProcesser` throws the message itself and not an `Error`.
    #[serde(rename_all = "camelCase")]
    Failed { message: String, thrown_text: bool },
    Cancelled,
}

enum Input { Search { documents: Vec<Text>, query: Option<Text> }, Vector(Text, EmbeddingPurpose), Vectors(Vec<Text>, EmbeddingPurpose) }

impl Input {
    fn parse(input: &str, budget: &Budget) -> Result<Self, StageError> {
        let malformed = || invalid("embedding-input");
        let input = json::parse_json(input, budget)?;
        let texts = |value: &Ir| -> Result<Vec<Text>, StageError> {
            let Ir::Array(items) = value else { return Err(malformed()); };
            items.as_slice().iter().map(|item| match item { Ir::Text(text) => Ok(text.copy(budget)?), _ => Err(malformed()) }).collect()
        };
        if let Some(documents) = input.get(b"documents", budget)? {
            let query = match input.get(b"query", budget)? {
                None => None, Some(Ir::Text(query)) => Some(query.copy(budget)?), Some(_) => return Err(malformed()),
            };
            return Ok(Self::Search { documents: texts(documents)?, query });
        }
        let purpose = match input.get(b"purpose", budget)? {
            Some(Ir::Text(purpose)) if purpose.equals_ascii(b"document") => EmbeddingPurpose::Document,
            Some(Ir::Text(purpose)) if purpose.equals_ascii(b"query") => EmbeddingPurpose::Query,
            _ => return Err(malformed()),
        };
        Ok(match input.get(b"texts", budget)?.ok_or_else(malformed)? {
            Ir::Text(text) => Self::Vector(text.copy(budget)?, purpose),
            values => Self::Vectors(texts(values)?, purpose),
        })
    }
}

fn scored(rows: Vec<ScoredDocument>, budget: &Budget) -> Result<Reply, StageError> {
    let mut ranked = OwnedVec::new(budget)?;
    for row in rows {
        let mut pair = OwnedVec::new(budget)?;
        pair.push(row.document.map_or(Ir::Null, Ir::Text))?;
        pair.push(Ir::Number(row.score))?;
        ranked.push(Ir::Array(pair))?;
    }
    let text = json::stringify(&Ir::Array(ranked), budget)?;
    let text = text.as_ref().and_then(Text::as_unicode).ok_or_else(|| invalid("embedding-result"))?;
    Ok(Reply::Scored(RawValue::from_string(text.to_owned()).map_err(|_| invalid("embedding-result"))?))
}

fn vector(vector: &EmbeddingVector) -> Vec<f64> { (0..vector.len()).filter_map(|index| vector.value(index)).collect() }

async fn answer(request: &Request, operation: &Operation, cache: NativeCache, port: &HostPort, requested: &mut bool) -> Result<Reply, StageError> {
    let budget = operation.budget();
    let settings = settings(&request.settings);
    match Input::parse(&request.input, budget)? {
        Input::Search { documents, query } => {
            let ranked = query.is_some();
            let rows = retrieve(&settings, documents, query, operation, cache, Some(port), requested).await?;
            if ranked { scored(rows, budget) } else { Ok(Reply::Prepared) }
        }
        Input::Vector(text, purpose) => vectors(&settings, vec![EmbeddingInput::Scalar(text)], purpose, operation, port, requested).await,
        Input::Vectors(texts, purpose) => {
            let (target, ..) = super::memory::embedding_config(&settings, local(&settings), budget)?;
            let mut inputs = Vec::new();
            let mut start = 0;
            for &end in target.request_ends(&texts, purpose, budget)?.as_slice() {
                let mut batch = OwnedVec::new(budget)?;
                for text in &texts[start..end] { batch.push(text.copy(budget)?)?; }
                inputs.push(EmbeddingInput::Batch(batch));
                start = end;
            }
            vectors(&settings, inputs, purpose, operation, port, requested).await
        }
    }
}

async fn vectors(settings: &Value, inputs: Vec<EmbeddingInput>, purpose: EmbeddingPurpose, operation: &Operation, port: &HostPort,
    requested: &mut bool) -> Result<Reply, StageError> {
    let mut rows = Vec::new();
    for input in inputs {
        let embedded = memory_retrieval::embed(settings, local(settings), purpose, input, operation, Some(port),
            OwnerLimits::production().transport, None).await;
        let embedded = embedded.map_err(|failure| { *requested = failure.provider.is_some(); failure.error })?;
        rows.extend(embedded.as_slice().iter().map(|row| row.as_ref().map(vector)));
    }
    Ok(Reply::Vectors(rows))
}

async fn run(request: Request, cache: NativeCache) -> StoreResult<Reply> {
    let refused = |code: &str| StoreError::Validation { message: format!("native-embedding:{code}") };
    if request.operation.len() != 36 || uuid::Uuid::parse_str(&request.operation).is_err() { return Err(refused("operation")); }
    let finish = input_host::begin(operations(), &request.operation)?;
    let port = finish.port();
    let operation = admit(Arc::new(())).map_err(|_| refused("admission"))?;
    let mut requested = false;
    let mut work = Box::pin(answer(&request, &operation, cache, &port, &mut requested));
    let result = tokio::select! { biased;
        _ = port.closed() => {
            operation.cancel().cancel();
            (&mut work).await
        }
        result = &mut work => result,
    };
    drop(work);
    Ok(match result {
        Ok(reply) => reply,
        Err(StageError::Cancelled) => Reply::Cancelled,
        Err(error) => {
            let Failure { message, thrown_text } = Failure::new(error, &request.settings, requested);
            Reply::Failed { message, thrown_text }
        }
    })
}

#[tauri::command]
pub(crate) async fn native_embedding_search(app: AppHandle, request: Request) -> StoreResult<Reply> { let _command = risunest_ir::wait_span!("cmd:native_embedding_search");
    crate::native_log::logged("native_embedding_search", Box::pin(run(request, NativeCache::for_app(app))).await)
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn native_embedding_host_exchange(webview: tauri::Webview, operation: String, consumer: String, serve: bool,
    holding: Option<DecimalU64>, answer: Option<HostAnswerPart>, wait_ms: Option<u64>, close: bool) -> StoreResult<HostExchange> { let _command = risunest_ir::wait_span!("cmd:native_embedding_host_exchange");
    if webview.label() != "main" { return Err(StoreError::Validation { message: "native-embedding:host-access".into() }); }
    let end = close.then_some(HostEnd::Close);
    Box::pin(input_host::exchange(operations(), &operation, &consumer, serve, holding, answer, wait_ms, end)).await
}

#[cfg(test)]
#[path = "embedding_search_tests.rs"]
mod tests;
