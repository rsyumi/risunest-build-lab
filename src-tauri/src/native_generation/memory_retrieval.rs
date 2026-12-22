use super::{
    host_port::{HostAnswer, HostCall, HostPort},
    memory,
    memory_http::{Executor, Operation, arc_bytes},
    ollama_decode::{CancelOrigin, Cancellation},
    ollama_transport::TransportLimits,
    preparation_owner::{admit_tool, embedding_call, http_limits, EmbeddingCaller, OwnerError},
    tools::ToolsError,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use risunest_ir::{chat::{PromptMessage, Role}, Budget, Charge, OwnedVec, Text, Value};
use risunest_ir::stage::{EmbedRequest, HostReply, HostRequest, StageError, Step};
use risunest_memory::{hanurai::{Retrieval, RetrievalOutput, ScoredDocument}, hypa_v1::{EmbeddingBatch,
    EmbeddingInput, EmbeddingPurpose, EmbeddingRequest, EmbeddingService, EmbeddingTarget, EmbeddingVector,
    HypaV1Retrieval, ImmediateCache}};
use risunest_providers::embeddings::{self, CapturedConfig, Failure, Input, Output, Purpose, RemoteTarget, Service};
use risunest_services::exchange::{EmbedInput, EmbedPurpose, Reply};
use std::{mem::size_of, sync::{Arc, atomic::{AtomicUsize, Ordering}}};

pub(crate) struct CandidateCount {
    pub(crate) rows: AtomicUsize,
    _charge: Charge,
    operation: Operation,
}
impl CandidateCount {
    pub(crate) fn new(operation: &Operation) -> Result<Arc<Self>, Failure> {
        let charge = operation.budget().reserve_owned(arc_bytes::<Self>()?)?;
        Ok(Arc::new(Self { rows: AtomicUsize::new(0), _charge: charge, operation: operation.clone() }))
    }
    pub(crate) fn record(&self, rows: usize) -> Result<(), Failure> {
        self.operation.budget().work(1)?;
        self.rows.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |current| current.checked_add(rows))
            .map_err(|_| Failure::Limit("native-http-candidate-count"))?;
        Ok(())
    }
    pub(crate) fn reserve_result(&self) -> Result<(Charge, usize), Failure> {
        let bytes = self.rows.load(Ordering::Relaxed).checked_mul(size_of::<ScoredDocument>())
            .ok_or(Failure::Limit("native-http-result-bytes"))?;
        Ok((self.operation.budget().reserve_owned(bytes)?, bytes))
    }
}

pub(crate) fn terminal_failure(error: Failure) -> StageError {
    match error {
        Failure::Invalid(kind) => StageError::Invalid(kind.into()),
        Failure::Unsupported(kind) => StageError::Unsupported(kind.into()),
        Failure::Limit(kind) => StageError::Limit(kind.into()),
        Failure::Cancelled => StageError::Cancelled,
        _ => StageError::Invalid("native-memory-failure-class".into()),
    }
}

fn host_units(text: &Text, budget: &Budget) -> Result<(StageError, Charge), StageError> {
    budget.work(text.len_units())?;
    let bytes = text.len_units().checked_mul(size_of::<u16>()).ok_or_else(|| StageError::Limit("owned-bytes".into()))?;
    let mut charge = budget.reserve_owned(bytes)?;
    let mut units = Vec::new();
    units.try_reserve_exact(text.len_units()).map_err(|_| StageError::Limit("allocation".into()))?;
    if units.capacity() > text.len_units() {
        charge = budget.reserve_owned(units.capacity().checked_mul(size_of::<u16>()).ok_or_else(|| StageError::Limit("owned-bytes".into()))?)?;
    }
    units.extend(text.units());
    Ok((StageError::Host(units), charge))
}

pub(crate) struct Adapter<C> {
    capture: C,
    pending: Option<(Service, Purpose)>,
    terminal: bool,
    failure: Option<Failure>,
    host_charge: Option<Charge>,
    candidates: Arc<CandidateCount>,
}
impl<C: Fn(&Budget) -> Result<CapturedConfig, Failure>> Adapter<C> {
    pub(crate) fn new(capture: C, candidates: Arc<CandidateCount>) -> Self {
        Self { capture, pending: None, terminal: false, failure: None, host_charge: None, candidates }
    }
    pub(crate) fn take_failure(&mut self) -> Option<Failure> { self.failure.take() }
    fn failure(&mut self, error: Failure, budget: &Budget) -> StageError {
        self.terminal = true;
        self.pending = None;
        let result = match &error {
            Failure::Remote { diagnostic, .. } | Failure::Decode { diagnostic } | Failure::Transport { diagnostic } => host_units(diagnostic, budget),
            Failure::Invalid("voyage-api-key") => Text::from_str("A Voyage API Key is required.", budget)
                .map_err(StageError::from).and_then(|text| host_units(&text, budget)),
            Failure::Invalid("embedding-custom-url") => Text::from_str("Custom model requires a Custom Server URL", budget)
                .map_err(StageError::from).and_then(|text| host_units(&text, budget)),
            _ => return terminal_failure(error),
        };
        match result {
            Ok((stage, charge)) => { self.host_charge = Some(charge); self.failure = Some(error); stage }
            Err(error) => error,
        }
    }
    pub(crate) fn transfer(mut output: Output, budget: &Budget) -> Result<EmbeddingBatch, StageError> {
        let mut result = OwnedVec::new(budget)?;
        for slot in output.as_mut_slice() {
            budget.work(1)?;
            result.push(slot.take().map(EmbeddingVector::F64))?;
        }
        Ok(result)
    }
    fn settle(&mut self, service: Service, purpose: Purpose, result: Result<Step<Output>, Failure>, budget: &Budget) -> Result<Step<EmbeddingBatch>, StageError> {
        match result {
            Ok(Step::NeedsHost(request)) => { self.pending = Some((service, purpose)); Ok(Step::NeedsHost(request)) }
            Ok(Step::Done(output)) => {
                if purpose == Purpose::Document { self.candidates.record(output.as_slice().len()).map_err(|error| self.failure(error, budget))?; }
                match Self::transfer(output, budget) {
                    Ok(output) => Ok(Step::Done(output)),
                    Err(error) => { self.terminal = true; Err(error) }
                }
            }
            Err(error) => Err(self.failure(error, budget)),
        }
    }
    fn start(&mut self, target: EmbeddingTarget, purpose: Purpose, input: Input, budget: &Budget) -> Result<Step<EmbeddingBatch>, StageError> {
        budget.check()?;
        if self.terminal || self.pending.is_some() { return Err(self.failure(Failure::Invalid("native-http-adapter-pending"), budget)); }
        let config = (self.capture)(budget).map_err(|error| self.failure(error, budget))?;
        let target = RemoteTarget::capture(target.model(), None, Some(target.custom_endpoint()), None, budget)
            .map_err(|error| self.failure(error, budget))?;
        let mut service = Service::new();
        let result = service.run(embeddings::Request { target, config, purpose, input }, budget);
        self.settle(service, purpose, result, budget)
    }
}
impl<C: Fn(&Budget) -> Result<CapturedConfig, Failure>> EmbeddingService for Adapter<C> {
    fn embed(&mut self, request: EmbeddingRequest, budget: &Budget) -> Result<Step<EmbeddingBatch>, StageError> {
        let purpose = match request.purpose { EmbeddingPurpose::Document => Purpose::Document, EmbeddingPurpose::Query => Purpose::Query };
        let input = match request.input { EmbeddingInput::Scalar(text) => Input::Scalar(text), EmbeddingInput::Batch(texts) => Input::Batch(texts) };
        self.start(request.target, purpose, input, budget)
    }
    fn embed_document_groups(&mut self, target: EmbeddingTarget, groups: OwnedVec<OwnedVec<Text>>, budget: &Budget) -> Result<Step<EmbeddingBatch>, StageError> {
        self.start(target, Purpose::Document, Input::DocumentGroups(groups), budget)
    }
    fn resume(&mut self, reply: HostReply, budget: &Budget) -> Result<Step<EmbeddingBatch>, StageError> {
        budget.check()?;
        if self.terminal { return Err(self.failure(Failure::Invalid("native-http-adapter-terminal"), budget)); }
        let Some((mut service, purpose)) = self.pending.take() else { return Err(self.failure(Failure::Invalid("native-http-adapter-resume"), budget)); };
        let result = service.resume(reply, budget);
        self.settle(service, purpose, result, budget)
    }
}

const MAX_LOCAL_ROWS: usize = 64;
const MAX_LOCAL_DIMENSIONS: usize = 16_384;

#[derive(Default)]
struct LocalService {
    pending: Option<(usize, Charge)>,
    host_charge: Option<Charge>,
}

impl LocalService {
    fn decode(payload: &Value, rows: usize, budget: &Budget) -> Result<EmbeddingBatch, StageError> {
        let invalid = || StageError::Invalid("memory-local-embedding-response".into());
        let width = match payload.get(b"dimensions", budget)? {
            Some(Value::Number(width)) if width.fract() == 0.0 && *width >= 1.0 && *width <= MAX_LOCAL_DIMENSIONS as f64 => *width as usize,
            _ => return Err(invalid()),
        };
        let data = match payload.get(b"data", budget)? {
            Some(Value::Text(text)) => text.as_unicode().ok_or_else(invalid)?,
            _ => return Err(invalid()),
        };
        let byte_count = rows * width * size_of::<f32>();
        if data.len() != byte_count.div_ceil(3) * 4 { return Err(invalid()); }
        // The decode API admits enough room for the last padded group. Its exact output must match every requested row.
        let capacity = byte_count.div_ceil(3) * 3;
        budget.work(data.len())?;
        let _charge = budget.reserve_owned(capacity)?;
        let mut decoded = Vec::new();
        decoded.try_reserve_exact(capacity).map_err(|_| StageError::Limit("allocation".into()))?;
        decoded.resize(capacity, 0);
        if STANDARD.decode_slice(data, &mut decoded).map_err(|_| invalid())? != byte_count { return Err(invalid()); }
        let mut output = OwnedVec::new(budget)?;
        for row in decoded[..byte_count].chunks_exact(width * size_of::<f32>()) {
            let mut bits = OwnedVec::new(budget)?;
            for bytes in row.chunks_exact(size_of::<f32>()) {
                budget.work(1)?;
                let value = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                if !f32::from_bits(value).is_finite() { return Err(invalid()); }
                bits.push(value)?;
            }
            output.push(Some(EmbeddingVector::F32(bits)))?;
        }
        Ok(output)
    }

    fn host_error(&mut self, message: &Text, budget: &Budget) -> StageError {
        match host_units(message, budget) {
            Ok((error, charge)) => { self.host_charge = Some(charge); error }
            Err(error) => error,
        }
    }
}

impl EmbeddingService for LocalService {
    fn embed(&mut self, request: EmbeddingRequest, budget: &Budget) -> Result<Step<EmbeddingBatch>, StageError> {
        if self.pending.is_some() || !request.target.model().as_unicode().is_some_and(super::memory::is_local_model) {
            return Err(StageError::Invalid("memory-local-embedding-request".into()));
        }
        let mut texts = Vec::new();
        let rows = match &request.input { EmbeddingInput::Scalar(_) => 1, EmbeddingInput::Batch(batch) => batch.as_slice().len() };
        if !(1..=MAX_LOCAL_ROWS).contains(&rows) { return Err(StageError::Invalid("memory-local-embedding-request".into())); }
        let charge = budget.reserve_owned(rows * size_of::<Text>())?;
        texts.try_reserve_exact(rows).map_err(|_| StageError::Limit("allocation".into()))?;
        match request.input {
            EmbeddingInput::Scalar(text) => texts.push(text),
            EmbeddingInput::Batch(batch) => {
                for text in batch.as_slice() { texts.push(text.copy(budget)?); }
            }
        }
        self.pending = Some((rows, charge));
        Ok(Step::NeedsHost(HostRequest::Embed(EmbedRequest { model: request.target.model().copy(budget)?, texts })))
    }

    fn resume(&mut self, reply: HostReply, budget: &Budget) -> Result<Step<EmbeddingBatch>, StageError> {
        let (rows, _request_charge) = self.pending.take().ok_or_else(|| StageError::Invalid("memory-local-embedding-resume".into()))?;
        match reply {
            HostReply::Value(payload) => match Self::decode(&payload, rows, budget) {
                Ok(result) => Ok(Step::Done(result)),
                Err(StageError::Invalid(_)) => {
                    let message = Text::from_str("Invalid local embedding response.", budget)?;
                    Err(self.host_error(&message, budget))
                }
                Err(error) => Err(error),
            },
            HostReply::Failed { message } => Err(self.host_error(&message, budget)),
            HostReply::Cancelled => Err(StageError::Cancelled),
            _ => Err(StageError::Invalid("memory-local-embedding-resume".into())),
        }
    }
}

enum PolicyEmbedding<F> { Remote(Adapter<F>), Local(LocalService) }

impl<F: Fn(&Budget) -> Result<CapturedConfig, Failure>> EmbeddingService for PolicyEmbedding<F> {
    fn embed(&mut self, request: EmbeddingRequest, budget: &Budget) -> Result<Step<EmbeddingBatch>, StageError> {
        match self { Self::Remote(remote) => remote.embed(request, budget), Self::Local(local) => local.embed(request, budget) }
    }
    fn embed_document_groups(&mut self, target: EmbeddingTarget, groups: OwnedVec<OwnedVec<Text>>, budget: &Budget) -> Result<Step<EmbeddingBatch>, StageError> {
        match self {
            Self::Remote(remote) => remote.embed_document_groups(target, groups, budget),
            Self::Local(local) => local.embed_document_groups(target, groups, budget),
        }
    }
    fn resume(&mut self, reply: HostReply, budget: &Budget) -> Result<Step<EmbeddingBatch>, StageError> {
        match self { Self::Remote(remote) => remote.resume(reply, budget), Self::Local(local) => local.resume(reply, budget) }
    }
}

fn embedding_error(error: StageError) -> ToolsError {
    match error {
        StageError::Cancelled => ToolsError::Budget(risunest_ir::Error::Cancelled),
        StageError::Limit(_) => ToolsError::Budget(risunest_ir::Error::Limit("graphmem-embedding")),
        _ => ToolsError::Protocol("graphmem-embedding"),
    }
}

pub(super) struct EmbedFailure {
    pub(super) error: StageError,
    /// How the provider's request failed. A failure of the page's model or before a request has none.
    pub(super) provider: Option<Failure>,
}
impl From<StageError> for EmbedFailure { fn from(error: StageError) -> Self { Self { error, provider: None } } }
impl From<Failure> for EmbedFailure { fn from(error: Failure) -> Self { terminal_failure(error).into() } }

/// One `getEmbeds` call, which does not use the retrieval cache.
#[allow(clippy::too_many_arguments)]
pub(super) async fn embed(db: &serde_json::Value, local: bool, purpose: EmbeddingPurpose, input: EmbeddingInput, operation: &Operation,
    port: Option<&HostPort>, transport: TransportLimits, stop: Option<&Cancellation>) -> Result<EmbeddingBatch, EmbedFailure> {
    let budget = operation.budget();
    let (target, capture, credential) = memory::embedding_config(db, local, budget)?;
    let mut service = if local { PolicyEmbedding::Local(LocalService::default()) }
        else { PolicyEmbedding::Remote(Adapter::new(capture, CandidateCount::new(operation)?)) };
    let result = match service.embed(EmbeddingRequest { target, purpose, input }, budget) {
        Ok(Step::NeedsHost(HostRequest::Http(request))) => {
            let mut executor = Executor::new(operation.clone(), http_limits(transport))?;
            let reply = executor.execute(request, stop).await?;
            executor.resume(reply, |answer| service.resume(answer, budget))?
        }
        Ok(Step::NeedsHost(HostRequest::Embed(request))) => {
            let reply = embedding_call(request, port, operation, stop, EmbeddingCaller::Tool).await.map_err(|error| match error {
                OwnerError::Http(error) => terminal_failure(error),
                OwnerError::Stage(error) => error,
                OwnerError::Join => StageError::Invalid("embedding-task".into()),
            })?;
            service.resume(reply, budget)
        }
        other => other,
    };
    match result {
        Ok(Step::Done(rows)) => Ok(rows),
        Ok(Step::NeedsHost(_)) => Err(StageError::Invalid("embedding-host".into()).into()),
        Err(StageError::Host(message)) => {
            let provider = match &mut service {
                PolicyEmbedding::Remote(remote) => remote.take_failure().filter(|failure| !matches!(failure, Failure::Invalid(_))),
                PolicyEmbedding::Local(_) => None,
            };
            Err(EmbedFailure { error: memory::shown_failure(credential.as_ref(), &message, budget), provider })
        }
        Err(error) => Err(error.into()),
    }
}

/// One HypaV3 summary by a chat model of the page. Stop ends the wait at once, and a page that is gone fails the
/// summary, so the policy keeps the ones made before it.
pub(super) async fn local_chat(model: Text, messages: Vec<PromptMessage>, port: Option<&HostPort>, operation: &Operation,
    stop: Option<&Cancellation>) -> Result<HostReply, OwnerError> {
    let budget = operation.budget();
    let failed = |message: &str| -> Result<HostReply, OwnerError> { Ok(HostReply::Failed { message: Text::from_str(message, budget)? }) };
    let stopped = || stop.is_some_and(Cancellation::is_cancelled);
    if stopped() { return Ok(HostReply::Cancelled); }
    let Some(port) = port else { return failed("Error: Local summary host is unavailable."); };
    let mut rows = OwnedVec::new(budget)?;
    for message in messages {
        let role = match message.role { Role::System => "system", Role::User => "user", Role::Assistant => "assistant", Role::Function => "function" };
        let mut row = Value::Object(OwnedVec::new(budget)?);
        row.define(Text::from_str("role", budget)?, Value::Text(Text::from_str(role, budget)?), budget)?;
        row.define(Text::from_str("content", budget)?, Value::Text(message.content), budget)?;
        rows.push(row)?;
    }
    let io = Cancellation::new();
    let pending = port.call(HostCall::LocalChat { model, messages: Value::Array(rows) }, &io, budget);
    tokio::pin!(pending);
    let answer = tokio::select! { biased;
        _ = operation.cancel().cancelled() => { io.cancel_as(CancelOrigin::Owner); pending.await }
        _ = async { match stop { Some(stop) => stop.cancelled().await, None => std::future::pending().await } } => {
            io.cancel_as(CancelOrigin::Caller);
            pending.await
        }
        answer = &mut pending => answer,
    };
    operation.check()?;
    match answer {
        _ if stopped() => Ok(HostReply::Cancelled),
        HostAnswer::Value(Value::Text(text)) => Ok(HostReply::Value(Value::Text(text))),
        HostAnswer::Failed { message } => Ok(HostReply::Failed { message }),
        HostAnswer::Lost | HostAnswer::Cancelled => failed("Error: Local summary host is unavailable."),
        HostAnswer::Limit => failed("Error: Local summary exchange exceeded its size limit."),
        _ => failed("Error: Invalid local summary response."),
    }
}

/// Graphmem calls getEmbeds directly, without the retrieval cache or a user Stop signal.
pub(super) async fn graphmem_embed(db: &serde_json::Value, purpose: EmbedPurpose, input: EmbedInput, port: Option<&HostPort>,
    transport: TransportLimits, budget: &Budget, hard_cancel: &Cancellation) -> Result<Reply, ToolsError> {
    if hard_cancel.is_cancelled() { return Err(embedding_error(StageError::Cancelled)); }
    let local = memory::remote_embedding(db).is_none();
    // A stored model that the app does not have asks nothing, and reading its missing answer throws.
    if local && memory::local_model(db).is_none() {
        return Ok(Reply::EmbedFailed(Some(Text::from_str("Cannot read properties of null (reading 'data')", budget)?)));
    }
    let purpose = match purpose {
        EmbedPurpose::Document => EmbeddingPurpose::Document,
        EmbedPurpose::Query => EmbeddingPurpose::Query,
    };
    let input = match input {
        EmbedInput::One(text) => EmbeddingInput::Scalar(text),
        EmbedInput::Batch(texts) => {
            let mut batch = OwnedVec::new(budget)?;
            for text in texts { batch.push(text)?; }
            EmbeddingInput::Batch(batch)
        }
    };
    let operation = admit_tool(budget).map_err(|error| embedding_error(terminal_failure(error)))?;
    let result = embed(db, local, purpose, input, &operation, port, transport, Some(hard_cancel)).await;
    if hard_cancel.is_cancelled() { return Err(embedding_error(StageError::Cancelled)); }
    match result {
        // The graphmem search discards the decoded vectors. Avoid copying them into a second uncharged buffer.
        Ok(_) => Ok(Reply::Embedded(Vec::new())),
        Err(EmbedFailure { error: StageError::Host(message), provider }) => match provider {
            Some(Failure::Remote { .. } | Failure::Transport { .. }) => Ok(Reply::EmbedFailed(None)),
            Some(Failure::Decode { diagnostic }) if diagnostic.equals_ascii(b"embedding-response-json") => Ok(Reply::EmbedFailed(None)),
            Some(Failure::Decode { .. }) => Ok(Reply::EmbedFailed(Some(Text::from_str("Invalid embedding response.", budget)?))),
            _ => Ok(Reply::EmbedFailed(Some(Text::from_units(&message, budget)?))),
        },
        Err(EmbedFailure { error, .. }) => Err(embedding_error(error)),
    }
}

/// Synchronous policy dependency. The four memory policies consume each score vector before querying again.
pub(crate) struct PolicyRetrieval<C, F> {
    inner: HypaV1Retrieval<C, PolicyEmbedding<F>>,
    prepared: bool,
    allowance: Option<(Charge, usize)>,
    excess: Option<(Charge, usize)>,
    host_charge: Option<Charge>,
    candidates: Arc<CandidateCount>,
}
impl<C: ImmediateCache, F: Fn(&Budget) -> Result<CapturedConfig, Failure>> PolicyRetrieval<C, F> {
    pub(crate) fn new(target: EmbeddingTarget, cache: C, capture: F, cache_batch: usize, operation: &Operation, local: bool) -> Result<Self, StageError> {
        let candidates = CandidateCount::new(operation).map_err(terminal_failure)?;
        let embedding = if local { PolicyEmbedding::Local(LocalService::default()) }
            else { PolicyEmbedding::Remote(Adapter::new(capture, candidates.clone())) };
        let inner = HypaV1Retrieval::new(target, cache, embedding, cache_batch)?;
        Ok(Self { inner, prepared: false, allowance: None, excess: None, host_charge: None, candidates })
    }

    fn begin_prepare(&mut self, rows: usize, budget: &Budget) -> Result<(), StageError> {
        budget.check()?;
        if self.prepared { return Err(StageError::Invalid("hypa-v1-state".into())); }
        self.prepared = true;
        self.candidates.record(rows).map_err(terminal_failure)
    }

    fn accept(&mut self, result: Result<Step<RetrievalOutput>, StageError>, budget: &Budget) -> Result<Step<RetrievalOutput>, StageError> {
        budget.check()?;
        match result {
            Ok(Step::Done(RetrievalOutput::Scored(values))) => {
                let bytes = values.capacity().checked_mul(size_of::<ScoredDocument>()).ok_or_else(|| StageError::Limit("native-http-result-bytes".into()))?;
                let admitted = self.allowance.as_ref().ok_or_else(|| StageError::Invalid("native-memory-score-state".into()))?.1;
                let extra = bytes.saturating_sub(admitted);
                if extra > self.excess.as_ref().map_or(0, |(_, bytes)| *bytes) { self.excess = Some((budget.reserve_owned(extra)?, extra)); }
                Ok(Step::Done(RetrievalOutput::Scored(values)))
            }
            Err(StageError::Invalid(kind)) if matches!(kind.as_ref(), "hypa-embedding-vector" | "hypa-query-vector" | "hypa-summary-chunk-vector") => {
                let message = if kind == "hypa-summary-chunk-vector" { "Embedding response has no vector for a summary chunk" }
                    else { "Embedding response has no vector" };
                let text = Text::from_str(message, budget)?;
                let (error, charge) = host_units(&text, budget)?;
                self.host_charge = Some(charge);
                Err(error)
            }
            other => other,
        }
    }
}
impl<C: ImmediateCache, F: Fn(&Budget) -> Result<CapturedConfig, Failure>> Retrieval for PolicyRetrieval<C, F> {
    fn prepare(&mut self, documents: Vec<Text>, budget: &Budget) -> Result<Step<RetrievalOutput>, StageError> {
        self.begin_prepare(documents.len(), budget)?;
        let result = self.inner.prepare(documents, budget);
        self.accept(result, budget)
    }
    fn is_contextual_summary(&self) -> bool { self.inner.is_contextual_summary() }
    fn document_order(&self) -> Option<&[usize]> { self.inner.document_order() }
    fn queued_embeddings(&self) -> Option<usize> { self.inner.queued_embeddings() }
    fn prepare_queries(&mut self, queries: Vec<Text>, budget: &Budget) -> Result<Step<RetrievalOutput>, StageError> {
        budget.check()?;
        let result = self.inner.prepare_queries(queries, budget);
        self.accept(result, budget)
    }
    fn prepare_groups(&mut self, documents: Vec<Text>, group_lengths: &[usize], budget: &Budget) -> Result<Step<RetrievalOutput>, StageError> {
        self.begin_prepare(documents.len(), budget)?;
        let result = self.inner.prepare_groups(documents, group_lengths, budget);
        self.accept(result, budget)
    }
    fn query(&mut self, query: Text, budget: &Budget) -> Result<Step<RetrievalOutput>, StageError> {
        budget.check()?;
        if self.allowance.is_none() { self.allowance = Some(self.candidates.reserve_result().map_err(terminal_failure)?); }
        let result = self.inner.query(query, budget);
        self.accept(result, budget)
    }
    fn resume(&mut self, reply: HostReply, budget: &Budget) -> Result<Step<RetrievalOutput>, StageError> {
        budget.check()?;
        let result = self.inner.resume(reply, budget);
        self.accept(result, budget)
    }
}

#[cfg(test)]
mod mini_lm_tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn mini_lm_wire_keeps_f32_rows_and_rejects_malformed_model_outputs() {
        let budget = Budget::new(super::super::prepare::PREPARATION_LIMITS, Arc::new(AtomicBool::new(false))).unwrap();
        let payload = |width: usize, bits: &[u32]| {
            let bytes: Vec<u8> = bits.iter().flat_map(|bits| bits.to_le_bytes()).collect();
            let json = serde_json::json!({ "dimensions": width, "data": STANDARD.encode(bytes) });
            risunest_ir::json::parse_json(&json.to_string(), &budget).unwrap()
        };
        let reply = payload(2, &[1.25_f32.to_bits(), (-0.0_f32).to_bits(), (-2.5_f32).to_bits(), 0.5_f32.to_bits()]);
        let result = LocalService::decode(&reply, 2, &budget).expect("two encoded rows");
        let values: Vec<_> = result.as_slice().iter().map(|row| {
            let Some(EmbeddingVector::F32(bits)) = row else { panic!("expected f32 row"); };
            bits.as_slice().to_vec()
        }).collect();
        assert_eq!(values, vec![vec![1.25_f32.to_bits(), (-0.0_f32).to_bits()], vec![(-2.5_f32).to_bits(), 0.5_f32.to_bits()]]);
        for malformed in [payload(2, &[0; 3]), payload(2, &[0; 5]), payload(0, &[]),
            payload(MAX_LOCAL_DIMENSIONS + 1, &[]), payload(2, &[0, 0, 0, f32::INFINITY.to_bits()])] {
            assert!(matches!(LocalService::decode(&malformed, 2, &budget), Err(StageError::Invalid(_))));
        }
    }
}
