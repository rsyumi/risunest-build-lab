use super::{
    inputs::{budget_error, truth, PreparationError, PreparationSnapshot},
    memory_http::poll_response_finish,
    ollama_decode::{self as decode, Cancellation, Chunk, ChunkSource, DecodeError, DecodeLimits, Pipeline},
    prepare::{ir_value, PreparedOllamaTurn, PREPARATION_LIMITS},
    provider_http::{auth_header, custom_headers, header_secrets, DiagnosticSecrets},
};
use risunest_ir::{self as ir, chat::{MessageRole, PromptMessage, Role}, Budget, Charge, Error as CompatError, Text, Utf8Decoder, Value};
use risunest_providers::common::{params::apply_ollama_parameters, reformat::MessageFormat, BuildError};
use async_trait::async_trait;
use reqwest::{header::{HeaderValue, ACCEPT, ACCEPT_ENCODING, CONTENT_TYPE, USER_AGENT}, Response, Url, Version};
use serde::{Serialize, ser::{SerializeSeq, Serializer}};
use std::{io, mem::size_of, sync::Arc, task::{Context, Poll}, time::Duration};

#[derive(Clone, Copy, Serialize)]
#[serde(untagged)]
pub(crate) enum Think { Boolean(bool), Level(ThinkLevel) }
#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ThinkLevel { Low, Medium, High }

pub(crate) struct CapturedOllamaConfig<'a> {
    pub host: &'a str,
    pub model: &'a str,
    pub streaming: bool,
    pub think: Option<Think>,
    pub additional: Option<&'a Value>,
    // Raw navigator metadata, not the SDK's attempted browser-controlled UA value.
    pub browser_user_agent: &'a str,
}

pub(super) fn additional(db: &serde_json::Value) -> Result<Option<Value>, super::inputs::PreparationError> {
    if !super::inputs::truth(&db["applyAdditionalParamsToAll"]) || super::inputs::array(&db["additionalParams"]).is_empty() {
        return Ok(None);
    }
    let budget = Budget::new(PREPARATION_LIMITS, Arc::new(std::sync::atomic::AtomicBool::new(false))).map_err(super::inputs::budget_error)?;
    ir_value(&db["additionalParams"], 0, &budget).map(Some).map_err(super::inputs::budget_error)
}

const CLOUD_HOST: &str = "https://ollama.com";
const CLOUD_IDLE_TIMEOUT: Duration = Duration::from_secs(600);

pub(super) struct CloudRequest {
    authorization: Option<String>,
    #[cfg(test)]
    loopback: Option<Url>,
    #[cfg(test)]
    timeout: Option<Duration>,
}

impl CloudRequest {
    pub(super) fn new(key: &str) -> Self {
        Self {
            authorization: (!key.is_empty()).then(|| format!("Bearer {key}")),
            #[cfg(test)]
            loopback: None,
            #[cfg(test)]
            timeout: None,
        }
    }

    fn endpoint(&self, limits: TransportLimits, budget: &Budget) -> Result<(Url, Charge), Failure> {
        let (url, charge) = endpoint(CLOUD_HOST, limits, budget)?;
        #[cfg(test)]
        if let Some(loopback) = &self.loopback {
            assert_eq!(url.as_str(), "https://ollama.com/api/chat");
            return Ok((loopback.clone(), charge));
        }
        Ok((url, charge))
    }

    fn idle_timeout(&self) -> Duration {
        #[cfg(test)]
        if let Some(timeout) = self.timeout { return timeout; }
        CLOUD_IDLE_TIMEOUT
    }

    pub(super) fn retained_bytes(&self) -> usize {
        self.authorization.as_ref().map_or(0, String::len)
    }

    fn authorization(&self) -> Option<&str> { self.authorization.as_deref() }

    #[cfg(test)]
    pub(super) fn use_loopback(&mut self, origin: &str, timeout: Option<Duration>) {
        let mut url = Url::parse(origin).unwrap();
        assert_eq!(url.scheme(), "http");
        assert_eq!(url.host_str(), Some("127.0.0.1"));
        url.set_path("/api/chat");
        self.loopback = Some(url);
        self.timeout = timeout;
    }
}
#[derive(Clone, Copy)]
pub(crate) struct TransportLimits {
    pub decode: DecodeLimits,
    pub max_request_bytes: usize,
    pub max_url_bytes: usize,
    pub max_user_agent_bytes: usize,
    pub max_buffered_bytes: usize,
    pub max_line_bytes: usize,
    // The whole body of a streamed reply, encoded and decoded. The decode bounds apply to a body that is read at once.
    pub max_stream_bytes: u64,
    pub max_output_bytes: usize,
    // Per publication, not cumulative stream output. Retained allocations and
    // operation work/JSON/input counters remain shared across every publication.
    pub max_output_value_units: usize,
}
impl TransportLimits {
    /// The limits for reading a streamed body.
    pub(super) fn streamed(self) -> Self {
        let total = self.max_stream_bytes;
        Self { decode: DecodeLimits { max_encoded_bytes: total, max_layer_decoded_bytes: total, max_total_decoded_bytes: total, ..self.decode }, ..self }
    }

    pub(super) fn validate(&self) -> Result<(), Failure> {
        self.decode.validate()?;
        if self.max_request_bytes == 0 || self.max_url_bytes == 0 || self.max_user_agent_bytes == 0
            || self.max_buffered_bytes == 0 || self.max_line_bytes == 0 || self.max_stream_bytes == 0
            || self.max_output_bytes == 0 || self.max_output_value_units == 0
            || self.max_output_bytes > 4 * 1024 * 1024 { return Err(Failure::Limit("invalid-transport-limits")); }
        Ok(())
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stage { Request, Headers, Body, BufferedJson, StreamJson, SdkIterator, Transform, Credit, Offer }
#[derive(Debug)]
pub(crate) enum Failure {
    Cancelled,
    ConsumerCancelled,
    Limit(&'static str),
    Compat { stage: Stage, error: CompatError },
    Decode(DecodeError),
    Network { stage: Stage },
    Provider {
        category: &'static str,
        stage: Stage,
        detail: Option<&'static str>,
        status: Option<u16>,
        message: Option<Vec<u16>>,
        prefix: Option<&'static str>,
    },
    Type { stage: Stage, operation: &'static str },
    Sdk { stage: Stage, message: Text },
    Http { status_code: u16, error: Value, message: Text, body_failure: Option<BodyFailure> },
    Consumer { stage: Stage },
    DeliveryUnknown,
    InvalidHost,
    Userinfo,
    Allocation,
}
#[derive(Debug, Clone, Copy)]
pub(crate) enum BodyFailure { Reader, Codec, Json, Property }
impl From<DecodeError> for Failure {
    fn from(value: DecodeError) -> Self {
        match value { DecodeError::Cancelled => Self::Cancelled, DecodeError::Limit(kind) => Self::Limit(kind), other => Self::Decode(other) }
    }
}
pub(super) fn at(stage: Stage, error: CompatError) -> Failure {
    match error { CompatError::Cancelled => Failure::Cancelled, CompatError::Limit(kind) => Failure::Limit(kind),
        CompatError::Allocation => Failure::Allocation, other => Failure::Compat { stage, error: other } }
}
fn text(value: &str, budget: &Budget, stage: Stage) -> Result<Text, Failure> { Text::from_str(value, budget).map_err(|error| at(stage, error)) }
fn empty(budget: &Budget, stage: Stage) -> Result<Value, Failure> { Ok(Value::Text(text("", budget, stage)?)) }

struct RequestSecrets {
    diagnostics: DiagnosticSecrets,
    output: DiagnosticSecrets,
}

impl RequestSecrets {
    fn from_headers(headers: &[(String, String)], budget: &Budget) -> Result<Option<Self>, Failure> {
        if headers.is_empty() { return Ok(None); }
        let values = || headers.iter().flat_map(|(name, value)| header_secrets(name, value)
            .filter(move |secret| auth_header(name) || secret.encode_utf16().take(8).count() == 8));
        let diagnostics = DiagnosticSecrets::credentials(values(), budget)?;
        let reply = headers.iter().filter(|(name, _)| auth_header(name));
        let output = DiagnosticSecrets::new(reply.flat_map(|(name, value)| header_secrets(name, value)), budget)?;
        Ok(Some(Self { diagnostics, output }))
    }
}

fn redact_failure(mut failure: Failure, secrets: Option<&DiagnosticSecrets>, budget: &Budget) -> Failure {
    let Some(secrets) = secrets else { return failure; };
    let message = match &mut failure {
        Failure::Sdk { message, .. } => message,
        Failure::Http { message, error, .. } => {
            *error = Value::Null;
            message
        }
        _ => return failure,
    };
    match secrets.shown(message, budget)
        .and_then(|units| Text::from_units(&units, budget).map_err(|error| at(Stage::Body, error))) {
        Ok(redacted) => { *message = redacted; failure }
        Err(error) => error,
    }
}

pub(super) fn redact_output(value: Value, secrets: &DiagnosticSecrets, budget: &Budget) -> Result<Value, Failure> {
    budget.work(1).map_err(|error| at(Stage::Transform, error))?;
    match value {
        Value::Text(value) => secrets.output(value, budget).map(Value::Text),
        Value::Array(mut items) => {
            for item in items.as_mut_slice() {
                *item = redact_output(std::mem::replace(item, Value::Undefined), secrets, budget)?;
            }
            Ok(Value::Array(items))
        }
        Value::Object(mut fields) => {
            for (name, item) in fields.as_mut_slice() {
                let copy = name.copy(budget).map_err(|error| at(Stage::Transform, error))?;
                if !name.equals(&secrets.output(copy, budget)?) {
                    return Ok(Value::Text(text("[redacted]", budget, Stage::Transform)?));
                }
                *item = redact_output(std::mem::replace(item, Value::Undefined), secrets, budget)?;
            }
            Ok(Value::Object(fields))
        }
        other => Ok(other),
    }
}

pub(crate) struct Snapshot { pub sequence: u64, pub value: Value, pub terminal: bool, pub(super) buffered: bool, _charge: Charge,
    /// EOF after a delivered preview, without another provider update.
    pub(super) terminal_repeat: bool,
    /// For a `multiline` result, `value` is the array of texts and the first speaker owns the row.
    pub(super) multiline_role: Option<MessageRole>,
    /// Why each result ended, in the order of the results. Only a terminal snapshot carries it, and it is empty when the
    /// provider reports no reason.
    pub(super) finish: Arc<[Option<String>]> }
impl std::fmt::Debug for Snapshot {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { formatter.debug_struct("Snapshot").field("sequence", &self.sequence).finish_non_exhaustive() }
}
#[derive(Debug, Clone, Copy)]
pub(crate) enum ConsumerStop { Cancelled, Failed }
#[derive(Debug, Clone, Copy)]
pub(crate) enum OfferResult { Observed, Accepted, Rejected(ConsumerStop), Unknown }
/// What a sink asks of the transport that reads its stream.
#[derive(Debug, Clone, Copy)]
pub(crate) enum StreamDue {
    /// The sink takes the pending text now.
    Snapshot,
    /// Stop waits for text that the scripts have yet to answer for. The body has to end before the rest is offered.
    Stopping,
    /// A pass that ran beside the reading ended the reply.
    Refused(ConsumerStop),
}
#[async_trait]
pub(crate) trait OutputSink: Send {
    // A successful stream start is final even when the body fails before its first snapshot.
    fn stream_opened(&mut self) {}
    // The plugin that answers, as the page names it. The end of a stream can add the model.
    fn plugin_provider(&mut self, _provider: serde_json::Value) {}
    async fn batch_created(&mut self) -> Result<(), ConsumerStop> { Ok(()) }
    // A paced sink takes whole-read batches. The default keeps frame-by-frame transport clients.
    fn stream_ready_at(&self) -> Option<tokio::time::Instant> { None }
    // Resolves when a paced sink needs its transport, also while the body is silent. `pending` tells whether text came that
    // the sink has not taken. Dropping this future loses nothing.
    async fn stream_due(&mut self, pending: bool) -> StreamDue {
        match self.stream_ready_at().filter(|_| pending) {
            Some(at) => tokio::time::sleep_until(at).await,
            None => std::future::pending().await,
        }
        StreamDue::Snapshot
    }
    // Takes the pending batch of a paced stream. A sink whose scripts run beside the reading answers before they end.
    async fn start_pass(&mut self, snapshot: Arc<Snapshot>) -> OfferResult { self.offer(snapshot).await }
    // Whether the last batch was only kept, so that it is still pending for a paced sink.
    fn stream_kept(&self) -> bool { false }
    // Waits for the scripts that `start_pass` left running. `newest` is text that came after theirs. It is kept, not processed.
    async fn end_pass(&mut self, _newest: Option<Arc<Snapshot>>) -> OfferResult { OfferResult::Observed }
    async fn credit(&mut self) -> Result<(), ConsumerStop>;
    // Observed is volatile and valid only for a non-terminal offer.
    // Accepted may be returned only after the consumer's own durable receipt.
    // Dropping this future does not establish that the offer was rolled back.
    async fn offer(&mut self, snapshot: Arc<Snapshot>) -> OfferResult;
}
#[derive(Debug)]
pub(crate) enum Settlement { Normal, Cancelled(decode::CancelOrigin), ConsumerCancelled, Failed(Failure) }
#[derive(Debug)]
pub(crate) struct Outcome {
    pub settlement: Settlement,
    pub last_accepted: Option<Arc<Snapshot>>,
    pub in_flight: Option<Arc<Snapshot>>,
}
// Logical public-value units, not heap bytes or a wire encoding. Every node
// costs one; keys cost one plus their UTF-16 length; text adds its UTF-16 length.
fn output_value_units(value: &Value, maximum: usize, budget: &Budget) -> Result<usize, Failure> {
    fn add(total: &mut usize, amount: usize, maximum: usize) -> Result<(), Failure> {
        *total = total.checked_add(amount).filter(|value| *value <= maximum).ok_or(Failure::Limit("output-value-units"))?;
        Ok(())
    }
    fn visit(value: &Value, depth: usize, total: &mut usize, maximum: usize, budget: &Budget) -> Result<(), Failure> {
        budget.work(1).map_err(|error| at(Stage::Transform, error))?;
        if depth > 128 { return Err(Failure::Limit("output-value-depth")); }
        add(total, 1, maximum)?;
        match value {
            Value::Text(value) => add(total, value.len_units(), maximum)?,
            Value::Array(_) => for child in value.array().expect("array branch") { visit(child, depth + 1, total, maximum, budget)?; },
            Value::Object(_) => for (key, child) in value.object().expect("object branch") {
                budget.work(1).map_err(|error| at(Stage::Transform, error))?;
                add(total, 1, maximum)?; add(total, key.len_units(), maximum)?;
                visit(child, depth + 1, total, maximum, budget)?;
            },
            Value::Undefined | Value::Null | Value::Bool(_) | Value::Number(_) => (),
        }
        Ok(())
    }
    let mut total = 0;
    visit(value, 0, &mut total, maximum, budget)?;
    Ok(total)
}
fn refused(stop: ConsumerStop) -> Failure {
    match stop { ConsumerStop::Cancelled => Failure::ConsumerCancelled, ConsumerStop::Failed => Failure::Consumer { stage: Stage::Offer } }
}

// Stream progress spans all tool rounds, including updates waiting for a paced sink.
enum StreamProgress { Silent, Updated, Previewed }

pub(super) struct Delivery<'a> {
    sink: &'a mut dyn OutputSink, cancel: &'a Cancellation, budget: &'a Budget,
    cloud: bool, output_secrets: Option<DiagnosticSecrets>, progress: StreamProgress,
    last: Option<Arc<Snapshot>>, in_flight: Option<Arc<Snapshot>>, next: u64,
    /// What the terminal snapshot says about how each result ended.
    finish: Arc<[Option<String>]>,
}

/// Why the model ended each result, in the order of the results and without credentials. It is empty when no reason is
/// known.
pub(super) fn finish_reasons<'t>(reasons: impl IntoIterator<Item = Option<&'t Text>>, secrets: &DiagnosticSecrets, budget: &Budget)
    -> Result<Vec<Option<String>>, Failure> {
    let reasons = reasons.into_iter().map(|reason| {
        let Some(reason) = reason.filter(|reason| reason.len_units() != 0) else { return Ok(None) };
        let reason = reason.copy(budget).map_err(|error| at(Stage::Transform, error))?;
        let reason = secrets.output(reason, budget)?;
        Ok(Some(reason.as_unicode().map(str::to_owned).unwrap_or_else(|| String::from_utf16_lossy(&reason.units().collect::<Vec<_>>()))))
    }).collect::<Result<Vec<_>, Failure>>()?;
    Ok(if reasons.iter().any(Option::is_some) { reasons } else { Vec::new() })
}

/// Publishes a buffered text reply together with the reasons the model gave for ending it.
pub(super) async fn deliver_finished(result: Result<(Text, Vec<Option<String>>), Failure>, limits: TransportLimits, context: &TransportContext,
    sink: &mut dyn OutputSink) -> Outcome {
    let mut delivery = Delivery::new(context, sink);
    let result = match result {
        Ok((text, finish)) => {
            delivery.finished(finish);
            delivery.publish_buffered(Value::Text(text), limits).await
        }
        Err(failure) => Err(failure),
    };
    delivery.settle(result)
}

impl<'a> Delivery<'a> {
    pub(super) fn new(context: &'a TransportContext, sink: &'a mut dyn OutputSink) -> Self {
        Self::with_budget(&context.cancel, &context.budget, sink)
    }

    fn with_budget(cancel: &'a Cancellation, budget: &'a Budget, sink: &'a mut dyn OutputSink) -> Self {
        Self { sink, cancel, budget, cloud: false, output_secrets: None, progress: StreamProgress::Silent, last: None, in_flight: None, next: 1, finish: Arc::default() }
    }

    fn configure_response(&mut self, cloud: Option<&CloudRequest>, secrets: Option<RequestSecrets>) -> Option<DiagnosticSecrets> {
        self.cloud = cloud.is_some();
        secrets.map(|secrets| {
            self.output_secrets = Some(secrets.output);
            secrets.diagnostics
        })
    }

    pub(super) fn settle(self, result: Result<(), Failure>) -> Outcome {
        let settlement = match result {
            Ok(()) => Settlement::Normal,
            Err(Failure::Cancelled) => Settlement::Cancelled(self.cancel.origin()),
            Err(Failure::ConsumerCancelled) => Settlement::ConsumerCancelled,
            Err(failure) => Settlement::Failed(failure),
        };
        Outcome { settlement, last_accepted: self.last, in_flight: self.in_flight }
    }

    #[cfg(test)]
    async fn publish(&mut self, value: Value, limits: TransportLimits) -> Result<(), Failure> {
        self.publish_snapshot(value, limits, false, false).await
    }

    pub(super) async fn publish_buffered(&mut self, value: Value, limits: TransportLimits) -> Result<(), Failure> {
        self.publish_snapshot(value, limits, true, true).await
    }

    /// Gives the terminal snapshot its [`finish_reasons`].
    pub(super) fn finished(&mut self, reasons: Vec<Option<String>>) { self.finish = reasons.into(); }

    pub(super) fn stream_opened(&mut self) { self.sink.stream_opened(); }
    pub(super) fn plugin_provider(&mut self, provider: serde_json::Value) { self.sink.plugin_provider(provider); }

    pub(super) async fn batch_created(&mut self) -> Result<(), Failure> {
        self.sink.batch_created().await.map_err(refused)
    }

    // Even an empty delta is a new update. Observed previews share a sequence number.
    pub(super) fn stream_updated(&mut self) { self.progress = StreamProgress::Updated; }

    pub(super) fn has_stream_update(&self) -> bool { !matches!(self.progress, StreamProgress::Silent) }

    pub(super) fn stream_ready_at(&self) -> Option<tokio::time::Instant> { self.sink.stream_ready_at() }

    /// Reads the next part of a stream with `pull`. Meanwhile the sink takes the `pending` text, as `shown` builds it, whenever
    /// that is due, and its scripts run beside the reading. `None` says that Stop waits for them: the stream then ends as
    /// when its provider fails, and [`Self::settle_stream`] has the rest processed.
    pub(super) async fn read_part<T: Send>(&mut self, pull: impl std::future::Future<Output = T> + Send, pending: &mut bool,
        limits: TransportLimits, mut shown: impl FnMut() -> Result<Value, Failure> + Send) -> Result<Option<T>, Failure> {
        tokio::pin!(pull);
        loop {
            tokio::select! { biased;
                due = self.sink.stream_due(*pending) => match due {
                    StreamDue::Snapshot => {
                        let snapshot = self.snapshot(shown()?, limits, false, false, None)?;
                        self.offer(snapshot, true).await?;
                        *pending = self.sink.stream_kept();
                        // Kept text can wait for longer than one read may work.
                        if *pending { next_read(self.budget)?; }
                    }
                    StreamDue::Stopping => return Ok(None),
                    StreamDue::Refused(stop) => return Err(refused(stop)),
                },
                part = &mut pull => return Ok(Some(part)),
            }
        }
    }

    /// Ends the reading of a stream: has the text processed that is still `pending`, and waits for the scripts that run.
    pub(super) async fn settle_stream(&mut self, pending: Option<Value>, limits: TransportLimits) -> Result<(), Failure> {
        match pending {
            Some(value) => self.publish_snapshot(value, limits, false, false).await,
            None => self.end_pass(None, limits).await,
        }
    }

    /// Waits for the scripts that run beside a stream. The text of `newest` is kept for a reply that ends meanwhile, and
    /// stays pending.
    pub(super) async fn end_pass(&mut self, newest: Option<Value>, limits: TransportLimits) -> Result<(), Failure> {
        let newest = newest.map(|value| self.snapshot(value, limits, false, false, None)).transpose()?;
        let ended = tokio::select! { biased;
            _ = self.cancel.cancelled() => return Err(Failure::Cancelled),
            ended = self.sink.end_pass(newest) => ended,
        };
        match ended {
            OfferResult::Rejected(stop) => Err(refused(stop)),
            OfferResult::Unknown => Err(Failure::DeliveryUnknown),
            _ if self.cancel.is_cancelled() => Err(Failure::Cancelled),
            _ => Ok(()),
        }
    }

    pub(super) async fn publish_snapshot(&mut self, value: Value, limits: TransportLimits, buffered: bool, terminal: bool) -> Result<(), Failure> {
        self.publish_value(value, limits, buffered, terminal, None).await
    }

    /// The buffered `multiline` result: its texts in order, each bounded as a text reply is.
    pub(super) async fn publish_multiline(&mut self, role: MessageRole, texts: Vec<Text>, limits: TransportLimits) -> Result<(), Failure> {
        let mut lines = ir::OwnedVec::new(self.budget).map_err(|error| at(Stage::Transform, error))?;
        for text in texts {
            if text.utf8_accounting_len(self.budget).map_err(|error| at(Stage::Transform, error))? > limits.max_output_bytes {
                return Err(Failure::Limit("formatted-output-bytes"));
            }
            lines.push(Value::Text(text)).map_err(|error| at(Stage::Transform, error))?;
        }
        self.publish_value(Value::Array(lines), limits, true, true, Some(role)).await
    }

    async fn publish_value(&mut self, value: Value, limits: TransportLimits, buffered: bool, terminal: bool, multiline_role: Option<MessageRole>) -> Result<(), Failure> {
        let snapshot = self.snapshot(value, limits, buffered, terminal, multiline_role)?;
        self.offer(snapshot, false).await
    }

    fn snapshot(&self, mut value: Value, limits: TransportLimits, buffered: bool, terminal: bool, multiline_role: Option<MessageRole>)
        -> Result<Arc<Snapshot>, Failure> {
        self.budget.check().map_err(|error| at(Stage::Credit, error))?;
        if let Some(secrets) = &self.output_secrets {
            value = redact_output(value, secrets, self.budget)?;
        }
        output_value_units(&value, limits.max_output_value_units, self.budget)?;
        if let Value::Text(value) = &value {
            if value.utf8_accounting_len(self.budget).map_err(|error| at(Stage::Transform, error))? > limits.max_output_bytes {
                return Err(Failure::Limit("formatted-output-bytes"));
            }
        }
        let finish = if terminal { self.finish.clone() } else { Arc::default() };
        let reasons = finish.iter().map(|reason| size_of::<Option<String>>() + reason.as_ref().map_or(0, String::len)).sum::<usize>();
        let charge = self.budget.reserve_owned(size_of::<Snapshot>() + 2 * size_of::<usize>() + reasons).map_err(|error| at(Stage::Credit, error))?;
        let terminal_repeat = terminal && !buffered && matches!(self.progress, StreamProgress::Previewed);
        Ok(Arc::new(Snapshot { sequence: self.next, value, buffered, terminal, terminal_repeat, _charge: charge, multiline_role, finish }))
    }

    /// `beside` leaves the scripts of the sink running.
    async fn offer(&mut self, candidate: Arc<Snapshot>, beside: bool) -> Result<(), Failure> {
        let terminal = candidate.terminal;
        tokio::select! { biased;
            _ = self.cancel.cancelled() => return Err(Failure::Cancelled),
            result = self.sink.credit() => match result {
                Ok(()) => (), Err(ConsumerStop::Cancelled) => return Err(Failure::ConsumerCancelled),
                Err(ConsumerStop::Failed) => return Err(Failure::Consumer { stage: Stage::Credit }),
            }
        }
        if self.cancel.is_cancelled() { return Err(Failure::Cancelled); }
        self.in_flight = Some(candidate.clone());
        let accepted = tokio::select! { biased;
            _ = self.cancel.cancelled() => return Err(Failure::Cancelled),
            value = async { if beside { self.sink.start_pass(candidate).await } else { self.sink.offer(candidate).await } } => value,
        };
        if !terminal && matches!(accepted, OfferResult::Observed | OfferResult::Accepted) {
            self.progress = StreamProgress::Previewed;
        }
        match accepted {
            OfferResult::Observed => {
                self.in_flight = None;
                if self.cancel.is_cancelled() { return Err(Failure::Cancelled); }
                if terminal { return Err(Failure::Consumer { stage: Stage::Offer }); }
                Ok(())
            }
            OfferResult::Accepted => {
                self.last = self.in_flight.take();
                self.next = self.next.checked_add(1).ok_or(Failure::Limit("snapshot-sequence"))?;
                if self.cancel.is_cancelled() { return Err(Failure::Cancelled); }
                Ok(())
            }
            OfferResult::Rejected(reason) => {
                self.in_flight = None;
                Err(refused(reason))
            }
            OfferResult::Unknown => Err(Failure::DeliveryUnknown),
        }
    }
}

// Stock Ollama flags leave the prompt unchanged. A custom flag set replaces them even when it is empty.
pub(super) fn message_format(snapshot: &PreparationSnapshot, cloud: bool, budget: &Budget) -> Result<Option<MessageFormat>, PreparationError> {
    use super::profile::{build_error, ProviderRecords, ProviderSource};
    if !truth(&snapshot.preset["enableCustomFlags"]) { return Ok(None); }
    let fields = ["enableCustomFlags", "customFlags", "systemContentReplacement", "systemRoleReplacement"];
    let records = ProviderRecords::capture(snapshot, &fields, budget)?;
    let settings = records.settings(budget)?;
    let source = ProviderSource::new(&settings, &fields, budget).map_err(budget_error)?;
    let id = Text::from_str(if cloud { "ollama-cloud" } else { "ollama-hosted" }, budget).map_err(budget_error)?;
    MessageFormat::project(&id, &source, budget).map(Some).map_err(build_error)
}

// The before-request hook already received unescaped content. Keep the same names for reply cleanup as the wire prompt.
pub(super) fn format_messages(prepared: &mut PreparedOllamaTurn, replaced: Option<Vec<PromptMessage>>, budget: &Budget) -> Result<(), Failure> {
    let messages = match replaced {
        Some(messages) => messages,
        None => {
            let Some(mut messages) = prepared.buffered_messages.take() else { return Ok(()) };
            super::prepare::unescape_messages(&mut messages, budget).map_err(|error| at(Stage::Request, error))?;
            messages
        }
    };
    let mut messages = match &prepared.ollama_format {
        Some(format) => format.apply(messages, budget).map_err(|error| match error {
            BuildError::Budget(error) => at(Stage::Request, error),
            BuildError::Thrown(message) | BuildError::Fail(message) => Failure::Sdk { stage: Stage::Request, message },
            BuildError::Unsupported(operation) => Failure::Type { stage: Stage::Request, operation },
        })?,
        None => messages,
    };
    // Ollama reads a missing content as an empty one and answers any other that is not text with an error.
    for message in messages.iter_mut().filter(|message| !matches!(message.role, Role::Function | Role::Other)) {
        let text = match message.own_content() {
            None => continue,
            Some(Value::Null | Value::Undefined) => "",
            Some(_) => return Err(Failure::Sdk { stage: Stage::Request, message: Text::from_str("Message content must be text", budget).map_err(|error| at(Stage::Request, error))? }),
        };
        message.set_content(Text::from_str(text, budget).map_err(|error| at(Stage::Request, error))?);
    }
    prepared.messages = super::prepare::lower_messages(&messages, super::preparation_effects::saved_text);
    Ok(())
}

#[derive(Serialize)]
struct WireMessage<'a> { role: &'a str, content: &'a str }
struct WireMessages<'a>(&'a PreparedOllamaTurn);
impl Serialize for WireMessages<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut sequence = serializer.serialize_seq(None)?;
        for message in &self.0.messages {
            if matches!(message.role.as_str(), "assistant" | "user" | "system") {
                sequence.serialize_element(&WireMessage { role: &message.role, content: &message.content })?;
            }
        }
        sequence.end()
    }
}
#[derive(Serialize)]
struct WireBody<'a> {
    model: &'a str, messages: WireMessages<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream: Option<&'a serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    think: Option<Think>,
}
struct BodyWriter<'a> { data: Option<&'a mut Vec<u8>>, length: usize, maximum: usize, budget: &'a Budget, error: Option<Failure> }
impl io::Write for BodyWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let result = (|| {
            self.budget.work(bytes.len()).map_err(|error| at(Stage::Request, error))?;
            let length = self.length.checked_add(bytes.len()).filter(|length| *length <= self.maximum).ok_or(Failure::Limit("request-bytes"))?;
            if let Some(data) = self.data.as_mut() {
                if length > data.capacity() { return Err(Failure::Limit("request-capacity")); }
                data.extend_from_slice(bytes);
            }
            self.length = length;
            Ok(())
        })();
        if let Err(error) = result { self.error = Some(error); return Err(io::Error::other("bounded request serialization stopped")); }
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> { Ok(()) }
}
fn main_body(prepared: &PreparedOllamaTurn, config: &CapturedOllamaConfig<'_>, stream: Option<&serde_json::Value>,
    limits: TransportLimits, budget: &Budget) -> Result<(Vec<u8>, Charge, Option<Charge>), Failure> {
    let body = WireBody { model: config.model, messages: WireMessages(prepared), stream, think: config.think };
    let mut count = BodyWriter { data: None, length: 0, maximum: limits.max_request_bytes, budget, error: None };
    if serde_json::to_writer(&mut count, &body).is_err() { return Err(count.error.unwrap_or(Failure::Type { stage: Stage::Request, operation: "serialize-request" })); }
    let charge = budget.reserve_owned(count.length).map_err(|error| at(Stage::Request, error))?;
    let mut data = Vec::new();
    data.try_reserve_exact(count.length).map_err(|_| Failure::Allocation)?;
    let extra = if data.capacity() > count.length { Some(budget.reserve_owned(data.capacity() - count.length).map_err(|error| at(Stage::Request, error))?) } else { None };
    let mut output = BodyWriter { data: Some(&mut data), length: 0, maximum: count.length, budget, error: None };
    if serde_json::to_writer(&mut output, &body).is_err() { return Err(output.error.unwrap_or(Failure::Type { stage: Stage::Request, operation: "serialize-request" })); }
    drop(output);
    Ok((data, charge, extra))
}
// The bytes `execute` sends for `prepared`.
fn ir_request_body(value: &Value, limits: TransportLimits, budget: &Budget) -> Result<(Vec<u8>, Charge, Option<Charge>), Failure> {
    let encoded = ir::json::stringify(value, budget).map_err(|error| at(Stage::Request, error))?
        .ok_or(Failure::Type { stage: Stage::Request, operation: "serialize-request" })?;
    let bytes = encoded.as_unicode().expect("JSON.stringify escapes isolated units").as_bytes();
    if bytes.len() > limits.max_request_bytes { return Err(Failure::Limit("request-bytes")); }
    let charge = budget.reserve_owned(bytes.len()).map_err(|error| at(Stage::Request, error))?;
    let mut data = Vec::new();
    data.try_reserve_exact(bytes.len()).map_err(|_| Failure::Allocation)?;
    let extra = if data.capacity() > bytes.len() { Some(budget.reserve_owned(data.capacity() - bytes.len()).map_err(|error| at(Stage::Request, error))?) } else { None };
    budget.work(bytes.len()).map_err(|error| at(Stage::Request, error))?;
    data.extend_from_slice(bytes);
    Ok((data, charge, extra))
}

struct RequestBody {
    bytes: Vec<u8>,
    charge: Charge,
    extra: Option<Charge>,
    headers: Vec<(String, String)>,
}

fn request_body(payload: RequestPayload<'_>, config: &CapturedOllamaConfig<'_>, cloud: Option<&CloudRequest>,
    limits: TransportLimits, budget: &Budget) -> Result<RequestBody, Failure> {
    let authorization = cloud.and_then(CloudRequest::authorization);
    let delivery = serde_json::Value::Bool(config.streaming);
    let stream = match payload { RequestPayload::Preview(_, stream) => stream, _ => Some(&delivery) };
    let Some(params) = config.additional else {
        let (bytes, charge, extra) = match payload {
            RequestPayload::Main(prepared) | RequestPayload::Preview(prepared, _) => main_body(prepared, config, stream, limits, budget)?,
            RequestPayload::Memory(value) => ir_request_body(value, limits, budget)?,
        };
        let headers = authorization.map(|value| ("Authorization".to_owned(), value.to_owned())).into_iter().collect();
        return Ok(RequestBody { bytes, charge, extra, headers });
    };

    let parsed;
    let body = match payload {
        RequestPayload::Memory(value) => value,
        RequestPayload::Main(prepared) | RequestPayload::Preview(prepared, _) => {
            let (bytes, _charge, _extra) = main_body(prepared, config, stream, limits, budget)?;
            parsed = ir::parse_json(std::str::from_utf8(&bytes).expect("serialized JSON"), budget)
                .map_err(|error| at(Stage::Request, error))?;
            &parsed
        }
    };
    let force = (!matches!(payload, RequestPayload::Preview(..))).then_some(config.streaming);
    let (bytes, headers) = apply_ollama_parameters(body, authorization, params, force, budget).map_err(|error| match error {
        BuildError::Budget(error) => at(Stage::Request, error),
        _ => Failure::Type { stage: Stage::Request, operation: "ollama-parameters" },
    })?;
    if bytes.len() > limits.max_request_bytes { return Err(Failure::Limit("request-bytes")); }
    let charge = budget.reserve_owned(bytes.capacity()).map_err(|error| at(Stage::Request, error))?;
    Ok(RequestBody { bytes, charge, extra: None, headers })
}

// The `previewBody` of `requestOllama`, `JSON.stringify({url, model, source, stream, think, headers, body})`, around the
// body this transport sends. The URL is the stored host as TS joins it, before any normalization. `stream` is TS's
// `arg.useStreaming`, which the preview shows in place of the boolean this transport sends and omits when undefined.
pub(super) fn preview(prepared: &PreparedOllamaTurn, config: &CapturedOllamaConfig<'_>, cloud: Option<&CloudRequest>,
    source: &serde_json::Value, stream: Option<&serde_json::Value>, limits: TransportLimits, budget: &Budget) -> Result<String, Failure> {
    use serde_json::value::RawValue;
    #[derive(Serialize)]
    struct Preview<'a> {
        url: String, model: &'a str,
        #[serde(skip_serializing_if = "serde_json::Value::is_null")]
        source: &'a serde_json::Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        stream: Option<&'a serde_json::Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        think: Option<Think>,
        #[serde(skip_serializing_if = "Option::is_none")]
        headers: Option<serde_json::Map<String, serde_json::Value>>,
        body: &'a RawValue,
    }
    let request = request_body(RequestPayload::Preview(prepared, stream), config, cloud, limits, budget)?;
    let invalid = || Failure::Type { stage: Stage::Request, operation: "serialize-request" };
    let headers = (!request.headers.is_empty()).then(|| request.headers.into_iter()
        .map(|(name, value)| (name, serde_json::Value::String(value))).collect());
    let url = if cloud.is_some() { format!("{CLOUD_HOST}/api/chat") } else { format!("{}/api/chat", config.host) };
    let body = serde_json::from_slice(&request.bytes).map_err(|_| invalid())?;
    let preview = Preview { url, model: config.model, source, stream, think: config.think, headers, body };
    serde_json::to_string(&preview).map_err(|_| invalid())
}

#[cfg(test)]
pub(crate) fn request_bytes(prepared: &PreparedOllamaTurn, config: &CapturedOllamaConfig<'_>, limits: TransportLimits, compat: ir::Limits) -> Vec<u8> {
    let budget = Budget::new(compat, Arc::new(std::sync::atomic::AtomicBool::new(false))).expect("request budget");
    match request_body(RequestPayload::Main(prepared), config, None, limits, &budget) {
        Ok(request) => request.bytes,
        Err(_) => panic!("request body"),
    }
}

pub(super) fn endpoint(host: &str, limits: TransportLimits, budget: &Budget) -> Result<(Url, Charge), Failure> {
    if host.len() > limits.max_url_bytes { return Err(Failure::Limit("url-bytes")); }
    // URL parsing and the HTTP engine have opaque workspace. This reservation
    // covers our bounded normalization strings; it is not an RSS guarantee.
    let capacity = host.len().checked_mul(8).and_then(|value| value.checked_add(1024)).ok_or(Failure::Limit("url-bytes"))?;
    let charge = budget.reserve_owned(capacity).map_err(|error| at(Stage::Request, error))?;
    budget.work(host.len()).map_err(|error| at(Stage::Request, error))?;
    let explicit = host.contains("://") || host.starts_with(':');
    let input = if host.is_empty() { "http://127.0.0.1:11434".to_owned() }
        else if host.starts_with(':') { format!("http://127.0.0.1{host}") }
        else if !explicit { format!("http://{host}") } else { host.to_owned() };
    let mut url = Url::parse(&input).map_err(|_| Failure::InvalidHost)?;
    if !matches!(url.scheme(), "http" | "https") { return Err(Failure::InvalidHost); }
    if !url.username().is_empty() { return Err(Failure::Userinfo); }
    url.set_password(None).map_err(|_| Failure::InvalidHost)?;
    let port = url.port().unwrap_or(if !explicit && !host.is_empty() { 11434 } else if url.scheme() == "https" { 443 } else { 80 });
    url.set_port(Some(port)).map_err(|_| Failure::InvalidHost)?;
    url.set_query(None); url.set_fragment(None);
    let mut path = url.path().to_owned();
    if path.ends_with('/') { path.pop(); }
    path.push_str("/api/chat");
    url.set_path(&path);
    if url.as_str().len() > limits.max_url_bytes { return Err(Failure::Limit("url-bytes")); }
    Ok((url, charge))
}
fn user_agent(value: &str, maximum: usize) -> Result<HeaderValue, Failure> {
    if value.len() > maximum { return Err(Failure::Limit("user-agent-bytes")); }
    // Actual Chromium wire uses the raw browser UA, not ollama-js's attempted
    // browser-controlled header. Other WebViews require the same evidence gate.
    HeaderValue::from_str(value).map_err(|_| Failure::Type { stage: Stage::Request, operation: "header-value" })
}
struct HttpSource { response: Response, pending: Option<Chunk>, received: u64, maximum: u64 }
#[async_trait]
impl ChunkSource for HttpSource {
    async fn pull(&mut self, maximum: usize, cancel: &Cancellation, budget: &Budget) -> Result<Option<Chunk>, DecodeError> {
        if let Some(pending) = &mut self.pending {
            if pending.len() != 0 { return Ok(Some(pending.take(maximum))); }
            self.pending = None;
        }
        let bytes = tokio::select! { biased;
            _ = cancel.cancelled() => return Err(DecodeError::Cancelled),
            bytes = self.response.chunk() => bytes.map_err(|_| DecodeError::Reader("HTTP body read failed".to_owned()))?,
        };
        let Some(bytes) = bytes else { return Ok(None) };
        self.received = self.received.checked_add(bytes.len() as u64).filter(|value| *value <= self.maximum).ok_or(DecodeError::Limit("encoded-bytes"))?;
        // The borrowed HTTP frame remains live during this charged copy. Its
        // length reservation accounts overlap, without claiming private capacity.
        let transient = budget.reserve_owned(bytes.len())?;
        let mut pending = Chunk::copy(&bytes, budget)?;
        drop(bytes); drop(transient);
        let result = pending.take(maximum);
        self.pending = Some(pending);
        Ok(Some(result))
    }
}
pub(super) fn http_source(response: Response, maximum: u64, budget: &Budget) -> Result<Box<dyn ChunkSource>, Failure> {
    struct ChargedSource { source: HttpSource, _charge: Charge }
    let source_charge = budget.reserve_owned(size_of::<ChargedSource>()).map_err(|error| at(Stage::Headers, error))?;
    #[async_trait]
    impl ChunkSource for ChargedSource {
        async fn pull(&mut self, maximum: usize, cancel: &Cancellation, budget: &Budget) -> Result<Option<Chunk>, DecodeError> { self.source.pull(maximum, cancel, budget).await }

        fn poll_native_finish(&mut self, cx: &mut Context<'_>, cancel: &Cancellation, budget: &Budget)
            -> Poll<Result<(), DecodeError>>
        {
            budget.check()?;
            if cancel.is_cancelled() { return Poll::Ready(Err(DecodeError::Cancelled)); }
            let source = &mut self.source;
            // Drop the remainder of the already-accounted HTTP frame.
            source.pending = None;
            poll_response_finish(&mut source.response, cx, budget, &mut source.received, source.maximum)
        }
    }
    Ok(Box::new(ChargedSource { source: HttpSource { response, pending: None, received: 0, maximum }, _charge: source_charge }))
}
fn pipeline(response: Response, limits: TransportLimits, budget: &Budget) -> Result<Pipeline, Failure> {
    let chain = decode::encoding_chain(response.headers(), limits.decode, budget)?;
    Ok(Pipeline::new(http_source(response, limits.decode.max_encoded_bytes, budget)?, chain, limits.decode, budget.clone())?)
}
/// Starts the work and value counts anew before the next read of a stream or the next request of a tool loop. A long
/// reply is many reads, and what one may cost does not depend on how many came before. The memory count goes on.
pub(super) fn next_read(budget: &Budget) -> Result<(), Failure> {
    budget.clone().restart_interval().map_err(|error| at(Stage::Body, error))
}

pub(super) async fn read_text(pipeline: Pipeline, maximum: usize, cancel: &Cancellation, budget: &Budget) -> Result<Text, Failure> {
    read_text_with(pipeline, maximum, cancel, budget, |part, output| output.append(part).map_err(|error| at(Stage::Body, error))).await
}

/// `keep` appends what the text keeps of each part.
pub(super) async fn read_text_with(mut pipeline: Pipeline, maximum: usize, cancel: &Cancellation, budget: &Budget,
    mut keep: impl FnMut(&Text, &mut Text) -> Result<(), Failure> + Send) -> Result<Text, Failure> {
    let mut decoder = Utf8Decoder::new();
    let mut output = text("", budget, Stage::Body)?;
    loop {
        next_read(budget)?;
        let part = pipeline.pull(cancel).await?;
        let bytes = part.as_ref().map_or(&[][..], Chunk::bytes);
        let decoded = decoder.decode(bytes, part.is_none(), budget).map_err(|error| at(Stage::Body, error))?;
        keep(&decoded, &mut output)?;
        if output.as_unicode().expect("network decoder emits Unicode").len() > maximum { return Err(Failure::Limit("buffered-body-bytes")); }
        if part.is_none() {
            next_read(budget)?;
            return Ok(output);
        }
    }
}
fn latin1(bytes: &[u8], budget: &Budget) -> Result<Text, Failure> {
    let mut output = text("", budget, Stage::Headers)?;
    for byte in bytes {
        budget.work(1).map_err(|error| at(Stage::Headers, error))?;
        let mut storage = [0; 4];
        output.append(&text(char::from(*byte).encode_utf8(&mut storage), budget, Stage::Headers)?)
            .map_err(|error| at(Stage::Headers, error))?;
    }
    Ok(output)
}
struct ResponseMetadata { status: u16, reason: Text, json: bool }
fn response_metadata(response: &Response, limits: TransportLimits, budget: &Budget) -> Result<ResponseMetadata, Failure> {
    let mut bytes = 0usize;
    for (name, value) in response.headers() {
        bytes = bytes.checked_add(name.as_str().len()).and_then(|length| length.checked_add(value.as_bytes().len())).ok_or(Failure::Limit("response-header-bytes"))?;
        if bytes > limits.decode.max_header_bytes { return Err(Failure::Limit("response-header-bytes")); }
    }
    budget.work(bytes).map_err(|error| at(Stage::Headers, error))?;
    let reason = if matches!(response.version(), Version::HTTP_2 | Version::HTTP_3) {
        text("", budget, Stage::Headers)?
    } else if let Some(reason) = response.extensions().get::<hyper::ext::ReasonPhrase>() {
        if reason.as_bytes().len() > limits.decode.max_header_bytes { return Err(Failure::Limit("status-text-bytes")); }
        latin1(reason.as_bytes(), budget)?
    } else { text(response.status().canonical_reason().unwrap_or(""), budget, Stage::Headers)? };
    let json = response.headers().get_all(CONTENT_TYPE).iter().any(|value|
        value.as_bytes().windows(b"application/json".len()).any(|part| part == b"application/json"));
    Ok(ResponseMetadata { status: response.status().as_u16(), reason, json })
}
fn fallback_message(metadata: &ResponseMetadata, budget: &Budget) -> Result<Text, Failure> {
    let mut output = text(&format!("Error {}: ", metadata.status), budget, Stage::Headers)?;
    output.append(&metadata.reason).map_err(|error| at(Stage::Headers, error))?;
    Ok(output)
}
fn caught_body_failure(failure: &Failure) -> Option<BodyFailure> {
    match failure {
        Failure::Decode(DecodeError::Reader(_)) | Failure::Network { stage: Stage::Body } => Some(BodyFailure::Reader),
        Failure::Decode(DecodeError::Codec { .. } | DecodeError::NoProgress(_)) => Some(BodyFailure::Codec),
        Failure::Compat { error: CompatError::Syntax { .. }, .. } => Some(BodyFailure::Json),
        Failure::Type { operation: "http-error-property", .. } => Some(BodyFailure::Property),
        _ => None,
    }
}
async fn http_failure(body: Pipeline, metadata: ResponseMetadata, limits: TransportLimits, cancel: &Cancellation, budget: &Budget) -> Result<Failure, Failure> {
    let fallback = fallback_message(&metadata, budget)?;
    let read = read_text(body, limits.max_buffered_bytes, cancel, budget).await;
    let chosen = match read {
        Ok(value) if metadata.json => {
            let unicode = value.as_unicode().expect("network decoder emits Unicode");
            match ir::parse_json(unicode, budget) {
                Ok(Value::Null) => Err(Failure::Type { stage: Stage::Headers, operation: "http-error-property" }),
                Ok(mut value) => Ok(value.take(b"error", budget).map_err(|error| at(Stage::Headers, error))?.filter(Value::truthy)),
                Err(error) => Err(at(Stage::BufferedJson, error)),
            }
        }
        Ok(value) => Ok((value.len_units() != 0).then_some(Value::Text(value))),
        Err(error) => Err(error),
    };
    let (error, body_failure) = match chosen {
        Ok(Some(error)) => (error, None),
        Ok(None) => (Value::Text(fallback), None),
        Err(error) => {
            let Some(cause) = caught_body_failure(&error) else { return Err(error) };
            // checkOk catches body/JSON failures but still throws ResponseError.
            // A resource or cancellation failure never enters that fallback.
            (Value::Text(fallback), Some(cause))
        }
    };
    let message = error.to_text(budget).map_err(|error| at(Stage::Headers, error))?;
    Ok(Failure::Http { status_code: metadata.status, error, message, body_failure })
}
fn nullish(value: Option<Value>, budget: &Budget, stage: Stage) -> Result<Value, Failure> {
    match value { None | Some(Value::Null) => empty(budget, stage), Some(value) => Ok(value) }
}
fn message_field<'a>(message: Option<&'a Value>, key: &[u8], budget: &Budget) -> Result<Option<&'a Value>, Failure> {
    match message { None | Some(Value::Null) => Ok(None), Some(value) => value.get(key, budget).map_err(|error| at(Stage::Transform, error)) }
}
fn format_thinking(thinking: Value, content: Value, budget: &Budget) -> Result<Value, Failure> {
    if !thinking.truthy() { return Ok(content); }
    let mut output = text("<Thoughts>\n", budget, Stage::Transform)?;
    output.append(&thinking.to_text(budget).map_err(|error| at(Stage::Transform, error))?).map_err(|error| at(Stage::Transform, error))?;
    output.append(&text("\n</Thoughts>\n\n", budget, Stage::Transform)?).map_err(|error| at(Stage::Transform, error))?;
    output.append(&content.to_text(budget).map_err(|error| at(Stage::Transform, error))?).map_err(|error| at(Stage::Transform, error))?;
    Ok(Value::Text(output))
}
#[derive(Clone, Copy)]
enum ReplyNames<'a> {
    Main(&'a PreparedOllamaTurn),
    Auxiliary { user_name: &'a Text, character_name: Option<&'a Text>, messages: &'a [PromptMessage] },
}
impl<'a> From<&'a PreparedOllamaTurn> for ReplyNames<'a> {
    fn from(value: &'a PreparedOllamaTurn) -> Self { Self::Main(value) }
}
fn markers(names: ReplyNames<'_>, budget: &Budget, mut visit: impl FnMut(Text) -> Result<(), Failure>) -> Result<(), Failure> {
    for marker in ["system note:", "system:", "system note：", "system："] { visit(text(marker, budget, Stage::Transform)?)?; }
    match names {
        ReplyNames::Main(prepared) => {
    for name in std::iter::once(prepared.character_name.as_str()).chain(std::iter::once(prepared.user_name.as_str()))
        .chain(prepared.messages.iter().filter_map(|message| message.name.as_deref())) {
        budget.work(1).map_err(|error| at(Stage::Transform, error))?;
        if name.is_empty() { continue; }
        for suffix in [":", "：", ": ", "： "] {
            let mut marker = text(name, budget, Stage::Transform)?;
            marker.append(&text(suffix, budget, Stage::Transform)?).map_err(|error| at(Stage::Transform, error))?;
            visit(marker)?;
        }
    }
        }
        ReplyNames::Auxiliary { user_name, character_name, messages } => {
            for name in character_name.into_iter().chain(std::iter::once(user_name)).chain(messages.iter().filter_map(|message| message.name.as_ref())) {
                budget.work(1).map_err(|error| at(Stage::Transform, error))?;
                if name.len_units() == 0 { continue; }
                for suffix in [":", "：", ": ", "： "] {
                    let mut marker = name.copy(budget).map_err(|error| at(Stage::Transform, error))?;
                    marker.append(&text(suffix, budget, Stage::Transform)?).map_err(|error| at(Stage::Transform, error))?;
                    visit(marker)?;
                }
            }
        }
    }
    Ok(())
}

fn unstringlize(value: Value, prepared: ReplyNames<'_>, budget: &Budget) -> Result<Value, Failure> {
    match value {
        Value::Text(value) => {
            let mut earliest = None;
            markers(prepared, budget, |marker| {
                if let Some(index) = value.index_of(&marker, budget).map_err(|error| at(Stage::Transform, error))? {
                    earliest = Some(earliest.map_or(index, |previous: usize| previous.min(index)));
                }
                Ok(())
            })?;
            if let Some(index) = earliest {
                let prefix = value.prefix(index, budget).map_err(|error| at(Stage::Transform, error))?;
                Ok(Value::Text(prefix.trim(budget).map_err(|error| at(Stage::Transform, error))?))
            } else { Ok(Value::Text(value)) }
        }
        value @ Value::Array(_) => {
            let values = value.array().expect("array branch");
            markers(prepared, budget, |marker| {
                for value in values {
                    budget.work(1).map_err(|error| at(Stage::Transform, error))?;
                    if let Value::Text(value) = value {
                        budget.work(value.len_units().min(marker.len_units())).map_err(|error| at(Stage::Transform, error))?;
                        if value.equals(&marker) { return Err(Failure::Type { stage: Stage::Transform, operation: "substring" }); }
                    }
                }
                Ok(())
            })?;
            Ok(value)
        }
        _ => Err(Failure::Type { stage: Stage::Transform, operation: "indexOf" }),
    }
}
fn buffered_value<'a>(mut response: Value, prepared: impl Into<ReplyNames<'a>>, budget: &Budget) -> Result<Value, Failure> {
    if matches!(response, Value::Null) { return Err(Failure::Type { stage: Stage::Transform, operation: "message-get" }); }
    let mut message = response.take(b"message", budget).map_err(|error| at(Stage::Transform, error))?.unwrap_or(Value::Null);
    let thinking = nullish(message.take(b"thinking", budget).map_err(|error| at(Stage::Transform, error))?, budget, Stage::Transform)?;
    let content = nullish(message.take(b"content", budget).map_err(|error| at(Stage::Transform, error))?, budget, Stage::Transform)?;
    unstringlize(format_thinking(thinking, content, budget)?, prepared.into(), budget)
}

const THINKING_OPEN: &str = "<Thoughts>\n";
const THINKING_CLOSE: &str = "\n</Thoughts>\n\n";

#[derive(Clone, Copy, PartialEq)]
struct StreamPrefix { thinking: usize, content: usize }

struct StreamState {
    decoder: Utf8Decoder,
    line: Text,
    line_bytes: usize,
    thinking: Text,
    thinking_bytes: usize,
    content: Text,
    content_bytes: usize,
}

impl StreamState {
    fn new(budget: &Budget) -> Result<Self, Failure> {
        Ok(Self { decoder: Utf8Decoder::new(), line: text("", budget, Stage::StreamJson)?, line_bytes: 0,
            thinking: text("", budget, Stage::Transform)?, thinking_bytes: 0,
            content: text("", budget, Stage::Transform)?, content_bytes: 0 })
    }

    fn append_line(&mut self, part: &str, limits: TransportLimits, budget: &Budget) -> Result<(), Failure> {
        self.line_bytes = self.line_bytes.checked_add(part.len()).filter(|length| *length <= limits.max_line_bytes).ok_or(Failure::Limit("ndjson-line-bytes"))?;
        self.line.append(&text(part, budget, Stage::StreamJson)?).map_err(|error| at(Stage::StreamJson, error))
    }

    fn prefix(&self) -> StreamPrefix {
        StreamPrefix { thinking: self.thinking.len_units(), content: self.content.len_units() }
    }

    fn advance_stream(&mut self, limits: TransportLimits, delivery: &mut Delivery<'_>) -> Result<Option<bool>, Failure> {
        let before = self.prefix();
        let Some(terminal) = self.advance(limits, delivery.budget)? else { return Ok(None) };
        // A done frame can carry the final delta or just end the stream.
        if !terminal || self.prefix() != before { delivery.stream_updated(); }
        Ok(Some(terminal))
    }

    fn advance(&mut self, limits: TransportLimits, budget: &Budget) -> Result<Option<bool>, Failure> {
        let line = std::mem::replace(&mut self.line, text("", budget, Stage::StreamJson)?);
        self.line_bytes = 0;
        let value = match ir::parse_json(line.as_unicode().expect("network line is Unicode"), budget) {
            Ok(value) => value,
            Err(CompatError::Syntax { .. }) => return Ok(None),
            Err(error) => return Err(at(Stage::StreamJson, error)),
        };
        if !value.is_object() { return Err(Failure::Type { stage: Stage::SdkIterator, operation: "error-in-message" }); }
        if let Some(error) = value.get(b"error", budget).map_err(|error| at(Stage::SdkIterator, error))? {
            return Err(Failure::Sdk { stage: Stage::SdkIterator, message: error.to_text(budget).map_err(|error| at(Stage::SdkIterator, error))? });
        }
        let message = value.get(b"message", budget).map_err(|error| at(Stage::Transform, error))?;
        let field = |name: &[u8]| -> Result<Option<Text>, Failure> {
            message_field(message, name, budget)?.filter(|value| !matches!(value, Value::Null))
                .map(|value| value.to_text(budget).map_err(|error| at(Stage::Transform, error))).transpose()
        };
        let thinking = field(b"thinking")?;
        let content = field(b"content")?;
        let done = value.get(b"done", budget).map_err(|error| at(Stage::SdkIterator, error))?.is_some_and(Value::truthy);
        let success = match value.get(b"status", budget).map_err(|error| at(Stage::SdkIterator, error))? {
            Some(Value::Text(status)) => { budget.work(7).map_err(|error| at(Stage::SdkIterator, error))?; status.equals_ascii(b"success") }
            _ => false,
        };
        let (thinking_bytes, thinking_units) = joined_size(&self.thinking, self.thinking_bytes, thinking.as_ref(), budget)?;
        let (content_bytes, content_units) = joined_size(&self.content, self.content_bytes, content.as_ref(), budget)?;
        let markup = if thinking_units != 0 { THINKING_OPEN.len() + THINKING_CLOSE.len() } else { 0 };
        if 1usize.saturating_add(thinking_units).saturating_add(content_units).saturating_add(markup) > limits.max_output_value_units {
            return Err(Failure::Limit("output-value-units"));
        }
        if thinking_bytes.saturating_add(content_bytes).saturating_add(markup) > limits.max_output_bytes {
            return Err(Failure::Limit("formatted-output-bytes"));
        }
        if let Some(thinking) = thinking { self.thinking.append(&thinking).map_err(|error| at(Stage::Transform, error))?; }
        if let Some(content) = content { self.content.append(&content).map_err(|error| at(Stage::Transform, error))?; }
        self.thinking_bytes = thinking_bytes;
        self.content_bytes = content_bytes;
        Ok(Some(done || success))
    }

    fn output(&self, prefix: StreamPrefix, budget: &Budget) -> Result<Value, Failure> {
        let copy = |part: &Text, len| -> Result<Text, Failure> {
            let failed = |error| at(Stage::Transform, error);
            if len == part.len_units() { return part.copy(budget).map_err(failed); }
            part.prefix(len, budget).map_err(failed)
        };
        let content = copy(&self.content, prefix.content)?;
        if prefix.thinking == 0 { return Ok(Value::Text(content)); }
        let mut output = text(THINKING_OPEN, budget, Stage::Transform)?;
        output.append(&copy(&self.thinking, prefix.thinking)?).map_err(|error| at(Stage::Transform, error))?;
        output.append(&text(THINKING_CLOSE, budget, Stage::Transform)?).map_err(|error| at(Stage::Transform, error))?;
        output.append(&content).map_err(|error| at(Stage::Transform, error))?;
        Ok(Value::Text(output))
    }

    #[cfg(test)]
    fn frame(&mut self, limits: TransportLimits, budget: &Budget) -> Result<Option<(Value, bool)>, Failure> {
        self.advance(limits, budget)?.map(|terminal| {
            Ok((self.output(self.prefix(), budget)?, terminal))
        }).transpose()
    }
}

// Isolated UTF-16 units count as replacement characters unless two parts join to form a pair.
pub(super) fn joined_size(previous: &Text, bytes: usize, next: Option<&Text>, budget: &Budget) -> Result<(usize, usize), Failure> {
    let Some(next) = next else { return Ok((bytes, previous.len_units())); };
    let next_bytes = next.utf8_accounting_len(budget).map_err(|error| at(Stage::Transform, error))?;
    let paired = previous.as_unicode().is_none() && next.as_unicode().is_none()
        && previous.units().last().is_some_and(|u| (0xd800..=0xdbff).contains(&u))
        && next.units().next().is_some_and(|u| (0xdc00..=0xdfff).contains(&u));
    Ok((bytes.saturating_add(next_bytes).saturating_sub(2 * usize::from(paired)),
        previous.len_units().saturating_add(next.len_units())))
}

#[derive(Default)]
struct CloudFraming { depth: usize, in_string: bool, escaped: bool }

impl CloudFraming {
    fn closes_object(&mut self, character: char) -> bool {
        if self.escaped {
            self.escaped = false;
        } else if character == '\\' && self.in_string {
            self.escaped = true;
        } else if character == '"' {
            self.in_string = !self.in_string;
        } else if !self.in_string {
            match character {
                '{' => self.depth += 1,
                '}' => {
                    self.depth = self.depth.saturating_sub(1);
                    return self.depth == 0;
                }
                _ => (),
            }
        }
        false
    }
}

async fn stream(mut body: Pipeline, delivery: &mut Delivery<'_>, limits: TransportLimits) -> Result<(), Failure> {
    let mut state = StreamState::new(delivery.budget)?;
    let mut framing = delivery.cloud.then(CloudFraming::default);
    let (mut shown, mut pending) = (state.prefix(), false);
    let paced = delivery.stream_ready_at().is_some();
    let (cancel, budget) = (delivery.cancel, delivery.budget);
    loop {
        next_read(budget)?;
        let part = delivery.read_part(body.pull(cancel), &mut pending, limits, || state.output(shown, budget)).await?
            .unwrap_or(Err(DecodeError::Cancelled));
        let result: Result<bool, Failure> = async {
            let part = part?;
            let eof = part.is_none();
            let decoded = state.decoder.decode(part.as_ref().map_or(&[][..], Chunk::bytes), eof, delivery.budget)
                .map_err(|error| at(Stage::Body, error))?;
            let mut remaining = decoded.as_unicode().expect("network decoder emits Unicode");
            while !remaining.is_empty() {
                let boundary = match &mut framing {
                    Some(framing) => remaining.find(|character| framing.closes_object(character) || character == '\n'),
                    None => remaining.find('\n'),
                };
                let (frame, rest) = remaining.split_at(boundary.map_or(remaining.len(), |index| index + 1));
                remaining = rest;
                state.append_line(frame.strip_suffix('\n').unwrap_or(frame), limits, delivery.budget)?;
                if boundary.is_some() {
                    if let Some(terminal) = state.advance_stream(limits, delivery)? {
                        if terminal { return Ok(true); }
                        shown = state.prefix();
                        if paced {
                            pending = true;
                        } else {
                            let value = state.output(shown, budget)?;
                            delivery.publish_snapshot(value, limits, false, false).await?;
                        }
                    }
                }
            }
            if eof {
                if state.line_bytes != 0 {
                    if let Some(terminal) = state.advance_stream(limits, delivery)? {
                        if terminal { return Ok(true); }
                        shown = state.prefix();
                        pending = true;
                    }
                }
                return Err(Failure::Sdk { stage: Stage::SdkIterator,
                    message: text("Did not receive done or success response in stream.", delivery.budget, Stage::SdkIterator)? });
            }
            Ok(false)
        }.await;
        match result {
            Ok(true) => {
                drop(body);
                let value = state.output(state.prefix(), delivery.budget)?;
                return delivery.publish_snapshot(value, limits, false, true).await;
            }
            Ok(false) => (),
            Err(error) => {
                drop(body);
                if !cancel.is_cancelled() {
                    let rest = pending.then(|| state.output(shown, budget)).transpose()?;
                    delivery.settle_stream(rest, limits).await?;
                }
                return Err(error);
            }
        }
    }
}

enum RequestPayload<'a> { Main(&'a PreparedOllamaTurn), Memory(&'a Value), Preview(&'a PreparedOllamaTurn, Option<&'a serde_json::Value>) }
struct OpenResponse {
    secrets: Option<RequestSecrets>,
    body: Pipeline, _client: reqwest::Client, _metadata: ResponseMetadata,
    _url_charge: Charge, _agent_charge: Charge, _body_charge: Charge, _extra_body_charge: Option<Charge>,
}
pub(super) fn exposes_cloud_credential(history: &[Url], next: &Url) -> bool {
    let Some(previous) = history.last() else { return false; };
    let same_authority = |url: &Url| {
        url.host_str() == next.host_str() && url.port_or_known_default() == next.port_or_known_default()
    };
    // reqwest drops Authorization when an earlier hop changes authority.
    previous.scheme() == "https" && next.scheme() == "http" && history.iter().all(same_authority)
}

// Local Ollama uses the WebView's fetch. The Cloud HTTP plugin permits caller-supplied headers.
fn browser_header(name: &str, value: &str) -> bool {
    let name = name.to_ascii_lowercase();
    if name.starts_with("proxy-") || name.starts_with("sec-") { return false; }
    match name.as_str() {
        "accept-charset" | "accept-encoding" | "access-control-request-headers" | "access-control-request-method" |
        "connection" | "content-length" | "cookie" | "cookie2" | "date" | "dnt" | "expect" | "host" | "keep-alive" |
        "origin" | "referer" | "set-cookie" | "te" | "trailer" | "transfer-encoding" | "upgrade" | "via" => false,
        "x-http-method" | "x-http-method-override" | "x-method-override" => !value.split(',').any(|method|
            ["connect", "trace", "track"].iter().any(|blocked| method.trim().eq_ignore_ascii_case(blocked))),
        _ => true,
    }
}

// The WebView asks this device without the proxy of the system.
fn without_proxy(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(name)) => name == "localhost" || name.ends_with(".localhost"),
        Some(url::Host::Ipv4(address)) => address.is_loopback(),
        Some(url::Host::Ipv6(address)) => address.is_loopback(),
        None => false,
    }
}

async fn response_body(payload: RequestPayload<'_>, config: &CapturedOllamaConfig<'_>, cloud: Option<&CloudRequest>, limits: TransportLimits, budget: &Budget, cancel: &Cancellation,
    interceptors: Option<&TransportContext>) -> Result<OpenResponse, Failure> {
    limits.validate()?;
    budget.check().map_err(|error| at(Stage::Request, error))?;
    let (url, _url_charge) = match cloud { Some(cloud) => cloud.endpoint(limits, budget)?, None => endpoint(config.host, limits, budget)? };
    if config.browser_user_agent.len() > limits.max_user_agent_bytes { return Err(Failure::Limit("user-agent-bytes")); }
    let _agent_charge = budget.reserve_owned(config.browser_user_agent.len()).map_err(|error| at(Stage::Request, error))?;
    let agent = user_agent(config.browser_user_agent, limits.max_user_agent_bytes)?;
    let RequestBody { mut bytes, charge: mut _body_charge, extra: mut _extra_body_charge, mut headers } =
        request_body(payload, config, cloud, limits, budget)?;
    // The SDK keeps its own defaults even when a custom header uses different casing.
    headers.retain(|(name, value)| !["accept", "content-type", "user-agent"].iter().any(|default| name.eq_ignore_ascii_case(default))
        && (cloud.is_some() || browser_header(name, value)));
    let secrets = RequestSecrets::from_headers(&headers, budget)?;
    let headers = custom_headers(headers, limits.decode.max_header_bytes, budget)?;
    let authenticated = headers.keys().any(|name| auth_header(name.as_str()));
    // The Ollama SDK request of Ollama Cloud passes its JSON text through the plugin body interceptors.
    if let (Some(context), Some(_)) = (interceptors.filter(|context| context.interceptors.is_some()), cloud) {
        super::provider_http::intercept_body(&mut bytes, "ollama_sdk", super::provider_http::BodyForm::Text, context).await?;
        if bytes.len() > limits.max_request_bytes { return Err(Failure::Limit("request-bytes")); }
        drop((_body_charge, _extra_body_charge.take()));
        _body_charge = budget.reserve_owned(bytes.capacity()).map_err(|error| at(Stage::Request, error))?;
    }
    #[cfg(all(test, target_os = "windows"))]
    crate::ollama_ui_verification::adapters::observe(crate::ollama_ui_verification::controller::Kind::RequestFormatted);
    let builder = crate::platform_tls::client_builder();
    let builder = if let Some(cloud) = cloud {
        #[cfg(test)]
        let loopback = cloud.loopback.is_some();
        #[cfg(test)]
        let builder = if loopback { builder.no_proxy() } else { builder };
        builder.read_timeout(cloud.idle_timeout()).redirect(reqwest::redirect::Policy::custom(move |attempt| {
            #[cfg(test)]
            if loopback && attempt.url().host_str() != Some("127.0.0.1") {
                return attempt.error("Expected a synthetic loopback redirect");
            }
            if authenticated && exposes_cloud_credential(attempt.previous(), attempt.url()) {
                return attempt.error("Refusing to forward authorization over plaintext");
            }
            reqwest::redirect::Policy::limited(10).redirect(attempt)
        }))
    } else {
        let builder = if without_proxy(&url) { builder.no_proxy() } else { builder };
        builder.no_gzip().no_brotli().no_deflate().no_zstd()
            .retry(reqwest::retry::never()).redirect(reqwest::redirect::Policy::custom(move |attempt| {
                if authenticated && exposes_cloud_credential(attempt.previous(), attempt.url()) {
                    attempt.error("Refusing to forward authorization over plaintext")
                } else if !matches!(attempt.url().scheme(), "http" | "https") || !attempt.url().username().is_empty() || attempt.url().password().is_some() {
                    attempt.error("Redirect URL is not fetchable")
                } else { reqwest::redirect::Policy::limited(20).redirect(attempt) }
            }))
    };
    let client = builder.build().map_err(|_| Failure::Network { stage: Stage::Request })?;
    #[cfg(test)]
    crate::platform_tls::loopback::assert_local(&url);
    const SOURCE: &str = "native-generation-ollama";
    let bytes = bytes::Bytes::from(bytes);
    let listed = interceptors.and_then(|context| context.remember(SOURCE, &url, || Some(bytes.clone().into())));
    let request = client.post(url).header(CONTENT_TYPE, "application/json").header(ACCEPT, "application/json")
        .header(USER_AGENT, agent).headers(headers).body(bytes);
    let source = interceptors.map_or(SOURCE.into(), |context| context.log_source(SOURCE));
    let send = async {
        let failed = |_| Failure::Network { stage: Stage::Headers };
        if let Some(cloud) = cloud {
            let logged = risunest_network_log::reqwest::RequestBuilderExt::send_logged(request, source);
            tokio::time::timeout(cloud.idle_timeout(), logged).await
                .map_err(|_| Failure::Network { stage: Stage::Headers })?.map_err(failed)
        } else {
            let request = request.header(ACCEPT_ENCODING, "gzip, deflate, br, zstd");
            risunest_network_log::reqwest::RequestBuilderExt::send_logged(request, source).await.map_err(failed)
        }
    };
    let response = tokio::select! { biased;
        _ = cancel.cancelled() => return Err(Failure::Cancelled),
        response = send => response?,
    };
    let mut metadata = response_metadata(&response, limits, budget)?;
    if cloud.is_some() {
        metadata.reason = text(response.status().canonical_reason().unwrap_or(""), budget, Stage::Headers)?;
    }
    let body = pipeline(response, limits, budget)?.shown_with(listed);
    if !(200..300).contains(&metadata.status) {
        let failure = http_failure(body, metadata, limits, cancel, budget).await?;
        return Err(redact_failure(failure, secrets.as_ref().map(|secrets| &secrets.diagnostics), budget));
    }
    Ok(OpenResponse { body, secrets, _client: client, _metadata: metadata, _url_charge, _agent_charge, _body_charge, _extra_body_charge })
}

async fn buffered_body(body: Pipeline, names: ReplyNames<'_>, limits: TransportLimits, budget: &Budget,
    cancel: &Cancellation) -> Result<Value, Failure> {
    let decoded = read_text(body, limits.max_buffered_bytes, cancel, budget).await?;
    #[cfg(all(test, target_os = "windows"))]
    crate::ollama_ui_verification::adapters::observe(crate::ollama_ui_verification::controller::Kind::BufferDecoded);
    let value = ir::parse_json(decoded.as_unicode().expect("network body is Unicode"), budget).map_err(|error| at(Stage::BufferedJson, error))?;
    #[cfg(all(test, target_os = "windows"))]
    crate::ollama_ui_verification::adapters::observe(crate::ollama_ui_verification::controller::Kind::JsonParsed);
    drop(decoded);
    let value = buffered_value(value, names, budget)?;
    #[cfg(all(test, target_os = "windows"))]
    crate::ollama_ui_verification::adapters::observe(crate::ollama_ui_verification::controller::Kind::ResponseTransformed);
    Ok(value)
}


pub(crate) struct BufferedOllamaRequest<'a> {
    pub body: &'a Value,
    pub messages: &'a [PromptMessage],
    pub user_name: &'a Text,
    pub character_name: Option<&'a Text>,
}

// A subrequest shares the main transport's request, decoding and cleanup, without a generation delivery sink.
pub(super) async fn buffered(request: BufferedOllamaRequest<'_>, config: &CapturedOllamaConfig<'_>, cloud: Option<&CloudRequest>,
    limits: TransportLimits, context: &TransportContext) -> Result<Value, Failure> {
    let budget = &context.budget;
    let cancel = &context.cancel;
    let response = response_body(RequestPayload::Memory(request.body), config, cloud, limits, budget, cancel, Some(context)).await?;
    let names = ReplyNames::Auxiliary { user_name: request.user_name, character_name: request.character_name, messages: request.messages };
    let mut value = buffered_body(response.body, names, limits, budget, cancel).await?;
    if let Some(secrets) = response.secrets { value = redact_output(value, &secrets.output, budget)?; }
    budget.check().map_err(|error| at(Stage::Transform, error))?;
    output_value_units(&value, limits.max_output_value_units, budget)?;
    if let Value::Text(value) = &value {
        if value.utf8_accounting_len(budget).map_err(|error| at(Stage::Transform, error))? > limits.max_output_bytes {
            return Err(Failure::Limit("formatted-output-bytes"));
        }
    }
    Ok(value)
}

pub(super) async fn streamed_sub_request(body: &Value, config: &CapturedOllamaConfig<'_>, cloud: Option<&CloudRequest>,
    limits: TransportLimits, delivery: &mut Delivery<'_>, context: &TransportContext) -> Result<(), Failure> {
    let limits = limits.streamed();
    let response = response_body(RequestPayload::Memory(body), config, cloud, limits, delivery.budget, delivery.cancel, Some(context)).await?;
    let diagnostics = delivery.configure_response(cloud, response.secrets);
    stream(response.body, delivery, limits).await
        .map_err(|failure| redact_failure(failure, diagnostics.as_ref(), delivery.budget))
}

async fn execute(prepared: &PreparedOllamaTurn, config: &CapturedOllamaConfig<'_>, cloud: Option<&CloudRequest>, limits: TransportLimits, delivery: &mut Delivery<'_>,
    context: &TransportContext) -> Result<(), Failure> {
    let limits = if config.streaming { limits.streamed() } else { limits };
    let response = response_body(RequestPayload::Main(prepared), config, cloud, limits, delivery.budget, delivery.cancel, Some(context)).await?;
    let diagnostics = delivery.configure_response(cloud, response.secrets);
    if config.streaming {
        delivery.stream_opened();
        return stream(response.body, delivery, limits).await
            .map_err(|failure| redact_failure(failure, diagnostics.as_ref(), delivery.budget));
    }
    let value = buffered_body(response.body, ReplyNames::Main(prepared), limits, delivery.budget, delivery.cancel).await?;
    delivery.publish_buffered(value, limits).await
}

pub(crate) struct TransportContext {
    pub(super) budget: Budget,
    pub(super) cancel: Cancellation,
    // The WebView's plugin body interceptors, when the capture registered any.
    pub(super) interceptors: Option<std::sync::Arc<super::host_port::HostPort>>,
    // The generation ID of the chat reply these requests are sent for. The network log keeps it with each of them.
    pub(super) reply_id: Option<std::sync::Arc<str>>,
    // Whether the message view of that reply lists these requests.
    pub(super) listed: Option<super::request_history::SendRequests>,
}
impl TransportContext {
    pub fn new(limits: ir::Limits, cancel: Cancellation) -> Result<Self, Failure> {
        let budget = Budget::new(limits, cancel.flag()).map_err(|error| at(Stage::Request, error))?;
        Ok(Self { budget, cancel, interceptors: None, reply_id: None, listed: None })
    }
    /// A context with its own budget and cancellation for a request that accompanies the reply's own and is not listed.
    pub(super) fn detached(&self, cancel: Cancellation) -> Result<Self, Failure> {
        Ok(Self { reply_id: self.reply_id.clone(), ..Self::new(*self.budget.limits(), cancel)? })
    }
    pub(super) fn log_source<'a>(&'a self, name: &'a str) -> risunest_network_log::Source<'a> {
        risunest_network_log::Source { name, reply_id: self.reply_id.as_deref() }
    }
    /// Lists a request that is about to be sent for the reply.
    pub(super) fn remember(&self, source: &str, url: &Url, body: impl FnOnce() -> Option<reqwest::Body>)
        -> Option<std::sync::Arc<super::request_history::SentRequest>> {
        self.listed.as_ref()?.remember(self.reply_id.as_ref()?, source, url, body()?)
    }
}
pub(super) async fn generate(prepared: &PreparedOllamaTurn, config: &CapturedOllamaConfig<'_>, cloud: Option<&CloudRequest>, limits: TransportLimits,
    context: &TransportContext, sink: &mut dyn OutputSink) -> Outcome {
    let mut delivery = Delivery::new(context, sink);
    let result = execute(prepared, config, cloud, limits, &mut delivery, context).await;
    delivery.settle(result)
}
#[cfg(test)]
mod tests {
    use super::*;
    use super::super::ollama_decode::{tests as wire, Coding};
    use std::sync::{atomic::{AtomicBool, Ordering}, Arc};
    use tokio::sync::Notify;

    fn limits() -> TransportLimits {
        TransportLimits { decode: wire::limits(), max_request_bytes: 65536, max_url_bytes: 4096, max_user_agent_bytes: 4096,
            max_buffered_bytes: 65536, max_line_bytes: 65536, max_stream_bytes: 65536, max_output_bytes: 65536, max_output_value_units: 65536 }
    }

    #[test]
    fn cloud_blocks_only_a_downgrade_that_would_preserve_bearer() {
        let url = |value: &str| Url::parse(value).unwrap();
        let first = url("https://ollama.com/api/chat");
        let same_authority = url("http://ollama.com:443/plain");
        assert!(exposes_cloud_credential(std::slice::from_ref(&first), &same_authority));
        assert!(!exposes_cloud_credential(std::slice::from_ref(&first), &url("http://ollama.com/plain")));
        assert!(!exposes_cloud_credential(std::slice::from_ref(&first), &url("https://ollama.com/secure")));
        assert!(!exposes_cloud_credential(std::slice::from_ref(&first), &url("http://synthetic.invalid:443/plain")));
        let foreign = url("https://synthetic.invalid/redirected");
        assert!(!exposes_cloud_credential(&[first, foreign], &url("http://synthetic.invalid:443/plain")));
    }
    fn prepared() -> PreparedOllamaTurn {
        PreparedOllamaTurn { lua_edit_output: false, request_triggers: false, messages: Vec::new(), before_request: None, buffered_messages: None, ollama_format: None, bias: Vec::new(), bias_tokens: Default::default(),
            chat_bias: Vec::new(), deferred_chat_bias_error: None, deferred_novelai_bias_error: None, input_tokens: 0.into(), output_tokens: 1.into(), max_context: 4096.into(), last_memory: None,
            character_name: "Synthetic".into(), user_name: "Earlier".into(), prompt_info: None, token_breakdown: None, stop_strings: None, schema: None, memory_time: Default::default(), tools: Default::default(), banned: Default::default() }
    }
    fn parse(input: &str, budget: &Budget) -> Value { ir::parse_json(input, budget).unwrap() }
    fn string(value: &Value) -> Option<&str> { match value { Value::Text(value) => value.as_unicode(), _ => None } }

    #[test]
    fn buffered_shape_coercion_and_earliest_speaker_match_the_actual_adapter() {
        let cancel = Cancellation::new(); let budget = wire::budget(&cancel); let prepared = prepared();
        let value = buffered_value(parse(r#"{"message":{"content":" kept Earlier: first system: later "}}"#, &budget), &prepared, &budget).unwrap();
        assert_eq!(string(&value), Some("kept"));
        let value = buffered_value(parse(r#"{"message":{"content":[1,null]}}"#, &budget), &prepared, &budget).unwrap();
        assert_eq!(value.array().unwrap().len(), 2);
        assert!(matches!(buffered_value(parse(r#"{"message":{"content":["system:"]}}"#, &budget), &prepared, &budget), Err(Failure::Type { operation: "substring", .. })));
        assert!(matches!(buffered_value(parse(r#"{"message":{"content":42}}"#, &budget), &prepared, &budget), Err(Failure::Type { operation: "indexOf", .. })));
        let value = buffered_value(parse(r#"{"message":{"thinking":[],"content":false}}"#, &budget), &prepared, &budget).unwrap();
        assert_eq!(string(&value), Some("<Thoughts>\n\n</Thoughts>\n\nfalse"));
        assert!(matches!(buffered_value(Value::Null, &prepared, &budget), Err(Failure::Type { operation: "message-get", .. })));
    }

    #[test]
    fn streamed_presence_primitive_and_surrogate_rules_remain_distinct() {
        let cancel = Cancellation::new(); let budget = wire::budget(&cancel); let mut state = StreamState::new(&budget).unwrap();
        state.append_line(r#"{"error":0,"done":true}"#, limits(), &budget).unwrap();
        assert!(matches!(state.frame(limits(), &budget), Err(Failure::Sdk { message, .. }) if message.as_unicode() == Some("0")));
        state.append_line("null", limits(), &budget).unwrap();
        assert!(matches!(state.frame(limits(), &budget), Err(Failure::Type { operation: "error-in-message", .. })));
        state.append_line(r#"{"message":{"content":"\ud800"}}"#, limits(), &budget).unwrap();
        let (first, done) = state.frame(limits(), &budget).unwrap().unwrap(); assert!(!done);
        assert!(matches!(first, Value::Text(value) if value.units().eq([0xd800])));
        state.append_line(r#"{"message":{"content":"\udc00"},"done":[]}"#, limits(), &budget).unwrap();
        let (second, done) = state.frame(limits(), &budget).unwrap().unwrap(); assert!(done);
        assert_eq!(string(&second), Some("\u{10000}"));
        state.append_line("malformed", limits(), &budget).unwrap(); assert!(state.frame(limits(), &budget).unwrap().is_none());
        // The pending-line cap spans fragments of one line, then restarts with the next line.
        let mut line = limits(); line.max_line_bytes = 4;
        state.append_line("{}", line, &budget).unwrap(); state.append_line("  ", line, &budget).unwrap();
        assert!(matches!(state.append_line(" ", line, &budget), Err(Failure::Limit("ndjson-line-bytes"))));
        let mut state = StreamState::new(&budget).unwrap();
        state.append_line("{}  ", line, &budget).unwrap();
        assert!(state.frame(limits(), &budget).unwrap().is_some());
        state.append_line("null", line, &budget).unwrap();
    }

    enum Gate { Accept, CreditHold, CreditFailure, OfferHold, Unknown }
    struct Sink { gate: Gate, entered: Arc<Notify>, accepted: Arc<AtomicBool> }
    #[async_trait]
    impl OutputSink for Sink {
        async fn credit(&mut self) -> Result<(), ConsumerStop> {
            match self.gate {
                Gate::CreditFailure => Err(ConsumerStop::Failed),
                Gate::CreditHold => { self.entered.notify_one(); std::future::pending().await }
                _ => Ok(()),
            }
        }
        async fn offer(&mut self, _: Arc<Snapshot>) -> OfferResult {
            match self.gate {
                Gate::OfferHold => { self.entered.notify_one(); std::future::pending().await }
                Gate::Unknown => OfferResult::Unknown,
                _ => { self.accepted.store(true, Ordering::Release); OfferResult::Accepted }
            }
        }
    }
    #[tokio::test]
    async fn terminal_releases_body_before_credit_and_cancellation_retains_only_offered_uncertainty() {
        let codecs = [("gzip", Coding::Gzip), ("deflate", Coding::Deflate), ("br", Coding::Brotli), ("zstd", Coding::Zstd), ("gzip, br", Coding::Gzip)];
        for (credit_hold, (header, coding)) in [true, false].into_iter().flat_map(|credit| codecs.map(|codec| (credit, codec))) {
            let cancel = Cancellation::new(); let budget = wire::budget(&cancel); let entered = Arc::new(Notify::new());
            let gate = if credit_hold { Gate::CreditHold } else { Gate::OfferHold };
            let mut sink = Sink { gate, entered: entered.clone(), accepted: Arc::new(AtomicBool::new(false)) };
            let mut encoded = wire::encode(coding, b"{\"message\":{\"content\":\"terminal\"},\"done\":true}\n");
            if header == "gzip, br" { encoded = wire::encode(Coding::Brotli, &encoded); }
            let (body, closed, _) = wire::pipeline(vec![wire::Action::Data(encoded), wire::Action::Hold(Arc::new(Notify::new()))], header, wire::limits(), &budget);
            let mut delivery = Delivery::with_budget(&cancel, &budget, &mut sink);
            {
                let pending = stream(body, &mut delivery, limits()); tokio::pin!(pending);
                tokio::select! {
                    result = &mut pending => panic!("held delivery settled early: {result:?}"),
                    _ = entered.notified() => (),
                }
                assert!(closed.load(Ordering::Acquire), "{header}: terminal body must be dropped before waiting for credit or offer acknowledgement");
                cancel.cancel();
                assert!(matches!(pending.await, Err(Failure::Cancelled)));
            }
            assert!(delivery.last.is_none());
            assert_eq!(delivery.in_flight.as_ref().map(|value| value.sequence), if credit_hold { None } else { Some(1) });
        }
    }
    #[tokio::test]
    async fn terminal_normal_requires_acceptance_and_sink_failure_never_claims_it() {
        for gate in [Gate::Accept, Gate::CreditFailure, Gate::Unknown] {
            let normal = matches!(gate, Gate::Accept); let unknown = matches!(gate, Gate::Unknown);
            let cancel = Cancellation::new(); let budget = wire::budget(&cancel);
            let mut sink = Sink { gate, entered: Arc::new(Notify::new()), accepted: Arc::new(AtomicBool::new(false)) };
            let (body, closed, _) = wire::pipeline(vec![wire::Action::Data(b"{\"done\":true}\n".to_vec()), wire::Action::Error], "", wire::limits(), &budget);
            let mut delivery = Delivery::with_budget(&cancel, &budget, &mut sink);
            let result = stream(body, &mut delivery, limits()).await;
            assert_eq!(result.is_ok(), normal); assert!(closed.load(Ordering::Acquire));
            assert_eq!(delivery.last.is_some(), normal); assert_eq!(delivery.in_flight.is_some(), unknown);
            if unknown { assert!(matches!(result, Err(Failure::DeliveryUnknown))); }
            else if !normal { assert!(matches!(result, Err(Failure::Consumer { stage: Stage::Credit }))); }
            cancel.cancel();
            assert_eq!(delivery.last.is_some(), normal, "a later event cannot rewrite settled acceptance");
        }
    }
    struct PacedSink {
        ready_at: tokio::time::Instant,
        snapshots: Vec<(u64, bool, String)>,
        signal: Option<(usize, Cancellation)>,
    }

    #[async_trait]
    impl OutputSink for PacedSink {
        fn stream_ready_at(&self) -> Option<tokio::time::Instant> { Some(self.ready_at) }
        async fn credit(&mut self) -> Result<(), ConsumerStop> { Ok(()) }
        async fn offer(&mut self, snapshot: Arc<Snapshot>) -> OfferResult {
            self.snapshots.push((snapshot.sequence, snapshot.terminal, string(&snapshot.value).unwrap().into()));
            self.ready_at = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
            if let Some((after, cancel)) = &self.signal {
                if *after == self.snapshots.len() { cancel.cancel(); }
            }
            if snapshot.terminal { OfferResult::Accepted } else { OfferResult::Observed }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn paced_stream_batches_per_read_and_processes_pending_text_when_the_provider_stalls() {
        let cancel = Cancellation::new();
        let budget = wire::budget(&cancel);
        let mut sink = PacedSink { ready_at: tokio::time::Instant::now(), snapshots: Vec::new(), signal: Some((2, cancel.clone())) };
        let first = concat!(r#"{"message":{"content":"a"}}"#, "\n", r#"{"message":{"content":"b"}}"#, "\n").as_bytes().to_vec();
        let third = b"{\"message\":{\"content\":\"c\"}}\n".to_vec();
        let (body, _, _) = wire::pipeline(vec![wire::Action::Data(first), wire::Action::Data(third),
            wire::Action::Hold(Arc::default())], "", wire::limits(), &budget);
        let mut delivery = Delivery::with_budget(&cancel, &budget, &mut sink);
        let result = tokio::time::timeout(std::time::Duration::from_secs(20), stream(body, &mut delivery, limits()))
            .await.expect("a stalled provider must not hold a due preview");
        let outcome = delivery.settle(result);
        assert!(matches!(outcome.settlement, Settlement::Cancelled(_)));
        assert!(outcome.last_accepted.is_none() && outcome.in_flight.is_none());
        assert_eq!(sink.snapshots, vec![(1, false, "ab".into()), (1, false, "abc".into())]);
    }

    #[tokio::test(start_paused = true)]
    async fn paced_stream_accepts_only_its_terminal_snapshot_and_flushes_prefix_before_late_errors() {
        for (last, max_bytes, complete) in [
            (Some(r#"{"message":{"content":"cd"},"done":true}"#), 8, true),
            (Some(r#"{"error":"late"}"#), 8, false),
            (Some(r#"{"message":{"content":"overflow"}}"#), 3, false),
            (None, 8, false),
        ] {
            let cancel = Cancellation::new();
            let budget = wire::budget(&cancel);
            let mut sink = PacedSink { ready_at: tokio::time::Instant::now(), snapshots: Vec::new(), signal: None };
            let first = b"{\"message\":{\"content\":\"a\"}}\n".to_vec();
            let b = r#"{"message":{"content":"b"}}"#;
            let later = last.map_or_else(|| b.to_owned(), |last| format!("{b}\n{last}\n")).into_bytes();
            let (body, _, _) = wire::pipeline(vec![wire::Action::Data(first), wire::Action::Data(later)], "", wire::limits(), &budget);
            let mut delivery = Delivery::with_budget(&cancel, &budget, &mut sink);
            let mut limits = limits();
            limits.max_output_bytes = max_bytes;
            let result = stream(body, &mut delivery, limits).await;
            let outcome = delivery.settle(result);
            assert_eq!(outcome.last_accepted.as_ref().map(|snapshot| snapshot.sequence), complete.then_some(1));
            assert!(outcome.in_flight.is_none());
            let expected = if complete {
                assert!(matches!(outcome.settlement, Settlement::Normal));
                "abcd"
            } else {
                if last.is_none() {
                    assert!(matches!(outcome.settlement, Settlement::Failed(Failure::Sdk { message, .. })
                        if message.as_unicode() == Some("Did not receive done or success response in stream.")));
                } else {
                    assert!(matches!(outcome.settlement, Settlement::Failed(Failure::Sdk { .. } | Failure::Limit("formatted-output-bytes"))));
                }
                "ab"
            };
            assert_eq!(sink.snapshots, vec![(1, false, "a".into()), (1, complete, expected.into())]);
        }
    }

    #[test]
    fn context_construction_ties_cpu_and_io_cancellation_to_one_owner_handle() {
        let cancel = Cancellation::new();
        let context = TransportContext::new(ir::Limits { max_owned_bytes: 4096, max_json_bytes: 1024,
            max_text_units: 1024, max_values: 64, max_depth: 8, max_work: 4096 }, cancel.clone()).unwrap();
        cancel.cancel_as(decode::CancelOrigin::Owner);
        assert!(context.cancel.is_cancelled());
        assert_eq!(context.cancel.origin(), decode::CancelOrigin::Owner);
        assert_eq!(context.budget.work(1).unwrap_err(), CompatError::Cancelled);
    }

    #[tokio::test]
    async fn previous_acceptance_survives_later_failure_and_simultaneously_ready_cancel() {
        use std::sync::atomic::AtomicU8;
        struct SelectiveSink { mode: Arc<AtomicU8>, entered: Arc<Notify>, release: Arc<Notify> }
        #[async_trait]
        impl OutputSink for SelectiveSink {
            async fn credit(&mut self) -> Result<(), ConsumerStop> {
                match self.mode.load(Ordering::Acquire) {
                    1 => Err(ConsumerStop::Failed),
                    2 => { self.entered.notify_one(); self.release.notified().await; Ok(()) }
                    _ => Ok(()),
                }
            }
            async fn offer(&mut self, _: Arc<Snapshot>) -> OfferResult {
                if self.mode.load(Ordering::Acquire) == 3 { self.entered.notify_one(); self.release.notified().await; }
                OfferResult::Accepted
            }
        }
        for mode in [1, 2, 3] {
            let cancel = Cancellation::new(); let budget = wire::budget(&cancel);
            let selected = Arc::new(AtomicU8::new(0)); let entered = Arc::new(Notify::new()); let release = Arc::new(Notify::new());
            let mut sink = SelectiveSink { mode: selected.clone(), entered: entered.clone(), release: release.clone() };
            let mut delivery = Delivery::with_budget(&cancel, &budget, &mut sink);
            delivery.publish(Value::Text(text("accepted", &budget, Stage::Transform).unwrap()), limits()).await.unwrap();
            selected.store(mode, Ordering::Release);
            let result;
            {
                let pending = delivery.publish(Value::Text(text("pending", &budget, Stage::Transform).unwrap()), limits()); tokio::pin!(pending);
                if mode == 1 { result = pending.await; }
                else {
                    tokio::select! { value = &mut pending => panic!("delivery unexpectedly settled: {value:?}"), _ = entered.notified() => () }
                    // Both branches are ready before polling again. Cancellation
                    // wins; an offered receipt remains uncertain, never replayed.
                    cancel.cancel(); release.notify_one();
                    result = pending.await;
                }
            }
            assert!(result.is_err());
            if mode == 1 { assert!(matches!(result, Err(Failure::Consumer { stage: Stage::Credit }))); }
            else { assert!(matches!(result, Err(Failure::Cancelled))); }
            assert_eq!(delivery.last.as_ref().unwrap().sequence, 1);
            assert_eq!(string(&delivery.last.as_ref().unwrap().value), Some("accepted"));
            assert_eq!(delivery.in_flight.as_ref().map(|value| value.sequence), if mode == 3 { Some(2) } else { None });
        }
    }
    #[test]
    fn public_value_units_count_nodes_keys_and_isolated_utf16_without_coercion() {
        let cancel = Cancellation::new(); let budget = wire::budget(&cancel);
        for (input, exact) in [(r#"[1,{"k":"\ud800"}]"#, 7), (r#"{"\ud800":[false]}"#, 5), (r#""\ud800""#, 2), ("[1,null]", 3)] {
            let value = parse(input, &budget);
            assert_eq!(output_value_units(&value, exact, &budget).unwrap(), exact);
            assert!(matches!(output_value_units(&value, exact - 1, &budget), Err(Failure::Limit("output-value-units"))));
            if let Value::Text(value) = &value { assert!(value.units().eq([0xd800])); assert!(value.as_unicode().is_none()); }
        }
    }
    #[tokio::test]
    async fn publication_units_apply_to_arrays_and_text_without_becoming_a_cumulative_counter() {
        let cancel = Cancellation::new(); let budget = wire::budget(&cancel);
        let mut sink = Sink { gate: Gate::Accept, entered: Arc::new(Notify::new()), accepted: Arc::new(AtomicBool::new(false)) };
        let mut delivery = Delivery::with_budget(&cancel, &budget, &mut sink);
        let mut tiny = limits(); tiny.max_output_bytes = 1; tiny.max_output_value_units = 2;
        for number in ["[1]", "[2]"] { delivery.publish(parse(number, &budget), tiny).await.unwrap(); }
        assert_eq!(delivery.last.as_ref().unwrap().sequence, 2);
        assert!(delivery.last.as_ref().unwrap().value.array().is_some());
        assert!(matches!(delivery.publish(parse("[1,null]", &budget), tiny).await, Err(Failure::Limit("output-value-units"))));
        assert_eq!(delivery.last.as_ref().unwrap().sequence, 2); assert!(delivery.in_flight.is_none());
        tiny.max_output_value_units = 3;
        delivery.publish(parse("[1,null]", &budget), tiny).await.unwrap();
        assert_eq!(delivery.last.as_ref().unwrap().value.array().unwrap().len(), 2);
        assert_eq!(delivery.last.as_ref().unwrap().sequence, 3);
        tiny.max_output_bytes = 3; tiny.max_output_value_units = 2;
        delivery.publish(parse(r#""\ud800""#, &budget), tiny).await.unwrap();
        assert!(matches!(&delivery.last.as_ref().unwrap().value, Value::Text(value) if value.units().eq([0xd800])));
        tiny.max_output_bytes = 2;
        assert!(matches!(delivery.publish(parse(r#""\ud800""#, &budget), tiny).await, Err(Failure::Limit("formatted-output-bytes"))));
        assert_eq!(delivery.last.as_ref().unwrap().sequence, 4);
    }

    #[test]
    fn endpoint_normalizes_sdk_hosts_and_rejects_unfetchable_urls_before_any_request() {
        let cancel = Cancellation::new(); let budget = wire::budget(&cancel);
        for (host, expected) in [
            ("", "http://127.0.0.1:11434/api/chat"),
            (":8080", "http://127.0.0.1:8080/api/chat"),
            ("example.test", "http://example.test:11434/api/chat"),
            ("example.test/base/", "http://example.test:11434/base/api/chat"),
            ("https://example.test", "https://example.test/api/chat"),
            ("http://example.test:8080/base//?query=1#fragment", "http://example.test:8080/base//api/chat"),
            // The SDK formats credentials only from a username, so a lone password is dropped.
            ("http://:secret@example.test", "http://example.test/api/chat"),
        ] {
            assert_eq!(endpoint(host, limits(), &budget).unwrap().0.as_str(), expected, "{host:?}");
        }
        assert!(matches!(endpoint("http://user:secret@example.test", limits(), &budget), Err(Failure::Userinfo)));
        assert!(matches!(endpoint("http://user@example.test", limits(), &budget), Err(Failure::Userinfo)));
        assert!(matches!(endpoint("ftp://example.test", limits(), &budget), Err(Failure::InvalidHost)));
        let mut exact = limits(); exact.max_url_bytes = "http://example.test:11434/api/chat".len();
        assert!(endpoint("example.test", exact, &budget).is_ok());
        exact.max_url_bytes -= 1;
        assert!(matches!(endpoint("example.test", exact, &budget), Err(Failure::Limit("url-bytes"))));
    }

    #[test]
    fn response_metadata_maps_reason_bytes_by_protocol_and_bounds_headers() {
        let cancel = Cancellation::new(); let budget = wire::budget(&cancel);
        let response = |version: Version, reason: Option<&[u8]>, content_type: &str| {
            let mut response = hyper::Response::builder().status(500).version(version).header(CONTENT_TYPE, content_type).body(Vec::<u8>::new()).unwrap();
            if let Some(reason) = reason { response.extensions_mut().insert(hyper::ext::ReasonPhrase::try_from(reason).unwrap()); }
            Response::from(response)
        };
        let units = |metadata: ResponseMetadata| metadata.reason.units().collect::<Vec<_>>();
        // HTTP/1 reason bytes become one code unit each; an empty phrase stays empty.
        let latin1 = response_metadata(&response(Version::HTTP_11, Some(b"Caf\xe9"), "application/json"), limits(), &budget).unwrap();
        assert!(latin1.json); assert_eq!(latin1.status, 500);
        assert_eq!(units(latin1), [0x43, 0x61, 0x66, 0xe9]);
        assert!(units(response_metadata(&response(Version::HTTP_11, Some(b""), "text/plain"), limits(), &budget).unwrap()).is_empty());
        let canonical = response_metadata(&response(Version::HTTP_11, None, "Application/JSON"), limits(), &budget).unwrap();
        assert!(!canonical.json);
        assert_eq!(canonical.reason.as_unicode(), Some("Internal Server Error"));
        // HTTP/2 and HTTP/3 carry no reason phrase, so none is synthesized or kept.
        for version in [Version::HTTP_2, Version::HTTP_3] {
            assert!(units(response_metadata(&response(version, Some(b"Synthetic status"), "application/json"), limits(), &budget).unwrap()).is_empty());
            assert!(units(response_metadata(&response(version, None, "application/json"), limits(), &budget).unwrap()).is_empty());
        }
        let headers = "content-type".len() + "application/json".len();
        let mut exact = limits(); exact.decode.max_header_bytes = headers;
        assert!(response_metadata(&response(Version::HTTP_11, None, "application/json"), exact, &budget).is_ok());
        exact.decode.max_header_bytes -= 1;
        assert!(matches!(response_metadata(&response(Version::HTTP_11, None, "application/json"), exact, &budget), Err(Failure::Limit("response-header-bytes"))));
    }

    #[tokio::test]
    async fn buffered_text_removes_bom_replaces_invalid_bytes_and_bounds_decoded_bytes() {
        // The UTF-8 BOM and an invalid byte straddle chunks; the cap counts decoded UTF-8 bytes.
        for (maximum, accepted) in ["ok\u{fffd}".len(), "ok\u{fffd}".len() - 1].into_iter().zip([true, false]) {
            let cancel = Cancellation::new(); let budget = wire::budget(&cancel);
            let actions = vec![wire::Action::Data(vec![0xef, 0xbb]), wire::Action::Data(vec![0xbf, b'o', b'k', 0xff])];
            let (body, closed, _) = wire::pipeline(actions, "", wire::limits(), &budget);
            let result = read_text(body, maximum, &cancel, &budget).await;
            assert!(closed.load(Ordering::Acquire));
            if accepted { assert_eq!(result.unwrap().as_unicode(), Some("ok\u{fffd}")); }
            else { assert!(matches!(result, Err(Failure::Limit("buffered-body-bytes"))), "{result:?}"); }
        }
    }

    #[tokio::test]
    async fn http_failure_follows_check_ok_and_propagates_only_resource_and_cancel_failures() {
        use wire::Action::{Data, Error as ReadError};
        const FALLBACK: &str = "Error 500: Synthetic status";
        // (body, coding, JSON content type, message, error is the fallback text, caught body failure)
        let cases: [(Vec<wire::Action>, &str, bool, &str, bool, Option<&str>); 11] = [
            (vec![Data(br#"{"error":"value"}"#.to_vec())], "", true, "value", false, None),
            (vec![Data(br#"{"error":42}"#.to_vec())], "", true, "42", false, None),
            (vec![Data(br#"{"error":false}"#.to_vec())], "", true, FALLBACK, true, None),
            (vec![], "", true, FALLBACK, true, Some("json")),
            (vec![Data(b"invalid".to_vec())], "", true, FALLBACK, true, Some("json")),
            (vec![Data(b"null".to_vec())], "", true, FALLBACK, true, Some("property")),
            (vec![Data(br#"{"error":"plain"}"#.to_vec())], "", false, r#"{"error":"plain"}"#, false, None),
            (vec![], "", false, FALLBACK, true, None),
            (vec![Data(vec![0xef, 0xbb, 0xbf, b'p', b'l', b'a', b'i', b'n', 0xff])], "", false, "plain\u{fffd}", false, None),
            (vec![Data(b"{".to_vec()), ReadError], "", true, FALLBACK, true, Some("reader")),
            (vec![Data(vec![0xff; 32])], "gzip", true, FALLBACK, true, Some("codec")),
        ];
        for (index, (actions, coding, json, message, fallback, caught)) in cases.into_iter().enumerate() {
            let cancel = Cancellation::new(); let budget = wire::budget(&cancel);
            let metadata = ResponseMetadata { status: 500, reason: text("Synthetic status", &budget, Stage::Headers).unwrap(), json };
            let (body, closed, _) = wire::pipeline(actions, coding, wire::limits(), &budget);
            let failure = http_failure(body, metadata, limits(), &cancel, &budget).await.unwrap();
            assert!(closed.load(Ordering::Acquire), "case {index}");
            let Failure::Http { status_code, error, message: actual, body_failure } = failure else { panic!("case {index}: {failure:?}") };
            assert_eq!(status_code, 500, "case {index}");
            assert_eq!(actual.as_unicode(), Some(message), "case {index}");
            if fallback { assert_eq!(string(&error), Some(FALLBACK), "case {index}"); }
            let caught_name = body_failure.map(|value| match value {
                BodyFailure::Reader => "reader", BodyFailure::Codec => "codec", BodyFailure::Json => "json", BodyFailure::Property => "property" });
            assert_eq!(caught_name, caught, "case {index}");
        }
        // The SDK keeps a non-string error value as thrown; only the message is coerced.
        let cancel = Cancellation::new(); let budget = wire::budget(&cancel);
        let metadata = ResponseMetadata { status: 500, reason: text("", &budget, Stage::Headers).unwrap(), json: true };
        let (body, _, _) = wire::pipeline(vec![Data(br#"{"error":42}"#.to_vec())], "", wire::limits(), &budget);
        assert!(matches!(http_failure(body, metadata, limits(), &cancel, &budget).await, Ok(Failure::Http { error: Value::Number(value), .. }) if value == 42.0));
        // A resource limit or cancellation is never converted into the ResponseError fallback.
        let mut tiny = limits(); tiny.max_buffered_bytes = 4;
        let metadata = ResponseMetadata { status: 500, reason: text("", &budget, Stage::Headers).unwrap(), json: false };
        let (body, _, _) = wire::pipeline(vec![Data(b"too long".to_vec())], "", wire::limits(), &budget);
        assert!(matches!(http_failure(body, metadata, tiny, &cancel, &budget).await, Err(Failure::Limit("buffered-body-bytes"))));
        let entered = Arc::new(Notify::new());
        let metadata = ResponseMetadata { status: 500, reason: text("", &budget, Stage::Headers).unwrap(), json: true };
        let (body, closed, _) = wire::pipeline(vec![Data(b"{".to_vec()), wire::Action::Hold(entered.clone())], "", wire::limits(), &budget);
        let pending = http_failure(body, metadata, limits(), &cancel, &budget); tokio::pin!(pending);
        tokio::select! { result = &mut pending => panic!("held error body settled early: {result:?}"), _ = entered.notified() => () }
        cancel.cancel();
        assert!(matches!(pending.await, Err(Failure::Cancelled)));
        assert!(closed.load(Ordering::Acquire));
    }
}
