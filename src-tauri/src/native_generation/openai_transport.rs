use super::{
    ollama_transport::{self as transport, Delivery, Failure, Outcome, OutputSink, Stage, TransportContext, TransportLimits},
    provider_http::{self as http, BufferedResponse, DiagnosticSecrets},
};
use risunest_ir::{chat::PromptMessage, json, provider::{FailureCategory, HttpRequestSpec, LlmFormat, ProviderCall}, Budget, Text, Value};
use risunest_providers::openai_compatible::{
    owner::{read_buffered, BufferedReply},
    project::Projected,
    reformat::reformat,
    request::{build_request, check_ordinary_direct_reply, BuiltRequest},
    response::{Buffered, ParseContext},
    responses_response::{self, ResponsesContext, ResponsesOutcome},
    responses_stream,
    stream::{stream_start, SessionOptions, StreamContext, StreamEnd, StreamSession, StreamStart},
    BuildError,
};
use std::time::Duration;

pub(super) struct OpenAiConfig {
    projected: Projected,
    retry_count: u32,
    streaming: bool,
    local_idle: Option<Duration>,
    stored_tool_ids: Vec<String>,
    #[cfg(test)]
    direct_test_url: Option<String>,
}

impl std::fmt::Debug for OpenAiConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("OpenAiConfig").field("retry_count", &self.retry_count).finish_non_exhaustive()
    }
}

impl OpenAiConfig {
    pub(super) fn new(projected: Projected, retry_count: u32) -> Self {
        Self { projected, retry_count, streaming: false, local_idle: None, stored_tool_ids: Vec::new(), #[cfg(test)] direct_test_url: None }
    }

    pub(super) fn with_streaming(mut self, streaming: bool, idle_timeout: Option<Duration>) -> Self {
        self.streaming = streaming;
        self.local_idle = idle_timeout;
        self
    }

    pub(super) fn is_streaming(&self) -> bool { self.streaming }

    fn is_responses(&self) -> bool { self.projected.model.format == LlmFormat::OpenAIResponseAPI }

    fn is_openrouter(&self) -> bool { self.projected.ai_model.equals_ascii(b"openrouter") }

    fn is_nanogpt(&self) -> bool { self.projected.model.format == LlmFormat::NanoGPT }

    fn is_deepseek(&self) -> bool {
        self.projected.ai_model.as_unicode().is_some_and(risunest_providers::catalog::is_direct_deepseek)
    }

    fn is_deepinfra(&self) -> bool {
        self.projected.ai_model.as_unicode().is_some_and(risunest_providers::catalog::is_direct_deepinfra)
    }

    pub(super) fn with_stored_tool_ids(mut self, mut ids: Vec<String>) -> Self {
        ids.sort_unstable();
        self.stored_tool_ids = ids;
        self
    }

    pub(super) fn retry_count(&self) -> u32 { self.retry_count }

    #[cfg(test)]
    pub(super) fn set_direct_test_url(&mut self, url: String) {
        let (_, path) = self.direct_test_destination();
        let parsed = reqwest::Url::parse(&url).expect("direct test loopback URL");
        assert_eq!((parsed.scheme(), parsed.host_str(), parsed.path()), ("http", Some("127.0.0.1"), path));
        assert!(parsed.port().is_some() && parsed.username().is_empty() && parsed.password().is_none()
            && parsed.query().is_none() && parsed.fragment().is_none());
        self.direct_test_url = Some(url);
    }

    #[cfg(test)]
    pub(super) fn set_nanogpt_test_origin(&mut self, origin: &str) {
        assert!(self.is_nanogpt());
        let (_, path) = self.direct_test_destination();
        self.set_direct_test_url(format!("{origin}{path}"));
    }

    #[cfg(test)]
    pub(super) fn set_cloud_test_origin(&mut self, origin: &str) {
        let url = self.projected.custom_url.as_mut().expect("an Ollama Cloud request URL");
        assert_eq!(url.as_unicode(), Some("https://ollama.com/v1/chat/completions"));
        assert!(origin.starts_with("http://127.0.0.1:"));
        let budget = Budget::new(super::prepare::PREPARATION_LIMITS, std::sync::Arc::default()).unwrap();
        *url = Text::from_str(&format!("{origin}/v1/chat/completions"), &budget).unwrap();
    }

    #[cfg(test)]
    fn direct_test_destination(&self) -> (&'static str, &'static str) {
        if self.is_nanogpt() {
            let path = if self.projected.settings.nanogpt_use_subscription_endpoint { "/api/subscription/v1/chat/completions" }
                else { "/api/v1/chat/completions" };
            ("nano-gpt.com", path)
        } else if self.is_openrouter() {
            ("openrouter.ai", "/api/v1/chat/completions")
        } else if self.is_deepseek() {
            ("api.deepseek.com", "/beta/chat/completions")
        } else if self.is_deepinfra() {
            ("api.deepinfra.com", "/v1/openai/chat/completions")
        } else {
            assert!(self.projected.provider_is_openai);
            ("api.openai.com", if self.is_responses() { "/v1/responses" } else { "/v1/chat/completions" })
        }
    }

    pub(super) fn model_label(&self) -> String {
        let label = &self.projected.label;
        label.as_unicode().map(str::to_owned).unwrap_or_else(|| String::from_utf16_lossy(&label.units().collect::<Vec<_>>()))
    }

    fn authorization<'a>(&'a self, built_headers: &'a [(String, String)]) -> impl Iterator<Item = &'a str> {
        let key = self.projected.key.as_ref().and_then(Text::as_unicode);
        let authorization = built_headers.iter().filter(|(name, _)| name.eq_ignore_ascii_case("Authorization"))
            .map(|(_, value)| {
                let value = http::header_value(value);
                match value.split_once([' ', '\t']) {
                    Some((scheme, token)) if scheme.eq_ignore_ascii_case("bearer") => http::header_value(token),
                    _ => value,
                }
            });
        key.into_iter().chain(authorization)
    }

    fn secrets(&self, built_headers: &[(String, String)], budget: &Budget) -> Result<DiagnosticSecrets, Failure> {
        let headers = self.projected.settings.additional_params.iter().filter_map(|(name, value)| {
            name.as_unicode()?.strip_prefix("header::")?;
            value.as_unicode()
        });
        let headers = headers.flat_map(|value| std::iter::once(value)
            .chain(Some(http::header_value(value)).filter(|trimmed| *trimmed != value)));
        DiagnosticSecrets::new(self.authorization(built_headers).chain(headers), budget)
    }
}

fn responses_tool_id(inner: &str) -> Option<&str> {
    let inner = inner.trim_matches(|character: char| u16::try_from(character as u32).is_ok_and(risunest_ir::text::is_whitespace));
    if inner.starts_with("<tool_call>") { return None; }
    inner.split('\u{f100}').next().filter(|id| !id.is_empty())
}

pub(super) fn references_stored_tool(marker: &Text, sorted_ids: &[String]) -> bool {
    let has_id = |inner: &str| responses_tool_id(inner).is_some_and(|id| sorted_ids.binary_search_by(|stored| stored.as_str().cmp(id)).is_ok());
    match marker.as_unicode() {
        Some(marker) => has_id(marker),
        None => has_id(&String::from_utf16_lossy(&marker.units().collect::<Vec<_>>())),
    }
}

pub(super) fn has_responses_tool_reference(mut text: &str, mut stored: impl FnMut(&str) -> bool) -> bool {
    while let Some((_, tail)) = text.split_once("<tool_call>") {
        let Some((inner, tail)) = tail.split_once("</tool_call>") else { break; };
        if responses_tool_id(inner).is_some_and(&mut stored) { return true; }
        text = tail;
    }
    false
}

fn build(messages: Vec<PromptMessage>, config: &OpenAiConfig, budget: &Budget) -> Result<BuiltRequest, BuildError> {
    let projected = &config.projected;
    if !config.is_responses() && projected.provider_is_openai && projected.multi_gen(false, false) {
        return Err(BuildError::Unsupported("multiGen"));
    }
    let messages = reformat(messages, &projected.model.flags, &projected.settings, budget)?;
    let call = ProviderCall {
        model: projected.model_copy(budget)?, messages, sampling: projected.sampling_copy(budget)?,
        bias: Vec::new(), tools: Vec::new(), schema: None, stream: config.is_streaming(), mode: Text::from_str("model", budget)?,
    };
    let mut remembered = false;
    let mut observe_marker = |marker: &Text| {
        remembered |= references_stored_tool(marker, &config.stored_tool_ids);
    };
    let built = if config.is_responses() {
        projected.build_stock_responses_request(&call, &mut |marker| { observe_marker(marker); Ok(None) }, budget)?
    } else {
        let built = build_request(&call, &projected.inputs(&[], false), &mut |marker| { observe_marker(marker); Ok(None) }, budget)?;
        if projected.provider_is_openai || config.is_openrouter() || config.is_nanogpt() || config.is_deepseek() || config.is_deepinfra() {
            check_ordinary_direct_reply(&built)?;
        }
        built
    };
    if remembered { return Err(BuildError::Unsupported("toolCallHistory")); }
    Ok(built)
}

fn wire_request(built: BuiltRequest, _config: &OpenAiConfig) -> HttpRequestSpec {
    #[cfg(test)]
    if let Some(url) = &_config.direct_test_url {
        let mut request = built.spec;
        let (host, path) = _config.direct_test_destination();
        assert_eq!(request.url, format!("https://{host}{path}"));
        request.url = url.clone();
        return request;
    }
    #[cfg(test)]
    assert!(!built.spec.url.starts_with("https://ollama.com/"), "a test sends Ollama Cloud requests to its loopback origin");
    built.spec
}

fn build_failure(failure: BuildError) -> Failure {
    match failure {
        BuildError::Unsupported(name) => http::diagnostic("unsupported", Stage::Request, Some(name), None, None),
        BuildError::Fail(_) | BuildError::Thrown(_) => Failure::Type { stage: Stage::Request, operation: "openai-request" },
        BuildError::Budget(error) => transport::at(Stage::Request, error),
    }
}

// The `previewBody` result: the request `build` makes for these messages, as TS shows it instead of sending.
pub(super) fn preview(messages: Vec<PromptMessage>, config: &OpenAiConfig, budget: &Budget) -> Result<Text, Failure> {
    build(messages, config, budget).and_then(|built| built.preview(budget)).map_err(build_failure)
}

async fn execute(messages: Vec<PromptMessage>, config: &OpenAiConfig, limits: TransportLimits, context: &TransportContext) -> Result<Text, Failure> {
    let budget = &context.budget;
    let built = build(messages, config, budget).map_err(build_failure)?;
    let secrets = config.secrets(&built.spec.headers, budget)?;
    let output_secrets = DiagnosticSecrets::new(config.authorization(&built.spec.headers), budget)?;
    let opened = http::exchange(wire_request(built, config), limits, context, "native-generation-openai").await?;
    let (status, data) = match http::read_buffered(opened, limits, context).await? {
        BufferedResponse::Json { status, data } => (status, data),
        BufferedResponse::NotJson { status, body } => return Err(secrets.invalid_json(status, &body, budget)?),
    };
    let stage = Stage::BufferedJson;
    let at = |error| transport::at(stage, error);
    let empty = Text::from_str("", budget).map_err(at)?;
    let unsupported = || http::diagnostic("decode", stage, Some("unsupported-reply"), Some(status), None);
    if config.is_responses() {
        let parse = ResponsesContext { extract_json: None, http_error_prefix: &empty };
        let outcome = responses_response::read_buffered(&BufferedReply::Json { status, data: &data }, &parse, budget)
            .map_err(|error| match error { BuildError::Budget(error) => at(error), _ => unsupported() })?;
        return match outcome.result {
            ResponsesOutcome::Success(text) => output_secrets.output(text, budget),
            ResponsesOutcome::Fail(shown) => {
                let category = if (200..300).contains(&status) { "decode" } else { "http" };
                Err(http::diagnostic(category, stage, None, Some(status), Some(secrets.shown(&shown, budget)?)))
            }
        };
    }
    let parse = ParseContext { flags: &config.projected.model.flags, multi_gen: false, extract_json: None, http_error_prefix: &empty };
    let outcome = read_buffered(&BufferedReply::Json { status, data: &data }, &parse, budget);
    match outcome {
        Ok(outcome) => match outcome.result {
            Buffered::Success(text) => output_secrets.output(text, budget),
            Buffered::Fail(shown) => {
                let category = if outcome.failure.is_some_and(|failure| failure.category == FailureCategory::Http) { "http" } else { "decode" };
                Err(http::diagnostic(category, stage, None, Some(status), Some(secrets.shown(&shown, budget)?)))
            }
            Buffered::Multiline(_) | Buffered::ToolCalls(_) => Err(unsupported()),
        },
        Err(BuildError::Unsupported(_)) => Err(unsupported()),
        Err(BuildError::Budget(error)) => Err(at(error)),
        Err(BuildError::Fail(_) | BuildError::Thrown(_)) => {
            // The decoder recognized JSON but could not read it as a reply.
            let message = json::stringify(&data, budget).map_err(at)?.unwrap_or(empty);
            let category = if (200..300).contains(&status) { "decode" } else { "http" };
            Err(http::diagnostic(category, stage, None, Some(status), Some(secrets.shown(&message, budget)?)))
        }
    }
}

pub(super) async fn generate(messages: Vec<PromptMessage>, config: &OpenAiConfig, limits: TransportLimits,
    context: &TransportContext, sink: &mut dyn OutputSink) -> Outcome {
    let mut result = execute(messages, config, limits, context).await;
    if let Err(Failure::Provider { category, stage, detail, message: Some(_), prefix, .. }) = &mut result {
        if !config.is_responses() || *stage != Stage::BufferedJson || *category == "http" || *detail == Some("invalid-json") {
            *prefix = Some(http::HTTP_ERROR_PREFIX);
        }
    }
    http::deliver(result, limits, context, sink).await
}

fn stream_failure(error: BuildError, stage: Stage, detail: &'static str, status: u16) -> Failure {
    match error {
        BuildError::Budget(error) => transport::at(stage, error),
        _ => http::diagnostic("decode", stage, Some(detail), Some(status), None),
    }
}

enum OpenAiStream {
    Chat(StreamSession),
    Responses(responses_stream::StreamSession),
}

impl OpenAiStream {
    fn new(config: &OpenAiConfig, budget: &Budget) -> Result<Self, Failure> {
        if config.is_responses() { return Ok(Self::Responses(responses_stream::StreamSession::new(None))); }
        StreamSession::new(StreamContext { flags: config.projected.model.flags.clone(), multi_gen: false, extract_json: None },
            SessionOptions { simplified_tool_use: false, deepseek_thinking_enabled: false }, budget).map(Self::Chat)
            .map_err(|error| transport::at(Stage::StreamJson, error))
    }

    fn push(&mut self, bytes: &[u8], budget: &Budget) -> Result<Option<Text>, BuildError> {
        match self {
            Self::Chat(session) => session.push(bytes, budget),
            Self::Responses(session) => session.feed_latest(bytes, budget),
        }
    }

    fn finish(&mut self, secrets: &DiagnosticSecrets, status: u16, budget: &Budget) -> Result<Option<Text>, Failure> {
        let failed = |error| stream_failure(error, Stage::StreamJson, "stream-reply", status);
        let tools = || http::diagnostic("decode", Stage::StreamJson, Some("unsupported-reply"), Some(status), None);
        match self {
            Self::Chat(session) => match session.finish(budget).map_err(failed)? {
                StreamEnd::Complete => Ok(None),
                StreamEnd::Errored(message) => Err(http::diagnostic("decode", Stage::StreamJson, Some("stream-reply"),
                    Some(status), Some(secrets.shown(&message, budget)?))),
                StreamEnd::ToolRound(_) => Err(tools()),
            },
            Self::Responses(session) => {
                let end = session.finish_latest(budget).map_err(failed)?;
                if end.decline.is_some() { return Err(tools()); }
                Ok(end.snapshots.into_iter().last())
            }
        }
    }
}

async fn publish_streamed(text: &Text, secrets: &DiagnosticSecrets, delivery: &mut Delivery<'_>,
    limits: TransportLimits, budget: &Budget, terminal: bool) -> Result<(), Failure> {
    let text = text.copy(budget).map_err(|error| transport::at(Stage::Transform, error))?;
    let text = secrets.output(text, budget)?;
    delivery.publish_snapshot(Value::Text(text), limits, false, terminal).await
}

async fn execute_streamed(messages: Vec<PromptMessage>, config: &OpenAiConfig, limits: TransportLimits,
    context: &TransportContext, delivery: &mut Delivery<'_>, allow_retry: &mut bool) -> Result<(), Failure> {
    let budget = &context.budget;
    let built = build(messages, config, budget).map_err(build_failure)?;
    let secrets = config.secrets(&built.spec.headers, budget)?;
    let output_secrets = DiagnosticSecrets::new(config.authorization(&built.spec.headers), budget)?;
    let opened = http::exchange_streamed(wire_request(built, config), limits, context, "native-generation-openai", config.local_idle).await?;
    let status = opened.status;
    let content_type = opened.content_type(budget)?;
    let decision = if config.is_responses() && content_type.is_none() { StreamStart::Reject } else {
        stream_start(status, content_type.as_ref(), budget).map_err(|error| stream_failure(error, Stage::Headers, "stream-content-type", status))?
    };
    if decision == StreamStart::Reject {
        let body = http::read_body_text(opened, limits, context).await?;
        let category = if status == 200 { "decode" } else { "http" };
        let message = secrets.shown(&body, budget)?;
        // Only a rejected response whose body was read successfully is returned for retry.
        *allow_retry = true;
        return Err(http::diagnostic(category, Stage::Headers, Some("stream-rejected"), Some(status), Some(message)));
    }

    let mut body = opened.into_body(limits, context)?;
    let mut session = OpenAiStream::new(config, budget)?;
    let mut latest = Text::from_str("", budget).map_err(|error| transport::at(Stage::StreamJson, error))?;
    let mut pending = false;
    let result = loop {
        let part = {
            let pull = body.pull(&context.cancel);
            tokio::pin!(pull);
            if let Some(ready_at) = delivery.stream_ready_at().filter(|_| pending) {
                tokio::select! { biased;
                    _ = tokio::time::sleep_until(ready_at) => {
                        publish_streamed(&latest, &output_secrets, delivery, limits, budget, false).await?;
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
        match session.push(part.bytes(), budget) {
            Ok(Some(text)) => {
                latest = text;
                if delivery.stream_ready_at().is_some() { pending = true; }
                else { publish_streamed(&latest, &output_secrets, delivery, limits, budget, false).await?; }
            }
            Ok(None) => (),
            Err(error) => break Err(stream_failure(error, Stage::StreamJson, "stream-reply", status)),
        }
    };
    drop(body);
    let result = result.and_then(|()| session.finish(&secrets, status, budget));
    if let Ok(terminal) = result {
        return publish_streamed(terminal.as_ref().unwrap_or(&latest), &output_secrets, delivery, limits, budget, true).await;
    }
    if pending && !context.cancel.is_cancelled() {
        publish_streamed(&latest, &output_secrets, delivery, limits, budget, false).await?;
    }
    result.map(|_| ())
}

pub(super) async fn generate_streamed(messages: Vec<PromptMessage>, config: &OpenAiConfig, limits: TransportLimits,
    context: &TransportContext, sink: &mut dyn OutputSink) -> (Outcome, bool) {
    let mut delivery = Delivery::new(context, sink);
    let mut allow_retry = false;
    let result = execute_streamed(messages, config, limits, context, &mut delivery, &mut allow_retry).await;
    (delivery.settle(result), allow_retry)
}

pub(super) fn retryable(failure: &Failure) -> bool {
    matches!(failure, Failure::Provider { category: "network" | "http" | "decode", detail, .. }
        if *detail != Some("unsupported-reply"))
}

#[cfg(test)]
#[path = "openai_transport_tests.rs"]
pub(super) mod tests;
