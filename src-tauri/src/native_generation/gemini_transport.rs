use super::{
    gemini_images::{Encoder, ImageBody, ImageData, Writer},
    host_port::{HostAnswer, HostCall, HostPort},
    inputs::PreparationSnapshot,
    ollama_decode::DecodeError,
    ollama_transport::{self as transport, Delivery, Failure, Outcome, OutputSink, Stage, TransportContext, TransportLimits},
    operation::Owner,
    owner::{OwnerStore, ReceiveWait},
    preparation_effects::saved_text,
    provider_http::{self as http, DiagnosticSecrets, OpenResponse},
    tool_driver::{self, FollowUpSend, ToolLoopSettings, ToolSession},
    tool_records::ToolRecords,
    tools::Pending,
};
use crate::native_media::InlayEncodeOptions;
use risunest_ir::{
    chat::{copy_value, PromptMessage}, provider::{FailureCategory, HttpRequestSpec, ProviderCall, ToolSpec}, Budget, Charge, OwnedVec,
    Text, Value,
};
use risunest_providers::{
    common::{attempts::AttemptRule, built::BuiltRequest, reformat::reformat, tool_loop::{Outcome as LoopOutcome, Reply, Step, ToolLoop}},
    google::{
        project::Projected,
        request::build_request,
        response::{read_buffered_events, read_buffered_reporting, read_stream_start_text, Buffered, BufferedEvent, Meta, ReplyContext},
        stream::StreamSession,
        tool_loop::{GoogleLoopOptions, GoogleToolLoop},
        BuildError,
    },
};
use std::sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex, PoisonError};

#[path = "gemini_vertex.rs"]
mod vertex;

/// The images of a reply that the page stores when it has the reply, which names each as `key`.
pub(super) type ReplyImages = Mutex<Vec<ReplyImage>>;

#[derive(serde::Serialize)]
pub(crate) struct ReplyImage { key: String, data: String }

impl std::fmt::Debug for ReplyImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.debug_struct("ReplyImage").finish_non_exhaustive() }
}

/// What stores the images of a reply: the claimed send itself, or the page for any other request. The page gets them
/// through the port of the request, or with the reply of a request that has none.
enum Images { Send(Arc<Writer>), Page { port: Arc<HostPort>, stored: AtomicBool }, Reply(Arc<ReplyImages>) }

impl Images {
    async fn publish(&self, id: String, data: ImageData, context: &TransportContext) -> Result<(), Failure> {
        let (port, stored) = match self {
            Self::Send(writer) => return writer.publish(id, data, context).await,
            Self::Page { port, stored } => (port, stored),
            Self::Reply(images) => {
                let data = saved_text(&data.into_text(&context.budget)?);
                images.lock().unwrap_or_else(PoisonError::into_inner).push(ReplyImage { key: id, data });
                return Ok(());
            }
        };
        let key = Text::from_str(&id, &context.budget).map_err(|error| transport::at(Stage::BufferedJson, error))?;
        let data = data.into_text(&context.budget)?;
        let message = match port.call(HostCall::StoreInlay { key, data }, &context.cancel, &context.budget).await {
            HostAnswer::Unchanged => {
                stored.store(true, Ordering::Release);
                return Ok(());
            }
            HostAnswer::Cancelled => return Err(Failure::Cancelled),
            HostAnswer::Failed { message } => message.units().collect(),
            _ => "The generated image could not be stored".encode_utf16().collect(),
        };
        Err(http::diagnostic("decode", Stage::BufferedJson, Some("image-storage"), None, Some(message)))
    }

    fn stored(&self) -> bool {
        match self {
            Self::Send(writer) => !writer.ids.lock().unwrap_or_else(PoisonError::into_inner).is_empty(),
            Self::Page { stored, .. } => stored.load(Ordering::Acquire),
            Self::Reply(images) => !images.lock().unwrap_or_else(PoisonError::into_inner).is_empty(),
        }
    }
}

pub(super) struct GeminiConfig {
    projected: Projected,
    streaming: bool,
    encoding: Option<(Encoder, InlayEncodeOptions)>,
    images: Option<Images>,
    tool_records: ToolRecords,
    tool_loop: ToolLoopSettings,
    // The tools offered with the request; a stored record of a tool not offered is left out of the replay.
    offered: Vec<ToolSpec>,
    schema: Option<Value>,
    extract_json: Option<Text>,
    // RESOURCE_EXHAUSTED retries the identical request after the owner obtains a new dispatch claim.
    retry_request: Option<(Retry, Charge, Option<Box<BuiltRequest>>, ReplySecrets)>,
    mode: &'static str,
    #[cfg(test)]
    origin: Option<String>,
    #[cfg(test)]
    test_time_ms: Option<i64>,
}

// TS stringifies the same body again for the retry, so a send with interceptors keeps the body from before them.
enum Retry { Prepared(reqwest::Request), Built(HttpRequestSpec, Charge) }

#[derive(Clone)]
struct ReplySecrets {
    diagnostics: Arc<DiagnosticSecrets>,
    replies: Arc<DiagnosticSecrets>,
}

impl GeminiConfig {
    pub(super) fn new(projected: Projected, streaming: bool) -> Self {
        let streaming = streaming && !projected.media_output();
        Self { projected, streaming, encoding: None, images: None, tool_records: ToolRecords::default(),
            tool_loop: ToolLoopSettings::default(), offered: Vec::new(),
            schema: None, extract_json: None, retry_request: None, mode: "model",
            #[cfg(test)] origin: None, #[cfg(test)] test_time_ms: None }
    }

    pub(super) fn capture_images(&mut self, snapshot: &PreparationSnapshot, encoder: Option<&Encoder>) {
        // A model can answer with an image that no setting announces. The page shows no image of a stream.
        if !self.streaming {
            let low_spec = snapshot.host.as_ref().is_some_and(|host| host.low_spec);
            self.encoding = encoder.map(|encoder| (encoder.clone(), InlayEncodeOptions::for_generation(&snapshot.root, low_spec)));
        }
    }

    pub(super) fn bind_images(&mut self, access: &Arc<dyn OwnerStore>, receive: &Arc<ReceiveWait>, owner: &Owner, lifecycle: &str,
        dispatch: &Arc<Mutex<Option<String>>>, port: Option<&Arc<HostPort>>) -> Option<Arc<Writer>> {
        let (encode, options) = self.encoding.take()?;
        let writer = Arc::new(Writer { encode, options, access: access.clone(), receive: receive.clone(), owner: owner.clone(),
            lifecycle: lifecycle.into(), dispatch: dispatch.clone(), port: port.cloned(), ids: Mutex::default() });
        self.images = Some(Images::Send(writer.clone()));
        Some(writer)
    }

    pub(super) fn answers_with_images(&self) -> bool { self.projected.image_output() }

    /// The page stores the images of the next reply: through `port`, or from `reply` without one.
    pub(super) fn store_images(&mut self, port: Option<&Arc<HostPort>>, reply: Option<&Arc<ReplyImages>>) {
        self.images = match (port, reply) {
            _ if self.streaming => None,
            (Some(port), _) => Some(Images::Page { port: port.clone(), stored: AtomicBool::new(false) }),
            (None, Some(images)) => {
                images.lock().unwrap_or_else(PoisonError::into_inner).clear();
                Some(Images::Reply(images.clone()))
            }
            (None, None) => None,
        };
    }

    pub(super) fn set_schema(&mut self, schema: Option<Value>, extract: Option<Text>) {
        self.schema = schema;
        self.extract_json = extract;
    }

    pub(super) fn with_mode(mut self, mode: &'static str) -> Self { self.mode = mode; self }

    // A configuration that serves several requests starts each without the previous request's repeat.
    pub(super) fn clear_retry_request(&mut self) { self.retry_request = None; }

    pub(super) fn with_tool_records(mut self, records: ToolRecords) -> Self {
        self.tool_records = records;
        self
    }

    pub(super) fn with_tool_loop(mut self, settings: ToolLoopSettings) -> Self {
        self.tool_loop = settings;
        self
    }

    pub(super) fn offer(&mut self, tools: Vec<ToolSpec>) { self.offered = tools; }

    pub(super) fn take_offered(&mut self) -> Vec<ToolSpec> { std::mem::take(&mut self.offered) }

    fn loop_options(&self, context: ReplyContext, budget: &Budget) -> Result<GoogleLoopOptions, risunest_ir::Error> {
        let mut tool_names = Vec::with_capacity(self.offered.len());
        for tool in &self.offered {
            if let Value::Text(name) = &tool.name { tool_names.push(name.copy(budget)?); }
        }
        Ok(GoogleLoopOptions {
            tool_names, remember_tool_usage: self.tool_loop.remember_tool_usage, simplified_tool_use: self.tool_loop.simplified_tool_use,
            request_retries: self.tool_loop.request_retries, stream_thoughts: self.projected.settings.stream_gemini_thoughts,
            context,
        })
    }

    pub(super) fn attempt_rule(&self) -> AttemptRule { self.projected.attempts }
    pub(super) fn is_streaming(&self) -> bool { self.streaming }
    pub(super) fn is_vertex(&self) -> bool { self.projected.is_vertex() }
    // A custom Vertex model sends its own key instead of a token minted for the stored account.
    fn mints_bearer(&self) -> bool { self.projected.vertex.is_some() }
    fn source(&self) -> &'static str {
        if self.mints_bearer() { http::VERTEX_SOURCE }
        else if self.answers_with_images() { http::GEMINI_IMAGE_SOURCE }
        else { "native-generation-gemini" }
    }
    pub(super) fn has_retry_request(&self) -> bool { self.retry_request.is_some() }
    pub(super) fn model_label(&self) -> String {
        let label = &self.projected.label;
        label.as_unicode().map(str::to_owned).unwrap_or_else(|| String::from_utf16_lossy(&label.units().collect::<Vec<_>>()))
    }

    #[cfg(test)]
    pub(super) fn set_test_origin(&mut self, origin: &str) {
        let url = reqwest::Url::parse(origin).unwrap();
        assert_eq!(url.scheme(), "http");
        assert_eq!(url.host_str(), Some("127.0.0.1"));
        self.origin = Some(url.origin().ascii_serialization());
    }

    #[cfg(test)]
    fn test_target(&self, mut spec: HttpRequestSpec) -> HttpRequestSpec {
        let Some(origin) = &self.origin else {
            assert!(!self.mints_bearer(), "Vertex tests must own the HTTP fixture");
            return spec;
        };
        let sent = reqwest::Url::parse(&spec.url).expect("request URL");
        if self.mints_bearer() || sent.host_str() == Some("generativelanguage.googleapis.com") {
            spec.headers.push(("Host".to_owned(), sent.host_str().expect("Google host").to_owned()));
        }
        let path = spec.url.strip_prefix(&sent.origin().ascii_serialization()).expect("request origin");
        spec.url = format!("{origin}{path}");
        spec
    }

    // Previews and auxiliary validation do not mint or expose a bearer token.
    pub(super) fn build(&self, messages: Vec<PromptMessage>, budget: &Budget) -> Result<BuiltRequest, BuildError> {
        let placeholder = self.mints_bearer().then(|| Text::from_str("[redacted]", budget)).transpose()?;
        self.build_with_bearer(messages, placeholder.as_ref(), budget)
    }

    fn build_with_bearer(&self, messages: Vec<PromptMessage>, bearer: Option<&Text>, budget: &Budget) -> Result<BuiltRequest, BuildError> {
        let projected = &self.projected;
        let messages = reformat(messages, &projected.descriptor.flags, &projected.system_replacement(), budget)?;
        let tools = tool_driver::copy_tools(&self.offered, budget)?;
        let call = ProviderCall {
            model: projected.model_copy(budget)?, messages, sampling: Vec::new(), bias: Vec::new(), tools,
            schema: self.schema.as_ref().map(|schema| copy_value(schema, 0, budget)).transpose()?,
            stream: self.streaming, mode: Text::from_str(self.mode, budget)?,
        };
        let records = &self.tool_records;
        let mut inputs = projected.inputs();
        if bearer.is_some() { inputs.bearer = bearer; }
        build_request(&call, &inputs, &mut |marker| records.decode(marker, budget), budget)
    }

    fn diagnostic_headers(&self) -> impl Iterator<Item = &str> {
        self.projected.settings.additional_params.iter().filter_map(|(name, value)| {
            let name = name.as_unicode()?.strip_prefix("header::")?;
            let value = value.as_unicode()?;
            (value != "{{none}}" && !http::header_value(value).is_empty()).then_some((name, value))
        }).flat_map(|(name, value)| http::header_secrets(name, value))
            .filter(|part| part.encode_utf16().take(8).count() == 8)
    }

    fn request_error(&self, error: BuildError, key: Option<&str>, budget: &Budget) -> Failure {
        let values = DiagnosticSecrets::credential_versions(key).chain(self.diagnostic_headers());
        match DiagnosticSecrets::credentials(values, budget) {
            Ok(secrets) => provider_error(error, Stage::Request, None, &secrets, budget),
            Err(error) => error,
        }
    }

    fn build_for_send(&self, messages: Vec<PromptMessage>, bearer: Option<&Text>, budget: &Budget)
        -> Result<(BuiltRequest, ReplySecrets), Failure> {
        let key = self.projected.wire_key().as_unicode();
        let request = self.build_with_bearer(messages, bearer, budget)
            .map_err(|error| self.request_error(error, bearer.map_or(key, Text::as_unicode), budget))?;
        // Studio puts its key in the URL. Vertex sends a minted bearer, and proxies can add auth headers.
        let values = || DiagnosticSecrets::credential_versions(key).chain(request.spec.headers.iter()
            .filter(|(name, _)| http::auth_header(name))
            .flat_map(|(name, value)| http::header_secrets(name, value)));
        let diagnostics = Arc::new(DiagnosticSecrets::credentials(values().chain(self.diagnostic_headers()), budget)?);
        // A successful reply may contain ordinary header values or credentials removed before dispatch.
        let replies = if !self.mints_bearer() { Arc::new(DiagnosticSecrets::new(values(), budget)?) }
            else if self.projected.settings.additional_params.is_empty() { Arc::clone(&diagnostics) }
            else { Arc::new(DiagnosticSecrets::credentials(values(), budget)?) };
        Ok((request, ReplySecrets { diagnostics, replies }))
    }

    // The `previewBody` result: the request `build` makes for these messages, as TS shows it instead of sending.
    pub(super) fn preview(&self, messages: Vec<PromptMessage>, budget: &Budget) -> Result<Text, Failure> {
        self.build(messages, budget).and_then(|built| built.preview(budget))
            .map_err(|error| self.request_error(error, self.projected.wire_key().as_unicode(), budget))
    }
}

fn provider_error(error: BuildError, stage: Stage, status: Option<u16>, secrets: &DiagnosticSecrets, budget: &Budget) -> Failure {
    match error {
        BuildError::Budget(error) => transport::at(stage, error),
        BuildError::Unsupported(detail) => http::diagnostic("unsupported", stage, Some(detail), status, None),
        BuildError::Thrown(text) | BuildError::Fail(text) => match secrets.shown(&text, budget) {
            Ok(message) => http::diagnostic("decode", stage, None, status, Some(message)),
            Err(error) => error,
        },
    }
}

/// TS calls the interceptors with `meta_gemini` for each reply item whose `usageMetadata` is truthy.
async fn observe_meta(meta: Vec<Meta>, context: &TransportContext, secrets: &DiagnosticSecrets) -> Result<(), Failure> {
    if context.interceptors.is_none() { return Ok(()); }
    let budget = &context.budget;
    let at = |error| transport::at(Stage::BufferedJson, error);
    for item in meta {
        let mut value = Value::Object(OwnedVec::new(budget).map_err(at)?);
        for (name, field) in [("usageMetadata", item.usage_metadata), ("modelStatus", item.model_status), ("promptFeedback", item.prompt_feedback)] {
            // An undefined property does not cross the plugin JSON boundary.
            if !matches!(field, Value::Undefined) {
                let field = transport::redact_output(field, secrets, budget)?;
                value.define(Text::from_str(name, budget).map_err(at)?, field, budget).map_err(at)?;
            }
        }
        http::observe("meta_gemini", value, Stage::BufferedJson, context).await?;
    }
    Ok(())
}

fn image_id() -> String { uuid::Uuid::new_v4().to_string() }

async fn publish_events(events: Vec<BufferedEvent>, body: &mut ImageBody, images: &Images, context: &TransportContext,
    secrets: &DiagnosticSecrets) -> Result<(), Failure> {
    for event in events {
        if context.cancel.is_cancelled() { return Err(Failure::Cancelled); }
        match event {
            BufferedEvent::Image { id, data } => images.publish(id, body.take(data)?, context).await?,
            BufferedEvent::Meta(meta) => observe_meta(vec![meta], context, secrets).await?,
        }
    }
    Ok(())
}

fn redact_stream_meta(mut value: Value, secrets: &DiagnosticSecrets, budget: &Budget) -> Result<Value, Failure> {
    let at = |error| transport::at(Stage::StreamJson, error);
    let Value::Object(fields) = &mut value else { return transport::redact_output(value, secrets, budget); };
    for (name, field) in fields.as_mut_slice() {
        // These fields are JSON strings. Scrub the decoded values to keep the embedded JSON valid.
        if name.equals_ascii(b"__usageMetadata") || name.equals_ascii(b"__modelStatus") {
            let Value::Text(text) = field else { return Err(Failure::Type { stage: Stage::StreamJson, operation: "metadata" }); };
            let data = risunest_ir::json::parse_json_text(text, budget).map_err(at)?;
            let data = transport::redact_output(data, secrets, budget)?;
            *text = risunest_ir::json::stringify(&data, budget).map_err(at)?.expect("parsed JSON has a value");
        } else {
            *field = transport::redact_output(std::mem::replace(field, Value::Undefined), secrets, budget)?;
        }
    }
    Ok(value)
}

enum GeminiStream<'a> {
    Plain(StreamSession),
    Tools(Box<GoogleToolLoop>, &'a mut ToolSession),
}

impl GeminiStream<'_> {
    /// Reads a part of the body, or its end without one: whether there is a new snapshot.
    fn read(&mut self, part: Option<&[u8]>, status: u16, sender: &GeminiFollowUp<'_>, budget: &Budget) -> Result<bool, Failure> {
        let units = sender.limits.max_output_value_units;
        match self {
            Self::Plain(reader) => match part { Some(part) => reader.push(part, units, budget), None => reader.end(units, budget) }
                .map_err(|error| provider_error(error, Stage::StreamJson, Some(status), &sender.secrets.diagnostics, budget)),
            Self::Tools(machine, tools) => match part { Some(part) => machine.push_stream(part, units, budget), None => machine.end_stream(units, budget) }
                .map_err(|error| sender.machine_failure(error, tools.tools_ran())),
        }
    }

    fn snapshot(&self, budget: &Budget) -> Result<Text, Failure> {
        match self {
            Self::Plain(reader) => reader.snapshot(budget),
            Self::Tools(machine, _) => machine.stream_snapshot(budget),
        }.map_err(|error| transport::at(Stage::StreamJson, error))
    }
}

async fn publish(shown: Text, terminal: bool, secrets: &DiagnosticSecrets, delivery: &mut Delivery<'_>,
    limits: TransportLimits, budget: &Budget) -> Result<(), Failure> {
    if terminal && !delivery.has_stream_update() {
        return delivery.publish_snapshot(Value::Undefined, limits, false, true).await;
    }
    delivery.publish_snapshot(Value::Text(secrets.output(shown, budget)?), limits, false, terminal).await
}

async fn read_round(opened: OpenResponse, session: &mut GeminiStream<'_>, sender: &GeminiFollowUp<'_>,
    context: &TransportContext, delivery: &mut Delivery<'_>, mut pending: bool) -> Result<(Text, bool), Failure> {
    let status = opened.status;
    let budget = &context.budget;
    let limits = sender.limits;
    let secrets = &sender.secrets.replies;
    let mut body = opened.into_body(limits.streamed(), context)?;
    loop {
        transport::next_read(budget)?;
        let part = {
            let pull = body.pull(&context.cancel);
            tokio::pin!(pull);
            loop {
                let Some(ready) = pending.then(|| delivery.stream_ready()).flatten() else { break pull.await };
                tokio::select! { biased;
                    _ = ready => {
                        if delivery.stream_stopping() { break Err(DecodeError::Cancelled); }
                        publish(session.snapshot(budget)?, false, secrets, delivery, limits, budget).await?;
                        pending = delivery.stream_kept()?;
                    }
                    part = &mut pull => break part,
                }
            }
        };
        let mut ended = false;
        let pushed = match part {
            Ok(Some(part)) => session.read(Some(part.bytes()), status, sender, budget),
            Ok(None) => {
                ended = true;
                session.read(None, status, sender, budget)
            }
            Err(error) => Err(http::read_failure(error.into(), status)),
        };
        match pushed {
            Ok(updated) if ended => {
                if updated { delivery.stream_updated(); }
                return Ok((session.snapshot(budget)?, pending || updated));
            }
            Ok(true) => {
                delivery.stream_updated();
                if delivery.stream_ready_at().is_some() { pending = true; }
                else { publish(session.snapshot(budget)?, false, secrets, delivery, limits, budget).await?; }
            }
            Ok(false) => {}
            Err(error) => {
                drop(body);
                if pending && !context.cancel.is_cancelled() {
                    publish(session.snapshot(budget)?, false, secrets, delivery, limits, budget).await?;
                }
                return Err(error);
            }
        }
    }
}

async fn stream(mut opened: OpenResponse, request: Option<Box<BuiltRequest>>, tools: Option<&mut ToolSession>,
    reply: ReplyContext, mut sender: GeminiFollowUp<'_>, context: &TransportContext, delivery: &mut Delivery<'_>) -> Result<(), Failure> {
    let status = opened.status;
    let budget = &context.budget;
    let limits = sender.limits;
    let ReplySecrets { replies: secrets, .. } = sender.secrets;
    let mut session = if let Some(tools) = tools {
        let invalid = || Failure::Type { stage: Stage::Headers, operation: "tool-loop-open" };
        let mut machine = Box::new(sender.machine(*request.ok_or_else(invalid)?, reply)?);
        let failed = |error| sender.machine_failure(error, tools.tools_ran());
        // The owner's initial claim already opened this stream.
        if !matches!(machine.start().map_err(failed)?, Step::Send)
            || !matches!(machine.resume(Reply::Opened { status, content_type: None }, budget).map_err(failed)?, Step::Read) {
            return Err(invalid());
        }
        GeminiStream::Tools(machine, tools)
    } else {
        GeminiStream::Plain(StreamSession::new(sender.config.projected.settings.stream_gemini_thoughts, false).with_extract(reply.extract))
    };
    let mut pending = false;
    loop {
        let (shown, flush) = read_round(opened, &mut session, &sender, context, delivery, pending).await?;
        // Ended may append calls to the prefix. Keep the old text until the next 200.
        if let GeminiStream::Tools(machine, tools) = &mut session {
            let step = machine.resume(Reply::Ended, budget);
            if !matches!(step, Ok(Step::Done(LoopOutcome::Closed))) {
                if flush && !context.cancel.is_cancelled() {
                    let copy = shown.copy(budget).map_err(|error| transport::at(Stage::StreamJson, error))?;
                    publish(copy, false, secrets, delivery, limits, budget).await?;
                }
                let step = step.map_err(|error| sender.machine_failure(error, tools.tools_ran()))?;
                let Some((next, prefix)) = sender.next_stream(machine, tools, step, context).await? else {
                    return publish(shown, true, secrets, delivery, limits, budget).await;
                };
                opened = next;
                delivery.stream_updated();
                pending = delivery.stream_ready_at().is_some();
                if !pending { publish(prefix, false, secrets, delivery, limits, budget).await?; }
                continue;
            }
        }
        if context.interceptors.is_some() {
            let value = match &session {
                GeminiStream::Plain(reader) => reader.last_value(budget),
                GeminiStream::Tools(machine, _) => machine.stream_last_value(budget),
            }.map_err(|error| transport::at(Stage::StreamJson, error))?;
            http::observe("meta_gemini_stream", redact_stream_meta(value, secrets, budget)?, Stage::StreamJson, context).await?;
        }
        return publish(shown, true, secrets, delivery, limits, budget).await;
    }
}

struct GeminiFollowUp<'a> {
    limits: TransportLimits,
    config: &'a GeminiConfig,
    secrets: &'a ReplySecrets,
    budget: &'a Budget,
    status: Option<u16>,
    /// Holds the images of the round that was read last.
    body: ImageBody,
}

impl GeminiFollowUp<'_> {
    fn machine(&self, request: BuiltRequest, reply: ReplyContext) -> Result<GoogleToolLoop, Failure> {
        let at = |error| transport::at(Stage::Request, error);
        let options = self.config.loop_options(reply, self.budget).map_err(at)?;
        let mut machine = GoogleToolLoop::new(request, options, self.config.streaming, self.budget).map_err(at)?;
        if self.config.images.is_some() { machine.set_image_ids(image_id); }
        machine.set_reply_filter(http::tool_reply_filter(&self.secrets.replies));
        Ok(machine)
    }

    async fn exchange(&mut self, machine: &mut GoogleToolLoop, context: &TransportContext) -> Result<OpenResponse, Failure> {
        self.status = None;
        // requestGoogle stringifies the original object again for every exchange, including overload repeats.
        let mut wire = machine.request().spec.clone();
        let label = if self.config.streaming { "gemini_tool" } else { "gemini_base" };
        http::intercept(&mut wire, label, http::BodyForm::Text, context).await?;
        http::fetch_refusal(machine.request().fetch_error)?;
        #[cfg(test)]
        let wire = self.config.test_target(wire);
        let opened = http::exchange_streamed(wire, self.limits, context, self.config.source(), None).await?;
        self.status = Some(opened.status);
        Ok(opened)
    }

    async fn next_stream(&mut self, machine: &mut GoogleToolLoop, tools: &mut ToolSession, mut step: Step, context: &TransportContext)
        -> Result<Option<(OpenResponse, Text)>, Failure> {
        let mut effects = tool_driver::loop_budget(context)?;
        let invalid = || Failure::Type { stage: Stage::StreamJson, operation: "tool-loop" };
        loop {
            if context.cancel.is_cancelled() { return Err(Failure::Cancelled); }
            let status = self.status.ok_or_else(invalid)?;
            match tool_driver::advance(machine, step, tools, context, &mut effects, status).await? {
                Step::Send => (),
                Step::Done(LoopOutcome::Closed) => return Ok(None),
                Step::Done(LoopOutcome::Errored(text)) =>
                    return Err(provider_error(BuildError::Thrown(text), Stage::StreamJson, self.status, &self.secrets.diagnostics, self.budget)),
                _ => return Err(invalid()),
            }
            let opened = self.exchange(machine, context).await?;
            let failed = |error| self.machine_failure(error, tools.tools_ran());
            step = machine.resume(Reply::Opened { status: opened.status, content_type: None }, self.budget).map_err(failed)?;
            match step {
                Step::Show(prefix) => {
                    if !matches!(machine.resume(Reply::Ack, self.budget).map_err(failed)?, Step::Read) { return Err(invalid()); }
                    return Ok(Some((opened, prefix)));
                }
                Step::Send | Step::Alert(_) => (),
                _ => return Err(invalid()),
            }
        }
    }
}

impl FollowUpSend<GoogleToolLoop> for GeminiFollowUp<'_> {
    fn send<'a>(&'a mut self, machine: &'a mut GoogleToolLoop, context: &'a TransportContext) -> Pending<'a, Result<(u16, Text), Failure>> {
        Box::pin(async move {
            let opened = self.exchange(machine, context).await?;
            let status = opened.status;
            let body = read_body(opened, self.config, &mut self.body, self.limits, context).await?;
            Ok((status, body))
        })
    }

    fn observe<'a>(&'a mut self, machine: &'a mut GoogleToolLoop, context: &'a TransportContext) -> Pending<'a, Result<(), Failure>> {
        match &self.config.images {
            Some(images) => Box::pin(publish_events(machine.take_image_events(), &mut self.body, images, context, &self.secrets.replies)),
            None => Box::pin(observe_meta(machine.take_meta(), context, &self.secrets.replies)),
        }
    }

    fn machine_failure(&self, error: BuildError, tools_ran: bool) -> Failure {
        let stage = if self.config.streaming { Stage::StreamJson } else { Stage::BufferedJson };
        match error {
            BuildError::Unsupported(_) => {
                let mut failure = if self.config.streaming { tool_driver::machine_failure(error, tools_ran) }
                    else { tool_driver::buffered_machine_failure(error, tools_ran) };
                if let Failure::Provider { status, .. } = &mut failure { *status = self.status; }
                failure
            }
            _ => provider_error(error, stage, self.status, &self.secrets.diagnostics, self.budget),
        }
    }
}

async fn open(messages: Vec<PromptMessage>, config: &mut GeminiConfig, limits: TransportLimits, context: &TransportContext,
    bearer: Option<&Text>, keep_request: bool)
    -> Result<(OpenResponse, Option<Retry>, Charge, Option<Box<BuiltRequest>>, ReplySecrets), Failure> {
    let budget = &context.budget;
    let anti_server_overloads = !config.is_vertex() && config.projected.settings.anti_server_overloads;
    let (retry, mut original) = match config.retry_request.take() {
        Some((wire, charge, original, secrets)) => (Some((wire, charge, secrets)), original),
        None => (None, None),
    };
    let (wire, charge, retry_wire, secrets) = match retry {
        Some((Retry::Prepared(wire), charge, secrets)) => {
            let retry_wire = anti_server_overloads.then(|| Retry::Prepared(wire.try_clone().expect("reusable Gemini JSON body")));
            (wire, charge, retry_wire, secrets)
        }
        kept => {
            // A kept request already passed `fetch`.
            let (mut spec, fetch_error, secrets) = match kept {
                Some((Retry::Built(spec, _), _, secrets)) => (spec, None, secrets),
                _ => {
                    let (mut built, secrets) = config.build_for_send(messages, bearer, budget)?;
                    let fetch_error = built.fetch_error;
                    let spec = if keep_request {
                        // Follow-ups rebuild the body from the original contents, before interception.
                        let body = std::mem::take(&mut built.spec.body);
                        let spec = HttpRequestSpec { body, ..built.spec.clone() };
                        original = Some(Box::new(built));
                        spec
                    } else { built.spec };
                    (spec, fetch_error, secrets)
                }
            };
            let built = match anti_server_overloads && context.interceptors.is_some() {
                true => Some(Retry::Built(spec.clone(), budget.reserve_owned(spec.body.capacity()).map_err(|error| transport::at(Stage::Request, error))?)),
                false => None,
            };
            let label = if config.streaming { "gemini_base_stream" } else { "gemini_base" };
            http::intercept(&mut spec, label, http::BodyForm::Text, context).await?;
            http::fetch_refusal(fetch_error)?;
            #[cfg(test)]
            let spec = config.test_target(spec);
            let (wire, charge) = http::prepare_request(spec, limits, budget)?;
            let retry_wire = built.or_else(|| anti_server_overloads.then(|| Retry::Prepared(wire.try_clone().expect("reusable Gemini JSON body"))));
            (wire, charge, retry_wire, secrets)
        }
    };
    let opened = http::exchange_prepared(wire, limits, context, config.source(), Some(http::DEFAULT_STREAM_IDLE)).await?;
    Ok((opened, retry_wire, charge, original, secrets))
}

/// The text of a buffered reply. The images that a model sent are in `images`.
async fn read_body(opened: OpenResponse, config: &GeminiConfig, images: &mut ImageBody, limits: TransportLimits, context: &TransportContext)
    -> Result<Text, Failure> {
    *images = ImageBody::default();
    if config.images.is_none() || !(200..300).contains(&opened.status) { return http::read_body_text(opened, limits, context).await; }
    http::read_image_body(opened, images, limits, context).await
}

async fn buffered_round(request: BuiltRequest, first: Option<(u16, Text, ImageBody)>, reply: ReplyContext, config: &GeminiConfig, session: &mut ToolSession,
    limits: TransportLimits, context: &TransportContext, secrets: &ReplySecrets)
    -> Result<(Stage, u16, Buffered), Failure> {
    let budget = &context.budget;
    let (first, status, body) = match first {
        Some((status, text, body)) => (Some((status, text)), Some(status), body),
        None => (None, None, ImageBody::default()),
    };
    let mut sender = GeminiFollowUp { limits, config, secrets, budget, status, body };
    let mut machine = sender.machine(request, reply)?;
    let (status, body) = match first {
        Some(first) => first,
        None => sender.send(&mut machine, context).await?,
    };
    let result = tool_driver::run_buffered(&mut machine, status, &body, session, &mut sender, context).await?;
    let stage = Stage::BufferedJson;
    let reply = match result {
        LoopOutcome::Success(text) => Buffered::Success { text, meta: Vec::new() },
        LoopOutcome::Fail { text, server_error, failure: Some(failure) } =>
            Buffered::Fail { text, server_error: server_error.unwrap_or(false), failure },
        LoopOutcome::Raised(text) => return Err(provider_error(BuildError::Thrown(text), stage, sender.status, &secrets.diagnostics, budget)),
        _ => return Err(Failure::Type { stage, operation: "tool-loop" }),
    };
    Ok((stage, sender.status.unwrap_or(status), reply))
}

async fn execute(messages: Vec<PromptMessage>, config: &mut GeminiConfig, tools: Option<&mut ToolSession>, limits: TransportLimits,
    context: &TransportContext, delivery: &mut Delivery<'_>, overloaded: &mut bool, allow_retry: &mut bool) -> Result<(), Failure> {
    if config.answers_with_images() && config.images.is_none() {
        return Err(http::diagnostic("consumer", Stage::Request, Some("image-writer"), None, None));
    }
    let budget = &context.budget;
    let extract = config.extract_json.as_ref().map(|key| key.copy(budget)).transpose()
        .map_err(|error| transport::at(Stage::Request, error))?;
    let mut reply = ReplyContext { vertex: config.is_vertex(), aborted: false,
        anti_server_overloads: config.projected.settings.anti_server_overloads, save_signatures: false, extract };
    let bearer = match &config.projected.vertex {
        Some(credentials) => Some(config.bearer(credentials, limits, context, allow_retry).await?),
        None => None,
    };
    let secrets;
    let (stage, status, result) = if !config.streaming && tools.as_ref().is_some_and(|session| session.has_selected_entries()) {
        let (request, keys) = config.build_for_send(messages, bearer.as_ref(), budget)?;
        secrets = keys;
        buffered_round(request, None, reply, config, tools.unwrap(), limits, context, &secrets).await?
    } else {
        // A stream can receive a function call even without a selected MCP client.
        let keep_request = tools.is_some() && (config.streaming || config.projected.inputs().custom_url.is_some()
            || !config.projected.settings.additional_params.is_empty() || context.interceptors.is_some());
        let (opened, retry_wire, charge, original, keys) = open(messages, config, limits, context, bearer.as_ref(), keep_request).await?;
        secrets = keys;
        let status = opened.status;
        if config.streaming && status == 200 {
            delivery.stream_opened();
            drop(retry_wire);
            drop(charge);
            let sender = GeminiFollowUp { limits, config, secrets: &secrets, budget, status: Some(status), body: ImageBody::default() };
            return stream(opened, original, tools, reply, sender, context, delivery).await;
        }
        reply.aborted = context.cancel.is_cancelled();
        let mut images = ImageBody::default();
        let body = read_body(opened, config, &mut images, limits, context).await?;
        // A successful image request cannot be repeated. Free the wire body before decoding.
        let repeat = retry_wire.filter(|_| config.images.is_none() || !(200..300).contains(&status)).map(|wire| (wire, charge));
        match (original, tools) {
            // Read eligible replies once. Only rejected requests can require an outer overload retry.
            (Some(request), Some(session)) if !config.streaming && (200..300).contains(&status) => {
                buffered_round(*request, Some((status, body, images)), reply, config, session, limits, context, &secrets).await?
            }
            (original, _) => {
                // A reply that fails after its items are read still reports their usage to the interceptors first.
                let (stage, result) = if config.streaming {
                    (Stage::Body, read_stream_start_text(status, body, &reply, budget))
                } else if let Some(stored) = &config.images {
                    let mut events = Vec::new();
                    let result = read_buffered_events(status, body, &reply, budget, &mut events, &mut image_id);
                    publish_events(events, &mut images, stored, context, &secrets.replies).await?;
                    (Stage::BufferedJson, result)
                } else {
                    let mut read_meta = Vec::new();
                    let result = read_buffered_reporting(status, body, &reply, budget, &mut read_meta);
                    observe_meta(read_meta, context, &secrets.replies).await?;
                    (Stage::BufferedJson, result)
                };
                let result = result.map_err(|error| provider_error(error, stage, Some(status), &secrets.diagnostics, budget))?;
                if matches!(result, Buffered::Retry) {
                    let (wire, charge) = repeat.expect("anti-overload repeat");
                    config.retry_request = Some((wire, charge, original, secrets.clone()));
                }
                (stage, status, result)
            }
        }
    };
    let published = config.images.as_ref().is_some_and(Images::stored);
    match result {
        Buffered::Success { text, meta } => {
            observe_meta(meta, context, &secrets.replies).await?;
            delivery.publish_buffered(Value::Text(secrets.replies.output(text, budget)?), limits).await
        }
        Buffered::Fail { text, server_error, failure } => {
            let message = secrets.diagnostics.shown(&text, budget)?;
            *allow_retry = !published;
            *overloaded = server_error;
            let category = if failure.category == FailureCategory::Http { "http" } else { "decode" };
            Err(http::diagnostic(category, stage, None, Some(status), Some(message)))
        }
        Buffered::Retry if published => Err(http::diagnostic("http", stage, Some("resource-exhausted"), Some(status), None)),
        Buffered::Retry => {
            *allow_retry = true;
            *overloaded = true;
            Err(http::diagnostic("http", stage, Some("resource-exhausted"), Some(status), None))
        }
    }
}

#[cfg(test)]
pub(super) async fn generate(messages: Vec<PromptMessage>, config: &mut GeminiConfig, limits: TransportLimits,
    context: &TransportContext, sink: &mut dyn OutputSink) -> (Outcome, bool, bool) {
    generate_with_tools(messages, config, None, limits, context, sink).await
}

pub(super) async fn generate_with_tools(messages: Vec<PromptMessage>, config: &mut GeminiConfig, tools: Option<&mut ToolSession>,
    limits: TransportLimits, context: &TransportContext, sink: &mut dyn OutputSink) -> (Outcome, bool, bool) {
    let mut delivery = Delivery::new(context, sink);
    let mut overloaded = false;
    let mut allow_retry = false;
    let result = execute(messages, config, tools, limits, context, &mut delivery, &mut overloaded, &mut allow_retry).await;
    (delivery.settle(result), overloaded, allow_retry)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_generation::{
        anthropic_transport::tests::{assert_stalled_preview, messages, messages_with_image, Sink, TestSource},
        host_port::{HostExchange, HostPort},
        ollama_decode::Cancellation, ollama_transport::Settlement,
        ollama_transport_tests::generation::loopback::{respond, serve, End}, owner::OwnerLimits,
    };

    #[tokio::test]
    async fn stream_ready_releases_stalled_gemini_preview() {
        let frame = serde_json::json!({"candidates":[{"content":{"parts":[{"text":"Partial"}]}}]});
        assert_stalled_preview(frame, async |origin, context, limits, sink| {
            let fields = serde_json::json!({"aiModel": "gemini-flash-latest", "google": {"accessToken": "synthetic-key"}});
            let source = TestSource(risunest_ir::json::parse_json(&fields.to_string(), &context.budget).unwrap());
            let projected = risunest_providers::google::project::project(&source, &context.budget).unwrap();
            let mut config = GeminiConfig::new(projected, true);
            config.set_test_origin(origin);
            generate(messages(&context.budget), &mut config, limits, context, sink).await.0
        }).await;
    }

    async fn intercept_reply(port: &HostPort, streaming: bool) -> serde_json::Value {
        use std::time::Duration;
        let consumer = uuid::Uuid::new_v4();
        let labels = if streaming { ["gemini_base_stream", "meta_gemini_stream"] } else { ["gemini_base", "meta_gemini"] };
        let mut body = serde_json::Value::Null;
        for label in labels {
            let next = port.exchange(consumer, true, None, None, Duration::from_secs(20)).await.unwrap();
            let HostExchange::Call { id, .. } = next else { panic!("missing {label} callback"); };
            let mut offered = serde_json::to_value(next).unwrap();
            assert_eq!(offered["call"]["label"], label);
            body = offered["call"]["body"].take();
            let answer = serde_json::from_value(serde_json::json!({
                "id": id, "index": 0, "last": true, "text": r#"{"ok":true}"#
            })).unwrap();
            port.exchange(consumer, true, Some(id), Some(answer), Duration::ZERO).await.unwrap();
        }
        body
    }

    fn schema_config(budget: &Budget, streaming: bool) -> (GeminiConfig, serde_json::Value) {
        let fields = serde_json::json!({"aiModel":"gemini-flash-latest", "jsonSchemaEnabled":true});
        let source = TestSource(risunest_ir::json::parse_json(&fields.to_string(), budget).unwrap());
        let projected = risunest_providers::google::project::project(&source, budget).unwrap();
        let mut config = GeminiConfig::new(projected, streaming);
        let schema = serde_json::json!({"type":"object","properties":{"answer":{"type":"string"}}});
        config.set_schema(Some(risunest_ir::json::parse_json(&schema.to_string(), budget).unwrap()),
            Some(Text::from_str("answer", budget).unwrap()));
        (config, schema)
    }

    #[tokio::test]
    async fn schema_gemini_buffered_extracts_each_part_before_joining() {
        let limits = OwnerLimits::production();
        let context = TransportContext::new(limits.compat, Cancellation::new()).unwrap();
        let budget = &context.budget;
        let (mut config, schema) = schema_config(budget, false);
        let body = serde_json::json!({"candidates":[{"content":{"parts":[
            {"thought":true,"text":r#"{"answer":"Reason"}"#}, {"text":r#"{"answer":"Result"}"#}
        ]}}]});
        let server = serve(|_, _| vec![respond("200 OK", &[], vec![body.to_string().into_bytes()], End::Finish)]).await;
        config.set_test_origin(&server.origin);
        let (outcome, _, _) = generate(messages(budget), &mut config, limits.transport, &context, &mut Sink::default()).await;
        assert!(matches!(outcome.settlement, Settlement::Normal), "{outcome:?}");
        let snapshot = outcome.last_accepted.unwrap();
        let Value::Text(text) = &snapshot.value else { panic!("expected visible Gemini text"); };
        assert_eq!(text.as_unicode(), Some("<Thoughts>\n\nReason\n\n</Thoughts>\n\nResult"));
        let request: serde_json::Value = serde_json::from_slice(&server.requests()[0].body).unwrap();
        assert_eq!(request["generation_config"]["response_schema"], schema);
    }

    #[tokio::test]
    async fn schema_gemini_streamed_tool_follow_up_keeps_signature_and_extracts_answer() {
        use crate::native_generation::tools::Tools;
        use serde_json::json;

        struct Claim;
        impl tool_driver::FollowUps for Claim {
            fn claim(&mut self) -> Pending<'_, Result<bool, Failure>> { Box::pin(async { Ok(true) }) }
        }

        let limits = OwnerLimits::production();
        let context = TransportContext::new(limits.compat, Cancellation::new()).unwrap();
        let budget = &context.budget;
        let (mut config, schema) = schema_config(budget, true);
        let call = json!({"functionCall":{"name":"unknown","args":{}}, "thoughtSignature":"signed"});
        let event = |part| {
            let frame = json!({"candidates":[{"content":{"parts":[part]}}]});
            respond("200 OK", &[], vec![format!("data: {frame}\n\n").into_bytes()], End::Finish)
        };
        let server = serve(|_, _| vec![event(call.clone()), event(json!({"text":r#"{"answer":"Result"}"#}))]).await;
        config.set_test_origin(&server.origin);
        let mut tools = ToolSession::new(Tools::empty_for_tests(), Box::new(Claim), Arc::default());
        let (outcome, _, _) = generate_with_tools(messages(budget), &mut config, Some(&mut tools),
            limits.transport, &context, &mut Sink::default()).await;
        assert!(matches!(outcome.settlement, Settlement::Normal), "{outcome:?}");
        let snapshot = outcome.last_accepted.unwrap();
        let Value::Text(text) = &snapshot.value else { panic!("expected visible Gemini text"); };
        assert_eq!(text.as_unicode(), Some("Result"));
        let requests = server.requests();
        assert_eq!(requests.len(), 2);
        let follow_up: serde_json::Value = serde_json::from_slice(&requests[1].body).unwrap();
        assert_eq!(follow_up["generation_config"]["response_schema"], schema);
        let turns = follow_up["contents"].as_array().unwrap();
        assert!(turns[turns.len() - 2]["parts"].as_array().unwrap().contains(&call));
    }

    #[tokio::test]
    async fn streamed_gemini_distinguishes_silence_from_an_empty_part() {
        let limits = OwnerLimits::production();
        let frame = serde_json::json!({"candidates":[{"content":{"parts":[{"text":""}]}}]});
        let empty = format!("data: {frame}\n\n").into_bytes();
        for (parts, updated) in [(Vec::new(), false), (vec![empty], true)] {
            let context = TransportContext::new(limits.compat, Cancellation::new()).unwrap();
            let fields = serde_json::json!({"aiModel": "gemini-flash-latest", "google": {"accessToken": "synthetic-key"}});
            let source = TestSource(risunest_ir::json::parse_json(&fields.to_string(), &context.budget).unwrap());
            let projected = risunest_providers::google::project::project(&source, &context.budget).unwrap();
            let mut config = GeminiConfig::new(projected, true);
            let server = serve(|_, _| vec![respond("200 OK", &[], parts, End::Finish)]).await;
            config.set_test_origin(&server.origin);
            let (outcome, _, _) = generate(messages(&context.budget), &mut config, limits.transport, &context, &mut Sink::default()).await;
            assert!(matches!(outcome.settlement, Settlement::Normal), "{outcome:?}");
            let terminal = outcome.last_accepted.unwrap();
            assert!(terminal.terminal);
            assert_eq!(terminal.terminal_repeat, updated);
            if updated {
                assert!(matches!(&terminal.value, Value::Text(text) if text.as_unicode() == Some("")));
            } else {
                assert!(matches!(&terminal.value, Value::Undefined));
            }
        }
    }

    #[tokio::test]
    async fn gemini_reads_status_200_without_mime_and_redacts_echoed_query_keys() {
        const KEY: &str = "synthetic-gemini-query-key";
        const TOKEN: &str = "synthetic-gemini-header-token";
        const EXTRA: &str = "synthetic-gemini-header-key";
        const ALIAS: &str = "synthetic-gemini-header-alias";
        let limits = OwnerLimits::production();
        for (streaming, status) in [(true, "200 OK"), (false, "200 OK"), (false, "403 Forbidden"), (true, "403 Forbidden")] {
            let mut context = TransportContext::new(limits.compat, Cancellation::new()).unwrap();
            if status == "200 OK" { context.interceptors = Some(Default::default()); }
            let fields = serde_json::json!({"aiModel": "gemini-flash-latest", "google": {"accessToken": KEY},
                "applyAdditionalParamsToAll": true, "additionalParams": [
                    ["header::Authorization", format!("Bearer  {TOKEN}")], ["header::X-Goog-Api-Key", EXTRA],
                    ["header::api-key", "0"], ["header::api-key", "{{none}}"],
                    ["header::apiKey", ALIAS], ["header::X-Api-Key", "deleted-key"], ["header::X-Api-Key", "{{none}}"], ["header::X-Trace", "ordinary-trace"]
                ]});
            let source = TestSource(risunest_ir::json::parse_json(&fields.to_string(), &context.budget).unwrap());
            let projected = risunest_providers::google::project::project(&source, &context.budget).unwrap();
            let mut config = GeminiConfig::new(projected, streaming);
            let body = if status == "200 OK" {
                let text = format!("Synthetic reply {KEY} {TOKEN} {EXTRA} {ALIAS} ordinary-trace deleted-key");
                let part = serde_json::json!({
                    "candidates":[{"content":{"parts":[{"thought":true, "text":format!("Note {TOKEN}")}, {"text":text}]}}],
                    "usageMetadata":{"totalTokenCount":12, "details":[{"message":format!("Echo {ALIAS}")}]},
                    "modelStatus":{"message":format!("Status {KEY}")},
                    "promptFeedback":{"message":format!("Feedback {EXTRA}")}
                });
                if streaming { format!("data: {part}\n\n") } else { part.to_string() }
            } else { format!("Request rejected for ?key={KEY} {TOKEN} {EXTRA} {ALIAS} ordinary-trace") };
            let server = serve(|_, _| vec![respond(status, &[], vec![body.into_bytes()], End::Finish)]).await;
            config.set_test_origin(&server.origin);
            let mut sink = Sink::default();
            let ((outcome, _, allow_retry), meta) = tokio::join!(
                generate(messages_with_image(&context.budget), &mut config, limits.transport, &context, &mut sink),
                async { match &context.interceptors {
                    Some(port) => intercept_reply(port, streaming).await,
                    None => serde_json::Value::Null,
                } }
            );
            match outcome.settlement {
                Settlement::Normal if status == "200 OK" => {
                    let snapshot = outcome.last_accepted.unwrap();
                    let Value::Text(text) = &snapshot.value else { panic!("expected visible Gemini text"); };
                    let answer = "Synthetic reply [redacted] [redacted] [redacted] [redacted] ordinary-trace deleted-key";
                    let expected = format!("<Thoughts>\n\nNote [redacted]\n\n</Thoughts>\n\n{answer}");
                    assert_eq!(text.as_unicode(), Some(expected.as_str()), "Gemini reply credentials");
                    let usage = serde_json::json!({"totalTokenCount":12, "details":[{"message":"Echo [redacted]"}]});
                    let status = serde_json::json!({"message":"Status [redacted]"});
                    if streaming {
                        assert_eq!(meta["0"], answer, "Gemini stream interceptor credentials");
                        assert_eq!(meta["__thoughts"], "Note [redacted]");
                        let decode = |name: &str| serde_json::from_str::<serde_json::Value>(meta[name].as_str().unwrap()).unwrap();
                        assert_eq!(decode("__usageMetadata"), usage);
                        assert_eq!(decode("__modelStatus"), status);
                    } else {
                        assert_eq!(meta, serde_json::json!({
                            "usageMetadata":usage, "modelStatus":status, "promptFeedback":{"message":"Feedback [redacted]"}
                        }), "Gemini buffered interceptor credentials");
                    }
                }
                Settlement::Failed(Failure::Provider { status: Some(403), message: Some(message), .. }) if status != "200 OK" => {
                    assert!(allow_retry);
                    let rejected = "Request rejected for ?key=[redacted] [redacted] [redacted] [redacted] [redacted]";
                    let expected = if streaming { rejected.to_owned() } else { format!("\"{rejected}\" (status: 403)") };
                    assert_eq!(String::from_utf16_lossy(&message), expected, "Gemini diagnostic credentials");
                }
                other => panic!("unexpected settlement {other:?}"),
            }
            let body: serde_json::Value = serde_json::from_slice(&server.requests()[0].body).unwrap();
            assert_eq!(body["contents"].as_array().unwrap().last().unwrap()["parts"], serde_json::json!([
                {"text": "Second question."},
                {"inlineData": {"mimeType":"image/png","data":"QUJD"}},
            ]));
            let requests = server.requests();
            assert!(requests[0].path.contains(&format!("?key={KEY}")));
            assert_eq!(requests[0].header("authorization"), Some(format!("Bearer  {TOKEN}").as_str()));
            assert_eq!(requests[0].header("x-goog-api-key"), Some(EXTRA));
            assert_eq!(requests[0].header("apikey"), Some(ALIAS));
            assert_eq!(requests[0].header("x-api-key"), None);
        }
    }

    // A stored record replays as a functionCall with its text results only when its tool is offered with the request.
    #[test]
    fn gemini_replays_stored_records_only_for_offered_tools() {
        use risunest_ir::chat::Role;
        let budget = Budget::new(crate::native_generation::prepare::PREPARATION_LIMITS, std::sync::Arc::default()).unwrap();
        let fields = serde_json::json!({"aiModel": "gemini-flash-latest", "google": {"accessToken": "synthetic-gemini-key"}});
        let source = TestSource(risunest_ir::json::parse_json(&fields.to_string(), &budget).unwrap());
        let records = || ToolRecords::capture(&serde_json::json!({"toolCalls": {
            "call_text": {"call": {"id": "call_text", "name": "synthetic_lookup", "arg": "{\"query\":\"cats\"}"}, "response": [
                {"type": "text", "text": "Synthetic fact."}, {"type": "image", "mimeType": "image/png", "data": "c3ludGhldGlj"},
                {"type": "text", "text": "Second line."}]},
            "stored_image": {"call": {"id": "call_image", "name": "synthetic_picture", "arg": {}}, "response": [{"type": "text", "text": "Picture."}]},
        }}));
        let assistant = "Looking.<tool_call>call_text\u{f100}synthetic_lookup</tool_call>\n\nMiddle.<tool_call>stored_image\u{f100}synthetic_picture</tool_call>\n\nFound it.";
        let body = |config: GeminiConfig| -> serde_json::Value {
            let messages = [(Role::User, "Find facts."), (Role::Assistant, assistant), (Role::User, "Second question.")]
                .into_iter().map(|(role, text)| PromptMessage::new(role, Text::from_str(text, &budget).unwrap())).collect();
            serde_json::from_slice(&config.build(messages, &budget).unwrap().spec.body).unwrap()
        };
        let projected = || risunest_providers::google::project::project(&source, &budget).unwrap();
        let lookup = ToolSpec { name: risunest_ir::Value::Text(Text::from_str("synthetic_lookup", &budget).unwrap()),
            description: risunest_ir::Value::Text(Text::from_str("Synthetic lookup.", &budget).unwrap()),
            input_schema: risunest_ir::json::parse_json(r#"{"type":"object","properties":{"query":{"type":"string"}}}"#, &budget).unwrap() };
        let mut config = GeminiConfig::new(projected(), false).with_tool_records(records());
        config.offer(vec![lookup]);
        let offered = body(config);
        assert_eq!(offered["contents"], serde_json::json!([
            {"role": "user", "parts": [{"text": "Find facts."}]},
            {"role": "model", "parts": [{"text": "Looking."}, {"functionCall": {"name": "synthetic_lookup", "args": {"query": "cats"}}}]},
            {"parts": [{"functionResponse": {"name": "synthetic_lookup", "response": {"data": ["Synthetic fact.", "Second line."]}}}]},
            {"role": "model", "parts": [{"text": "Middle.\n\nFound it."}]},
            {"role": "user", "parts": [{"text": "Second question."}]},
        ]));
        assert_eq!(offered["tools"]["functionDeclarations"][0]["name"], "synthetic_lookup");
        let not_offered = body(GeminiConfig::new(projected(), false).with_tool_records(records()));
        assert_eq!(not_offered["contents"][1], serde_json::json!({"role": "model", "parts": [{"text": "Looking.\n\nMiddle.\n\nFound it."}]}));
    }
}
