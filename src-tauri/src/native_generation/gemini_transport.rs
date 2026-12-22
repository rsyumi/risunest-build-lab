use super::{
    gemini_images::{Encoder, Writer},
    host_port::HostPort,
    inputs::PreparationSnapshot,
    ollama_transport::{self as transport, Delivery, Failure, Outcome, OutputSink, Stage, TransportContext, TransportLimits},
    operation::Owner,
    owner::OwnerStore,
    provider_http::{self as http, DiagnosticSecrets, OpenResponse},
    tool_records::ToolRecords,
};
use crate::native_media::InlayEncodeOptions;
use risunest_ir::{
    chat::{copy_value, PromptMessage}, provider::{FailureCategory, HttpRequestSpec, ProviderCall, ResponseKind, ToolSpec}, Budget, Charge, OwnedVec,
    Text, Value,
};
use risunest_providers::{
    common::{attempts::AttemptRule, built::BuiltRequest, reformat::reformat},
    google::{
        project::Projected,
        request::build_request,
        response::{read_buffered_events, read_buffered_reporting, read_stream_start_text, Buffered, BufferedEvent, Meta, ReplyContext},
        stream::StreamSession,
        BuildError,
    },
};
use std::sync::{Arc, Mutex};

#[path = "gemini_vertex.rs"]
mod vertex;

pub(super) struct GeminiConfig {
    projected: Projected,
    streaming: bool,
    encoding: Option<(Encoder, InlayEncodeOptions)>,
    images: Option<Arc<Writer>>,
    tool_records: ToolRecords,
    // The tools offered with the request; a stored record of a tool not offered is left out of the replay.
    offered: Vec<ToolSpec>,
    schema: Option<Value>,
    extract_json: Option<Text>,
    // RESOURCE_EXHAUSTED retries the identical request after the owner obtains a new dispatch claim.
    retry_request: Option<(Retry, Charge, ReplySecrets)>,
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
        let streaming = streaming && !projected.image_output();
        Self { projected, streaming, encoding: None, images: None, tool_records: ToolRecords::default(), offered: Vec::new(), retry_request: None, mode: "model",
            schema: None, extract_json: None, #[cfg(test)] origin: None, #[cfg(test)] test_time_ms: None }
    }

    pub(super) fn capture_images(&mut self, snapshot: &PreparationSnapshot, encoder: Option<&Encoder>) {
        if self.projected.image_output() {
            let low_spec = snapshot.host.as_ref().is_some_and(|host| host.low_spec);
            self.encoding = encoder.map(|encoder| (encoder.clone(), InlayEncodeOptions::for_generation(&snapshot.root, low_spec)));
        }
    }

    pub(super) fn bind_images(&mut self, access: &Arc<dyn OwnerStore>, owner: &Owner, lifecycle: &str,
        dispatch: &Arc<Mutex<Option<String>>>, port: Option<&Arc<HostPort>>) -> Option<Arc<Writer>> {
        let (encode, options) = self.encoding.take()?;
        let writer = Arc::new(Writer { encode, options, access: access.clone(), owner: owner.clone(), lifecycle: lifecycle.into(),
            dispatch: dispatch.clone(), port: port.cloned(), ids: Mutex::default() });
        self.images = Some(writer.clone());
        Some(writer)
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

    #[cfg(test)]
    pub(super) fn with_offered_tools(mut self, tools: Vec<ToolSpec>) -> Self {
        self.offered = tools;
        self
    }

    pub(super) fn attempt_rule(&self) -> AttemptRule { self.projected.attempts }
    pub(super) fn is_streaming(&self) -> bool { self.streaming }
    pub(super) fn is_vertex(&self) -> bool { self.projected.vertex.is_some() }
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
            assert!(!self.is_vertex(), "Vertex tests must own the HTTP fixture");
            return spec;
        };
        let sent = reqwest::Url::parse(&spec.url).expect("request URL");
        if self.is_vertex() || sent.host_str() == Some("generativelanguage.googleapis.com") {
            spec.headers.push(("Host".to_owned(), sent.host_str().expect("Google host").to_owned()));
        }
        let path = spec.url.strip_prefix(&sent.origin().ascii_serialization()).expect("request origin");
        spec.url = format!("{origin}{path}");
        spec
    }

    // Previews and auxiliary validation do not mint or expose a bearer token.
    pub(super) fn build(&self, messages: Vec<PromptMessage>, budget: &Budget) -> Result<BuiltRequest, BuildError> {
        let placeholder = self.is_vertex().then(|| Text::from_str("[redacted]", budget)).transpose()?;
        self.build_with_bearer(messages, placeholder.as_ref(), budget)
    }

    fn build_with_bearer(&self, messages: Vec<PromptMessage>, bearer: Option<&Text>, budget: &Budget) -> Result<BuiltRequest, BuildError> {
        let projected = &self.projected;
        let messages = reformat(messages, &projected.descriptor.flags, &projected.system_replacement(), budget)?;
        let mut tools = Vec::new();
        for tool in &self.offered {
            tools.push(ToolSpec { name: copy_value(&tool.name, 0, budget)?, description: copy_value(&tool.description, 0, budget)?,
                input_schema: copy_value(&tool.input_schema, 0, budget)? });
        }
        let call = ProviderCall {
            model: projected.model_copy(budget)?, messages, sampling: Vec::new(), bias: Vec::new(), tools,
            schema: self.schema.as_ref().map(|schema| copy_value(schema, 0, budget)).transpose()?,
            stream: self.streaming, mode: Text::from_str(self.mode, budget)?,
        };
        let records = &self.tool_records;
        let mut inputs = projected.inputs();
        inputs.bearer = bearer;
        let built = build_request(&call, &inputs, &mut |marker| records.decode(marker, budget), budget)?;
        if (built.spec.response == ResponseKind::Sse) != self.streaming { return Err(BuildError::Unsupported("useStreaming")); }
        Ok(built)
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
        let replies = if !self.is_vertex() { Arc::new(DiagnosticSecrets::new(values(), budget)?) }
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

async fn publish(session: &StreamSession, terminal: bool, secrets: &DiagnosticSecrets, delivery: &mut Delivery<'_>,
    limits: TransportLimits, budget: &Budget) -> Result<(), Failure> {
    let shown = session.snapshot(budget).map_err(|error| transport::at(Stage::StreamJson, error))?;
    delivery.publish_snapshot(Value::Text(secrets.output(shown, budget)?), limits, false, terminal).await
}

async fn stream(opened: OpenResponse, mut session: StreamSession, keys: &ReplySecrets, limits: TransportLimits,
    context: &TransportContext, delivery: &mut Delivery<'_>) -> Result<(), Failure> {
    let status = opened.status;
    let secrets = &keys.replies;
    let budget = &context.budget;
    let mut body = opened.into_body(limits, context)?;
    let mut pending = false;
    loop {
        let pull = body.pull(&context.cancel);
        tokio::pin!(pull);
        let part = if let Some(ready) = pending.then(|| delivery.stream_ready()).flatten() {
            tokio::select! { biased;
                _ = ready => {
                    publish(&session, false, secrets, delivery, limits, budget).await?;
                    pending = false;
                    pull.await
                }
                part = &mut pull => part,
            }
        } else { pull.await };
        let part = match part {
            Ok(Some(part)) => part,
            Ok(None) => {
                if context.interceptors.is_some() {
                    let value = session.last_value(budget).map_err(|error| transport::at(Stage::StreamJson, error))?;
                    http::observe("meta_gemini_stream", redact_stream_meta(value, secrets, budget)?, Stage::StreamJson, context).await?;
                }
                return publish(&session, true, secrets, delivery, limits, budget).await;
            }
            Err(error) => {
                if pending && !context.cancel.is_cancelled() { publish(&session, false, secrets, delivery, limits, budget).await?; }
                return Err(http::read_failure(error.into(), status));
            }
        };
        match session.push(part.bytes(), limits.max_line_bytes, limits.max_output_value_units, budget) {
            Ok(true) if delivery.stream_ready_at().is_some() => pending = true,
            Ok(true) => publish(&session, false, secrets, delivery, limits, budget).await?,
            Ok(false) => {}
            Err(error) => {
                if pending && !context.cancel.is_cancelled() { publish(&session, false, secrets, delivery, limits, budget).await?; }
                return Err(provider_error(error, Stage::StreamJson, Some(status), &keys.diagnostics, budget));
            }
        }
    }
}

async fn execute(messages: Vec<PromptMessage>, config: &mut GeminiConfig, limits: TransportLimits, context: &TransportContext,
    delivery: &mut Delivery<'_>, overloaded: &mut bool, allow_retry: &mut bool) -> Result<(), Failure> {
    if config.projected.image_output() && config.images.is_none() {
        return Err(http::diagnostic("consumer", Stage::Request, Some("image-writer"), None, None));
    }
    let budget = &context.budget;
    let extract = config.extract_json.as_ref().map(|key| key.copy(budget)).transpose()
        .map_err(|error| transport::at(Stage::Request, error))?;
    let bearer = match &config.projected.vertex {
        Some(credentials) => Some(config.bearer(credentials, limits, context, allow_retry).await?),
        None => None,
    };
    let anti_server_overloads = !config.is_vertex() && config.projected.settings.anti_server_overloads;
    let (wire, charge, retry_wire, secrets) = match config.retry_request.take() {
        Some((Retry::Prepared(wire), charge, secrets)) => {
            let retry_wire = anti_server_overloads.then(|| Retry::Prepared(wire.try_clone().expect("reusable Gemini JSON body")));
            (wire, charge, retry_wire, secrets)
        }
        kept => {
            // A kept request already passed `fetch`.
            let (mut spec, fetch_error, secrets) = match kept {
                Some((Retry::Built(spec, _), _, secrets)) => (spec, None, secrets),
                _ => {
                    let (built, secrets) = config.build_for_send(messages, bearer.as_ref(), budget)?;
                    (built.spec, built.fetch_error, secrets)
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
    let source = if config.is_vertex() { http::VERTEX_SOURCE }
        else if config.images.is_some() { http::GEMINI_IMAGE_SOURCE }
        else { "native-generation-gemini" };
    let opened = http::exchange_prepared(wire, limits, context, source, Some(http::DEFAULT_STREAM_IDLE)).await?;
    let status = opened.status;
    let output_secrets = &secrets.replies;
    if config.streaming && status == 200 {
        drop(retry_wire);
        drop(charge);
        let session = StreamSession::new(config.projected.settings.stream_gemini_thoughts, false).with_extract(extract);
        return stream(opened, session, &secrets, limits, context, delivery).await;
    }
    let reply = ReplyContext { vertex: config.is_vertex(), aborted: context.cancel.is_cancelled(),
        anti_server_overloads: config.projected.settings.anti_server_overloads, save_signatures: false, extract };
    let body = http::read_body_text(opened, limits, context).await?;
    // An image response can request a wire replay only for a non-2xx status. Free the prompt before decoding images.
    let repeat = retry_wire.filter(|_| config.images.is_none() || !(200..300).contains(&status)).map(|wire| (wire, charge));
    // A reply that fails after its items are read still reports their usage to the interceptors first.
    let mut published = false;
    let (stage, result) = if config.streaming {
        (Stage::Body, read_stream_start_text(status, body, &reply, budget))
    } else if let Some(writer) = &config.images {
        let mut events = Vec::new();
        let result = read_buffered_events(status, body, &reply, budget, &mut events, &mut || uuid::Uuid::new_v4().to_string());
        for event in events {
            if context.cancel.is_cancelled() { return Err(Failure::Cancelled); }
            match event {
                BufferedEvent::Image { id, data } => {
                    writer.publish(id, data, context).await?;
                    published = true;
                }
                BufferedEvent::Meta(meta) => observe_meta(vec![meta], context, output_secrets).await?,
            }
        }
        (Stage::BufferedJson, result)
    } else {
        let mut read_meta = Vec::new();
        let result = read_buffered_reporting(status, body, &reply, budget, &mut read_meta);
        observe_meta(read_meta, context, output_secrets).await?;
        (Stage::BufferedJson, result)
    };
    match result.map_err(|error| provider_error(error, stage, Some(status), &secrets.diagnostics, budget))? {
        Buffered::Success { text, meta } => {
            observe_meta(meta, context, output_secrets).await?;
            delivery.publish_buffered(Value::Text(output_secrets.output(text, budget)?), limits).await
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
            let (wire, charge) = repeat.expect("anti-overload repeat");
            config.retry_request = Some((wire, charge, secrets));
            *allow_retry = true;
            *overloaded = true;
            Err(http::diagnostic("http", stage, Some("resource-exhausted"), Some(status), None))
        }
    }
}

pub(super) async fn generate(messages: Vec<PromptMessage>, config: &mut GeminiConfig, limits: TransportLimits,
    context: &TransportContext, sink: &mut dyn OutputSink) -> (Outcome, bool, bool) {
    let mut delivery = Delivery::new(context, sink);
    let mut overloaded = false;
    let mut allow_retry = false;
    let result = execute(messages, config, limits, context, &mut delivery, &mut overloaded, &mut allow_retry).await;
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

    #[tokio::test]
    async fn schema_gemini_buffered_extracts_each_part_before_joining() {
        let limits = OwnerLimits::production();
        let context = TransportContext::new(limits.compat, Cancellation::new()).unwrap();
        let budget = &context.budget;
        let fields = serde_json::json!({"aiModel":"gemini-flash-latest", "jsonSchemaEnabled":true});
        let source = TestSource(risunest_ir::json::parse_json(&fields.to_string(), budget).unwrap());
        let projected = risunest_providers::google::project::project(&source, budget).unwrap();
        let mut config = GeminiConfig::new(projected, false);
        let schema = serde_json::json!({"type":"object","properties":{"answer":{"type":"string"}}});
        config.set_schema(Some(risunest_ir::json::parse_json(&schema.to_string(), budget).unwrap()),
            Some(Text::from_str("answer", budget).unwrap()));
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
        let offered = body(GeminiConfig::new(projected(), false).with_tool_records(records()).with_offered_tools(vec![lookup]));
        assert_eq!(offered["contents"], serde_json::json!([
            {"role": "user", "parts": [{"text": "Find facts."}]},
            {"role": "model", "parts": [{"text": "Looking."}, {"functionCall": {"name": "synthetic_lookup", "args": "{\"query\":\"cats\"}"}}]},
            {"parts": [{"functionResponse": {"name": "synthetic_lookup", "response": {"data": ["Synthetic fact.", "Second line."]}}}]},
            {"role": "model", "parts": [{"text": "Middle.\n\nFound it."}]},
            {"role": "user", "parts": [{"text": "Second question."}]},
        ]));
        assert_eq!(offered["tools"]["functionDeclarations"][0]["name"], "synthetic_lookup");
        let not_offered = body(GeminiConfig::new(projected(), false).with_tool_records(records()));
        assert_eq!(not_offered["contents"][1], serde_json::json!({"role": "model", "parts": [{"text": "Looking.\n\nMiddle.\n\nFound it."}]}));
    }
}
