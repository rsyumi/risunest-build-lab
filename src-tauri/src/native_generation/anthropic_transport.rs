use super::{
    ollama_transport::{self as transport, Delivery, Failure, Outcome, OutputSink, Stage, TransportContext, TransportLimits},
    provider_http::{self as http, auth_header, header_secrets, raw_and_trimmed, BufferedResponse, DiagnosticSecrets},
    tool_driver::{self, FollowUpSend, ToolLoopSettings, ToolSession},
    tool_records::ToolRecords,
    tools::Pending,
};
use risunest_ir::{chat::PromptMessage, clock::{Clock, System}, provider::{FailureCategory, HttpRequestSpec, LlmFormat, ProviderCall, ToolSpec}, Budget, Charge, Text, Value};
use risunest_providers::{
    anthropic::{
        owner::{read_buffered, BufferedReply},
        project::Projected,
        request::{build_request, requests_streaming, BuiltRequest},
        response::{Buffered, ParseContext},
        stream::StreamSession,
        tool_loop::{ClaudeLoopOptions, ClaudeToolLoop},
        BuildError,
    },
    common::{attempts::AttemptRule, reformat::reformat, tool_loop::Outcome as LoopOutcome},
};
use std::sync::Arc;

pub(super) struct AnthropicConfig {
    projected: Projected,
    extract_json: Option<Text>,
    streaming: bool,
    mode: &'static str,
    retrieval_caching: bool,
    tool_records: ToolRecords,
    remember_tool_usage: bool,
    offered: Vec<ToolSpec>,
    #[cfg(test)]
    direct_url: Option<String>,
    #[cfg(test)]
    bedrock_target: Option<(String, i64)>,
    #[cfg(test)]
    pub(super) batch_timing: Option<(u64, i64)>,
    #[cfg(test)]
    pub(super) batch_cancel_timeout_ms: Option<u64>,
}

impl std::fmt::Debug for AnthropicConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("AnthropicConfig").finish_non_exhaustive()
    }
}

impl AnthropicConfig {
    pub(super) fn new(mut projected: Projected, extract_json: Option<Text>) -> Self {
        projected.settings.use_plain_fetch = false;
        Self { projected, extract_json, streaming: false, mode: "model", retrieval_caching: false, tool_records: ToolRecords::default(),
            remember_tool_usage: false, offered: Vec::new(),
            #[cfg(test)] direct_url: None, #[cfg(test)] bedrock_target: None,
            #[cfg(test)] batch_timing: None, #[cfg(test)] batch_cancel_timeout_ms: None }
    }

    fn bedrock(&self) -> bool { self.projected.descriptor.format == LlmFormat::AWSBedrockClaude }

    fn signing_time(&self) -> i64 {
        #[cfg(test)]
        if let Some((_, now_ms)) = &self.bedrock_target { return *now_ms; }
        System.now_ms() as i64
    }

    pub(super) fn with_streaming(mut self, streaming: bool) -> Self { self.streaming = streaming && !self.bedrock(); self }

    pub(super) fn with_mode(mut self, mode: &'static str) -> Self { self.mode = mode; self }

    pub(super) fn with_tool_records(mut self, records: ToolRecords) -> Self { self.tool_records = records; self }

    pub(super) fn is_batch(&self) -> bool { self.projected.settings.claude_batching && !self.bedrock() }

    pub(super) fn is_streaming(&self) -> bool { self.streaming || self.is_batch() }

    pub(super) fn set_extract_json(&mut self, key: Option<Text>) { self.extract_json = key; }

    pub(super) fn with_tool_loop(mut self, settings: ToolLoopSettings) -> Self {
        self.remember_tool_usage = settings.remember_tool_usage;
        self
    }

    /// The Bedrock body never names tools.
    pub(super) fn offers_tools(&self) -> bool { !self.bedrock() }

    // A streamed or batched reply shows its text and skips the calls.
    fn answers_calls(&self) -> bool { self.offers_tools() && !self.is_streaming() }

    pub(super) fn offer(&mut self, tools: Vec<ToolSpec>) { self.offered = tools; }

    pub(super) fn take_offered(&mut self) -> Vec<ToolSpec> { std::mem::take(&mut self.offered) }

    pub(super) fn with_retrieval_caching(mut self, enabled: bool) -> Self { self.retrieval_caching = enabled; self }

    // Retrieval caching keeps every attempt's request as built, before it is sent, as `requestClaude` registers it.
    fn keep_alive(&self, built: &BuiltRequest, limits: TransportLimits) {
        if self.retrieval_caching && !self.bedrock() { super::anthropic_keepalive::register(&built.spec, limits); }
    }

    pub(super) fn attempt_rule(&self) -> AttemptRule { self.projected.attempts }

    pub(super) fn model_label(&self) -> String {
        let label = &self.projected.label;
        label.as_unicode().map(str::to_owned).unwrap_or_else(|| String::from_utf16_lossy(&label.units().collect::<Vec<_>>()))
    }

    #[cfg(test)]
    pub(super) fn at_direct_test_url(mut self, url: String) -> Self {
        self.set_direct_test_url(url);
        self
    }

    #[cfg(test)]
    pub(super) fn set_direct_test_url(&mut self, url: String) { self.direct_url = Some(url); }

    #[cfg(test)]
    pub(super) fn set_batch_test_timing(&mut self, wait_ms: u64, elapsed_ms: i64) {
        self.batch_timing = Some((wait_ms, elapsed_ms));
    }

    #[cfg(test)]
    pub(super) fn set_batch_cancel_timeout(&mut self, timeout_ms: u64) {
        self.batch_cancel_timeout_ms = Some(timeout_ms);
    }

    #[cfg(test)]
    pub(super) fn set_cloud_test_origin(&mut self, origin: &str) {
        let url = self.projected.custom_url.as_mut().expect("an Ollama Cloud request URL");
        assert_eq!(url.as_unicode(), Some("https://ollama.com/v1/messages"));
        assert!(origin.starts_with("http://127.0.0.1:"));
        let budget = Budget::new(super::prepare::PREPARATION_LIMITS, std::sync::Arc::default()).unwrap();
        *url = Text::from_str(&format!("{origin}/v1/messages"), &budget).unwrap();
    }

    #[cfg(test)]
    pub(super) fn set_bedrock_test_origin(&mut self, origin: &str, now_ms: i64) {
        assert!(self.bedrock());
        assert!(origin.strip_prefix("http://127.0.0.1:").is_some_and(|port| port.parse::<u16>().is_ok()));
        self.bedrock_target = Some((origin.to_owned(), now_ms));
    }

    fn key(&self) -> impl Iterator<Item = &str> {
        self.projected.key.as_ref().and_then(Text::as_unicode).into_iter().flat_map(raw_and_trimmed)
    }

    fn custom_headers(&self) -> impl Iterator<Item = (&str, &str)> {
        self.projected.settings.additional_params.iter().filter_map(|(name, value)| {
            Some((name.as_unicode()?.strip_prefix("header::")?, value.as_unicode()?))
        })
    }

    pub(super) fn secrets(&self, budget: &Budget) -> Result<DiagnosticSecrets, Failure> {
        DiagnosticSecrets::new(self.key().chain(self.custom_headers().flat_map(|(name, value)| header_secrets(name, value))), budget)
    }

    pub(super) fn reply_keys(&self, headers: &[(String, String)], budget: &Budget) -> Result<DiagnosticSecrets, Failure> {
        let missing = if self.projected.key.is_none() {
            self.projected.http_inputs().key.and_then(Text::as_unicode)
        } else { None };
        let sent = headers.iter().filter(|(name, value)| {
            auth_header(name) && !(name.eq_ignore_ascii_case("x-api-key") && missing == Some(value.as_str()))
        });
        let values = sent.flat_map(|(name, value)| header_secrets(name, value));
        if self.bedrock() {
            let parts = self.key().flat_map(|key| key.split(':').take(3)).flat_map(raw_and_trimmed);
            let signatures = headers.iter().filter(|(name, _)| name.eq_ignore_ascii_case("authorization"))
                .filter_map(|(_, value)| value.rsplit_once("Signature=").map(|(_, signature)| signature));
            return DiagnosticSecrets::credentials(parts.chain(signatures).chain(values), budget);
        }
        DiagnosticSecrets::new(values, budget)
    }
}

pub(super) fn build(messages: Vec<PromptMessage>, config: &AnthropicConfig, budget: &Budget) -> Result<BuiltRequest, BuildError> {
    build_inner(messages, config, budget, false)
}

const STREAM_CONTRADICTED: &str = "The additional parameter \"stream\" contradicts the streaming setting of this request.";

fn build_inner(messages: Vec<PromptMessage>, config: &AnthropicConfig, budget: &Budget, preview: bool) -> Result<BuiltRequest, BuildError> {
    let projected = &config.projected;
    let messages = reformat(messages, &projected.descriptor.flags, &projected.system_replacement(), budget)?;
    let call = ProviderCall {
        model: projected.model_copy(budget)?, messages, sampling: projected.sampling_copy(budget)?,
        bias: Vec::new(), tools: tool_driver::copy_tools(&config.offered, budget)?, schema: None, stream: config.streaming, mode: Text::from_str(config.mode, budget)?,
    };
    let records = &config.tool_records;
    let mut inputs = projected.http_inputs();
    if config.bedrock() { inputs.now_ms = config.signing_time(); }
    let request = build_request(&call, &inputs, &mut |marker| records.anthropic(marker, budget), budget)?;
    if !config.bedrock() && !preview && !config.is_batch() && requests_streaming(&request) != config.streaming {
        // An additional parameter asks for the other form, whose paid reply could not be read.
        return Err(BuildError::Thrown(Text::from_str(STREAM_CONTRADICTED, budget)?));
    }
    #[cfg(test)]
    let request = if let Some(url) = &config.direct_url {
        let mut request = request;
        assert_eq!(request.spec.url, "https://api.anthropic.com/v1/messages");
        request.spec.url = url.clone();
        if config.is_batch() { request.raw_url = url.clone(); }
        request
    } else if let Some((origin, _)) = &config.bedrock_target {
        let mut request = request;
        let url = url::Url::parse(&request.spec.url).unwrap();
        assert_eq!(url.scheme(), "https");
        let region = config.key().next().and_then(|key| key.split(':').nth(2)).unwrap().trim();
        assert_eq!(url.host_str(), Some(format!("bedrock-runtime.{region}.amazonaws.com").as_str()));
        request.spec.url = format!("{origin}{}", url.path());
        request
    } else { request };
    Ok(request)
}

// A test sends Ollama Cloud requests only to its loopback origin; a preview may show the ollama.com URL.
#[cfg(test)]
fn assert_test_origin(built: &BuiltRequest) {
    assert!(!built.spec.url.starts_with("https://ollama.com/"), "a test sends Ollama Cloud requests to its loopback origin");
}

pub(super) fn build_failure(error: BuildError, config: &AnthropicConfig, budget: &Budget) -> Failure {
    let (category, detail, text) = match error {
        BuildError::Fail(text) => ("decode", "request-rejected", text),
        BuildError::Thrown(text) => ("type", "anthropic-request", text),
        BuildError::Unsupported(name) => return http::diagnostic("unsupported", Stage::Request, Some(name), None, None),
        BuildError::Budget(error) => return transport::at(Stage::Request, error),
    };
    match config.secrets(budget).and_then(|secrets| secrets.shown(&text, budget)) {
        Ok(message) => http::diagnostic(category, Stage::Request, Some(detail), None, Some(message)),
        Err(failure) => failure,
    }
}

// A preview shows the final stream parameter without opening a response decoder.
pub(super) fn preview(messages: Vec<PromptMessage>, config: &AnthropicConfig, budget: &Budget) -> Result<Text, Failure> {
    build_inner(messages, config, budget, true).and_then(|built| built.preview(budget))
        .map_err(|error| build_failure(error, config, budget))
}

fn invalid_json(status: u16) -> Failure {
    let message = format!("HTTP {status} returned invalid JSON").encode_utf16().collect();
    http::diagnostic("decode", Stage::BufferedJson, Some("invalid-json"), Some(status), Some(message))
}

struct ClaudeSender<'c> {
    config: &'c AnthropicConfig,
    limits: TransportLimits,
}

impl FollowUpSend<ClaudeToolLoop> for ClaudeSender<'_> {
    fn send<'a>(&'a mut self, machine: &'a mut ClaudeToolLoop, context: &'a TransportContext) -> Pending<'a, Result<(u16, Text), Failure>> {
        Box::pin(async move {
            let mut wire = machine.request().spec.clone();
            if let Some(body) = http::intercept_tool_round(&mut wire, "anthropic_http", context).await? {
                machine.retain_body(&body, &context.budget).map_err(|error| build_failure(error, self.config, &context.budget))?;
            }
            http::fetch_refusal(machine.request().fetch_error)?;
            let opened = http::exchange(wire, self.limits, context, "native-generation-anthropic").await?;
            Ok((opened.status, http::read_body_text(opened, self.limits, context).await?))
        })
    }

    fn observe<'a>(&'a mut self, machine: &'a mut ClaudeToolLoop, _: &'a TransportContext) -> Pending<'a, Result<(), Failure>> {
        Box::pin(async move { machine.invalid_json_status().map_or(Ok(()), |status| Err(invalid_json(status))) })
    }
}

async fn execute(messages: Vec<PromptMessage>, config: &AnthropicConfig, tools: Option<&mut ToolSession>, limits: TransportLimits,
    context: &TransportContext, overloaded: &mut bool) -> Result<Text, Failure> {
    let budget = &context.budget;
    let mut built = build_inner(messages, config, budget, false).map_err(|error| build_failure(error, config, budget))?;
    #[cfg(test)]
    {
        assert_test_origin(&built);
        if config.bedrock() { assert!(built.spec.url.starts_with("http://127.0.0.1:")); }
    }
    config.keep_alive(&built, limits);
    http::global_fetch_url_refusal(&built)?;
    let reply_keys = config.reply_keys(&built.spec.headers, budget)?;
    // A charset retry keeps the original offers, but cannot run a tool again.
    let mut tools = tools.filter(|session| config.answers_calls() && !session.tools_ran());
    let risu_access = tools.as_mut().is_some_and(|session| session.tools_mut().has_risu_access());
    // The reply alone starts a round. Claude can call a tool that the request does not declare.
    if let Some(session) = tools {
        let stage = Stage::BufferedJson;
        let at = |error| transport::at(Stage::Request, error);
        let options = ClaudeLoopOptions {
            remember_tool_usage: config.remember_tool_usage,
            extract_json: config.extract_json.as_ref().map(|key| key.copy(budget)).transpose().map_err(at)?,
            bedrock: false,
        };
        let mut machine = ClaudeToolLoop::new(built, options, budget).map_err(at)?;
        // With RisuAccess, resolve even unlisted calls against the registry, whether or not the module was selected.
        if !risu_access && !config.offered.is_empty() { machine.restrict_to_listed(&config.offered, budget).map_err(at)?; }
        let reply_keys = Arc::new(reply_keys);
        machine.set_reply_filter(http::tool_reply_filter(&reply_keys));
        let mut sender = ClaudeSender { config, limits };
        let (status, body) = sender.send(&mut machine, context).await?;
        return match tool_driver::run_buffered(&mut machine, status, &body, session, &mut sender, context).await? {
            LoopOutcome::Success(text) => reply_keys.output(text, budget),
            LoopOutcome::Fail { text, failure, server_error } => {
                *overloaded = server_error.unwrap_or(false);
                let status = failure.as_ref().and_then(|failure| failure.http_status);
                let category = match failure.map(|failure| failure.category) {
                    Some(FailureCategory::Http) => "http",
                    Some(FailureCategory::Network) => "network",
                    _ => "decode",
                };
                Err(http::diagnostic(category, stage, None, status, Some(config.secrets(budget)?.shown(&text, budget)?)))
            }
            LoopOutcome::Raised(error) => {
                Err(http::diagnostic("type", stage, Some("tool-loop"), None, Some(config.secrets(budget)?.shown(&error, budget)?)))
            }
            _ => Err(Failure::Type { stage, operation: "tool-loop" }),
        };
    }
    let (label, source) = if config.bedrock() { ("anthropic_bedrock", http::BEDROCK_SOURCE) }
        else { ("anthropic_http", "native-generation-anthropic") };
    http::intercept(&mut built.spec, label, http::BodyForm::Object, context).await?;
    http::fetch_refusal(built.fetch_error)?;
    let opened = http::exchange(built.spec, limits, context, source).await?;
    let stage = Stage::BufferedJson;
    let at = |error| transport::at(stage, error);
    let (status, data) = match http::read_buffered(opened, limits, context).await? {
        BufferedResponse::Json { status, data } => (status, data),
        BufferedResponse::NotJson { status, .. } => return Err(invalid_json(status)),
    };
    let empty = Text::from_str("", budget).map_err(at)?;
    let parse = ParseContext { extract_json: config.extract_json.as_ref(), additional_output: &empty, bedrock: config.bedrock() };
    let outcome = read_buffered(&BufferedReply::Json { status, data: &data }, &parse, budget);
    drop(data);
    match outcome {
        Ok(outcome) => match outcome.result {
            Buffered::Success(text) => reply_keys.output(text, budget),
            Buffered::Fail { text, server_error } => {
                *overloaded = server_error;
                let category = if outcome.failure.is_some_and(|failure| failure.category == FailureCategory::Http) { "http" } else { "decode" };
                let text = if config.bedrock() { reply_keys.output(text, budget)? } else { text };
                Err(http::diagnostic(category, stage, None, Some(status), Some(config.secrets(budget)?.shown(&text, budget)?)))
            }
            Buffered::ToolUse(_) => {
                Err(http::diagnostic("decode", stage, Some("unexpected-tool-use"), Some(status), None))
            }
        },
        Err(BuildError::Budget(error)) => Err(at(error)),
        Err(_) => {
            let message = "Anthropic returned an invalid reply".encode_utf16().collect();
            Err(http::diagnostic("decode", stage, Some("unsupported-reply"), Some(status), Some(message)))
        }
    }
}

pub(super) async fn generate(messages: Vec<PromptMessage>, config: &AnthropicConfig, limits: TransportLimits,
    context: &TransportContext, sink: &mut dyn OutputSink) -> (Outcome, bool) {
    generate_with_tools(messages, config, None, limits, context, sink).await
}

pub(super) async fn generate_with_tools(messages: Vec<PromptMessage>, config: &AnthropicConfig, tools: Option<&mut ToolSession>,
    limits: TransportLimits, context: &TransportContext, sink: &mut dyn OutputSink) -> (Outcome, bool) {
    let mut overloaded = false;
    let result = execute(messages, config, tools, limits, context, &mut overloaded).await;
    (http::deliver(result, limits, context, sink).await, overloaded)
}

async fn publish_streamed(text: Text, reply_keys: &DiagnosticSecrets, delivery: &mut Delivery<'_>,
    limits: TransportLimits, budget: &Budget, terminal: bool) -> Result<(), Failure> {
    let text = reply_keys.output(text, budget)?;
    delivery.publish_snapshot(Value::Text(text), limits, false, terminal).await
}

/// Requests again a stream that reported an overload.
struct OverloadRetry { request: Option<(HttpRequestSpec, Charge)>, rule: AttemptRule, sent: u32 }

impl OverloadRetry {
    fn new(request: &HttpRequestSpec, rule: AttemptRule, budget: &Budget) -> Result<Self, Failure> {
        let request = if rule.retries_overloaded_stream(0) {
            let charge = budget.reserve_owned(request.body.len()).map_err(|error| transport::at(Stage::Request, error))?;
            Some((request.clone(), charge))
        } else { None };
        Ok(Self { request, rule, sent: 0 })
    }

    fn available(&self) -> bool { self.rule.retries_overloaded_stream(self.sent) }

    async fn send(&mut self, limits: TransportLimits, context: &TransportContext) -> Result<http::OpenResponse, Failure> {
        self.sent += 1;
        tokio::select! { biased;
            _ = context.cancel.cancelled() => return Err(Failure::Cancelled),
            _ = tokio::time::sleep(std::time::Duration::from_millis(1000)) => (),
        }
        let mut request = match (&self.request, self.available()) {
            (Some((request, _)), true) => request.clone(),
            _ => self.request.take().expect("an available retry keeps its request").0,
        };
        http::intercept(&mut request, "anthropic_streaming_retry", http::BodyForm::Text, context).await?;
        http::exchange_streamed(request, limits, context, "native-generation-anthropic", None).await
    }
}

async fn execute_streamed(messages: Vec<PromptMessage>, config: &AnthropicConfig, limits: TransportLimits,
    context: &TransportContext, delivery: &mut Delivery<'_>, allow_retry: &mut bool) -> Result<(), Failure> {
    let budget = &context.budget;
    let mut built = build_inner(messages, config, budget, false).map_err(|error| build_failure(error, config, budget))?;
    #[cfg(test)]
    assert_test_origin(&built);
    if config.is_batch() {
        return Box::pin(super::anthropic_batch::execute(built, config, limits, context, delivery, allow_retry)).await;
    }
    config.keep_alive(&built, limits);
    let reply_keys = config.reply_keys(&built.spec.headers, budget)?;
    let mut overload = OverloadRetry::new(&built.spec, config.attempt_rule(), budget)?;
    http::intercept(&mut built.spec, "anthropic_streaming", http::BodyForm::Text, context).await?;
    http::fetch_refusal(built.fetch_error)?;
    let opened = http::exchange_streamed(built.spec, limits, context, "native-generation-anthropic", None).await?;
    let mut status = opened.status;
    if status != 200 {
        let body = http::read_body_text(opened, limits, context).await?;
        let message = config.secrets(budget)?.shown(&body, budget)?;
        *allow_retry = true;
        return Err(http::diagnostic("http", Stage::Body, Some("stream-rejected"), Some(status), Some(message)));
    }

    delivery.stream_opened();
    let mut body = opened.into_body(limits.streamed(), context)?;
    let mut session = StreamSession::new().retrying_overload(overload.available());
    let at = |error| transport::at(Stage::StreamJson, error);
    let mut pending = false;
    let result = loop {
        transport::next_read(budget)?;
        let part = {
            let pull = body.pull(&context.cancel);
            tokio::pin!(pull);
            if let Some(ready) = pending.then(|| delivery.stream_ready()).flatten() {
                tokio::select! { biased;
                    _ = ready => {
                        publish_streamed(session.snapshot(budget).map_err(at)?, &reply_keys, delivery, limits, budget, false).await?;
                        pending = false;
                        pull.await
                    }
                    part = &mut pull => part,
                }
            } else { pull.await }
        };
        let part = match part {
            Ok(Some(part)) => part,
            Ok(None) => break Ok(()),
            Err(error) => break Err(http::read_failure(error.into(), status)),
        };
        if let Err(error) = session.push(part.bytes(), limits.max_line_bytes, limits.max_output_value_units, budget) {
            break Err(match error {
                BuildError::Budget(error) => at(error),
                _ => http::diagnostic("decode", Stage::StreamJson, Some("unsupported-reply"), Some(status), None),
            });
        }
        delivery.stream_updated();
        if session.overloaded() {
            let notice = Text::from_str("Overload detected, retrying...", budget).map_err(at)?;
            publish_streamed(notice, &reply_keys, delivery, limits, budget, false).await?;
            drop(body);
            let opened = overload.send(limits, context).await?;
            delivery.stream_updated();
            status = opened.status;
            if status != 200 {
                let text = http::read_body_text(opened, limits, context).await?;
                return publish_streamed(text, &reply_keys, delivery, limits, budget, true).await;
            }
            body = opened.into_body(limits.streamed(), context)?;
            session = StreamSession::new().retrying_overload(overload.available());
        }
        if delivery.stream_ready_at().is_some() { pending = true; }
        else { publish_streamed(session.snapshot(budget).map_err(at)?, &reply_keys, delivery, limits, budget, false).await?; }
    };
    drop(body);
    if result.is_err() {
        if pending && !context.cancel.is_cancelled() {
            publish_streamed(session.snapshot(budget).map_err(at)?, &reply_keys, delivery, limits, budget, false).await?;
        }
        return result;
    }
    let terminal = match session.finish(budget).map_err(at)? {
        Some(text) => {
            delivery.stream_updated();
            text
        }
        None if !delivery.has_stream_update() => return delivery.publish_snapshot(Value::Undefined, limits, false, true).await,
        None => session.snapshot(budget).map_err(at)?,
    };
    publish_streamed(terminal, &reply_keys, delivery, limits, budget, true).await
}

pub(super) async fn generate_streamed(messages: Vec<PromptMessage>, config: &AnthropicConfig, limits: TransportLimits,
    context: &TransportContext, sink: &mut dyn OutputSink) -> (Outcome, bool, bool) {
    let mut delivery = Delivery::new(context, sink);
    let mut allow_retry = false;
    let result = execute_streamed(messages, config, limits, context, &mut delivery, &mut allow_retry).await;
    (delivery.settle(result), false, allow_retry)
}

pub(super) fn retryable(failure: &Failure) -> bool {
    matches!(failure, Failure::Provider { category: "network" | "http" | "decode", detail, .. }
        if !matches!(detail, Some("unsupported-reply" | "unexpected-tool-use")))
}

#[cfg(test)]
#[path = "anthropic_transport_tests.rs"]
pub(super) mod tests;
