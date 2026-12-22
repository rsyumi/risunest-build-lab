use super::{
    ollama_transport::{self as transport, Delivery, Failure, Outcome, OutputSink, Stage, TransportContext, TransportLimits},
    provider_http::{self as http, DiagnosticSecrets},
    tool_driver::{self, FollowUpSend, ToolSession},
    tool_records::ToolRecords,
    tools::Pending,
};
use risunest_ir::{chat::{copy_value, MessageRole, PromptMessage}, json, provider::{FailureCategory, HttpRequestSpec, LlmFlag, LlmFormat, ProviderCall, ToolSpec}, Budget, Error, Text, Value};
use risunest_providers::common::tool_loop::Outcome as LoopOutcome;
use risunest_providers::openai_compatible::{
    owner::{read_buffered, BufferedReply},
    project::Projected,
    reformat::reformat,
    request::{build_request, check_direct_reply_with_tools, check_ordinary_direct_reply, BuiltRequest},
    response::{Buffered, ParseContext},
    responses_response::{self, ResponsesContext, ResponsesOutcome},
    responses_stream,
    stream::{stream_start, SessionOptions, StreamContext, StreamEnd, StreamSession, StreamStart},
    tool_loop::{ChatLoopOptions, ChatToolLoop},
    BuildError,
};
use std::time::Duration;

mod openrouter;

#[cfg(test)]
tokio::task_local! {
    pub(super) static OPENROUTER_LOOPBACK: String;
}

pub(super) struct OpenAiConfig {
    projected: Projected,
    free_openrouter: bool,
    retry_count: u32,
    streaming: bool,
    local_idle: Option<Duration>,
    tool_records: ToolRecords,
    tool_loop: ToolLoopSettings,
    /// The tools `getTools()` listed for this send, which the request offers.
    offered: Vec<ToolSpec>,
    mode: &'static str,
    no_multi_gen: bool,
    caller_bias: Vec<(Text, f64)>,
    schema: Option<Value>,
    extract_json: Option<Text>,
    #[cfg(test)]
    direct_test_url: Option<String>,
    continuing: bool,
}

/// What the Chat Completions tool loop reads from the database and the send's arguments.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct ToolLoopSettings {
    /// `arg.rememberToolUsage`, which the main send takes from `db.rememberToolUsage`.
    pub(super) remember_tool_usage: bool,
    /// `db.simplifiedToolUse`.
    pub(super) simplified_tool_use: bool,
    /// `db.requestRetrys`, which bounds the attempts of each follow-up request.
    pub(super) request_retries: f64,
}

impl std::fmt::Debug for OpenAiConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("OpenAiConfig").field("retry_count", &self.retry_count).finish_non_exhaustive()
    }
}

impl OpenAiConfig {
    pub(super) fn new(projected: Projected, retry_count: u32) -> Self {
        let free_openrouter = projected.ai_model.equals_ascii(b"openrouter") && projected.settings.openrouter_request_model.equals_ascii(b"risu/free");
        Self { projected, free_openrouter, retry_count, streaming: false, local_idle: None, tool_records: ToolRecords::default(),
            tool_loop: ToolLoopSettings::default(), offered: Vec::new(), mode: "model", no_multi_gen: false, #[cfg(test)] direct_test_url: None,
            continuing: false, caller_bias: Vec::new(), schema: None, extract_json: None }
    }

    pub(super) fn sends_schema(&self) -> bool {
        self.is_responses() || !self.projected.model.flags.contains(&LlmFlag::NoStructuredOutput)
    }

    pub(super) fn set_schema(&mut self, schema: Option<Value>, extract: Option<Text>) {
        self.schema = schema;
        self.extract_json = extract;
    }

    pub(super) fn with_mode(mut self, mode: &'static str, no_multi_gen: bool) -> Self {
        self.mode = mode;
        self.no_multi_gen = no_multi_gen;
        self
    }

    pub(super) fn with_bias(mut self, bias: Vec<(Text, f64)>) -> Self {
        self.caller_bias = bias;
        self
    }

    /// A Continue send, which TS sends without `multiGen`.
    pub(super) fn with_continue(mut self, continuing: bool) -> Self {
        self.continuing = continuing;
        self
    }

    /// `arg.multiGen` of a Chat Completions request; the Responses API leaves it out.
    fn multi_gen(&self) -> bool { !self.is_responses() && self.projected.multi_gen(self.continuing, self.no_multi_gen) }

    /// The n selected by genTime, before additional parameters and body interceptors.
    pub(super) fn multi_gen_count(&self) -> Option<f64> {
        self.multi_gen().then_some(self.projected.settings.gen_time)
    }

    // Chat applies nonempty additional parameters in order after setting n from genTime.
    pub(super) fn matches_n_overrides(&self, expected: &[String]) -> bool {
        if self.is_responses() { return true; }
        let mut live = expected.iter();
        for (key, value) in &self.projected.settings.additional_params {
            if key.equals_ascii(b"n") && value.len_units() != 0
                && !live.next().is_some_and(|raw| value.units().eq(raw.encode_utf16())) {
                return false;
            }
        }
        live.next().is_none()
    }

    pub(super) fn with_tool_loop(mut self, settings: ToolLoopSettings) -> Self {
        self.tool_loop = settings;
        self
    }

    /// Whether this send runs the tool rounds of its replies: the buffered Chat Completions request.
    pub(super) fn serves_tool_loop(&self) -> bool { !self.streaming && !self.is_responses() }

    /// Offers the listed tools in the request.
    pub(super) fn offer(&mut self, tools: Vec<ToolSpec>) { self.offered = tools; }

    fn chat_loop_options(&self, http_error_prefix: &Text, budget: &Budget) -> Result<ChatLoopOptions, Error> {
        // `arg.tools.find(t => t.name === name)` matches only a text name.
        let mut tool_names = Vec::with_capacity(self.offered.len());
        for tool in &self.offered {
            tool_names.push(match &tool.name { Value::Text(name) => Some(name.copy(budget)?), _ => None });
        }
        Ok(ChatLoopOptions {
            tool_names, remember_tool_usage: self.tool_loop.remember_tool_usage, simplified_tool_use: self.tool_loop.simplified_tool_use,
            request_retries: self.tool_loop.request_retries, flags: self.projected.model.flags.clone(), multi_gen: self.multi_gen(),
            extract_json: self.extract_json.as_ref().map(|key| key.copy(budget)).transpose()?,
            http_error_prefix: http_error_prefix.copy(budget)?, deepseek_thinking_enabled: self.projected.settings.deepseek_thinking_enabled,
        })
    }

    pub(super) fn with_streaming(mut self, streaming: bool, idle_timeout: Option<Duration>) -> Self {
        self.streaming = streaming;
        self.local_idle = idle_timeout;
        self
    }

    pub(super) fn is_streaming(&self) -> bool { self.streaming }

    fn is_responses(&self) -> bool { self.projected.model.format == LlmFormat::OpenAIResponseAPI }

    fn is_openrouter(&self) -> bool { self.projected.ai_model.equals_ascii(b"openrouter") }

    pub(super) fn is_free_openrouter(&self) -> bool { self.free_openrouter }

    pub(super) async fn resolve_openrouter(&mut self, limits: TransportLimits, context: &TransportContext) -> Result<(), Failure> {
        if !self.is_free_openrouter() { return Ok(()); }
        #[cfg(test)]
        if let Ok(origin) = OPENROUTER_LOOPBACK.try_with(Clone::clone) {
            self.set_direct_test_url(format!("{origin}/api/v1/chat/completions"));
        }
        self.projected.settings.openrouter_request_model = openrouter::lookup(self, limits, context).await?;
        Ok(())
    }

    fn is_nanogpt(&self) -> bool { self.projected.model.format == LlmFormat::NanoGPT }

    fn is_deepseek(&self) -> bool {
        self.projected.ai_model.as_unicode().is_some_and(risunest_providers::catalog::is_direct_deepseek)
    }

    fn is_deepinfra(&self) -> bool {
        self.projected.ai_model.as_unicode().is_some_and(risunest_providers::catalog::is_direct_deepinfra)
    }

    pub(super) fn with_tool_records(mut self, records: ToolRecords) -> Self {
        self.tool_records = records;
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
        let path = if self.is_responses() { "/v1/responses" } else { "/v1/chat/completions" };
        let url = self.projected.custom_url.as_mut().expect("an Ollama Cloud request URL");
        assert_eq!(url.as_unicode().unwrap(), format!("https://ollama.com{path}"));
        assert!(origin.starts_with("http://127.0.0.1:"));
        let budget = Budget::new(super::prepare::PREPARATION_LIMITS, std::sync::Arc::default()).unwrap();
        *url = Text::from_str(&format!("{origin}{path}"), &budget).unwrap();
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

/// Probe all normal build guards without requesting the catalog or returning a dispatchable request.
pub(super) fn validate(messages: Vec<PromptMessage>, config: &mut OpenAiConfig, budget: &Budget) -> Result<(), BuildError> {
    if !config.is_free_openrouter() { return build(messages, config, budget).map(drop); }
    let original = std::mem::replace(&mut config.projected.settings.openrouter_request_model, Text::from_str("probe", budget)?);
    let result = build(messages, config, budget).map(drop);
    config.projected.settings.openrouter_request_model = original;
    result
}

pub(super) fn build(messages: Vec<PromptMessage>, config: &OpenAiConfig, budget: &Budget) -> Result<BuiltRequest, BuildError> {
    let projected = &config.projected;
    let messages = reformat(messages, &projected.model.flags, &projected.settings, budget)?;
    let mut tools = Vec::with_capacity(config.offered.len());
    for tool in &config.offered {
        tools.push(ToolSpec { name: copy_value(&tool.name, 0, budget)?, description: copy_value(&tool.description, 0, budget)?,
            input_schema: copy_value(&tool.input_schema, 0, budget)? });
    }
    let tool_rounds = !tools.is_empty();
    let call = ProviderCall {
        model: projected.model_copy(budget)?, messages, sampling: projected.sampling_copy(budget)?,
        bias: Vec::new(), tools, schema: config.schema.as_ref().map(|schema| copy_value(schema, 0, budget)).transpose()?,
        stream: config.is_streaming(), mode: Text::from_str(config.mode, budget)?,
    };
    let records = &config.tool_records;
    let built = if config.is_responses() {
        projected.build_responses_request(&call, &mut |marker| records.decode(marker, budget), budget)?
    } else {
        let built = build_request(&call, &projected.inputs(&config.caller_bias, config.multi_gen()), &mut |marker| records.chat(marker, budget), budget)?;
        if projected.provider_is_openai || config.is_openrouter() || config.is_nanogpt() || config.is_deepseek() || config.is_deepinfra() {
            if tool_rounds { check_direct_reply_with_tools(&built)?; }
            else { check_ordinary_direct_reply(&built)?; }
        }
        built
    };
    Ok(built)
}

fn wire_request(spec: HttpRequestSpec, _config: &OpenAiConfig) -> HttpRequestSpec {
    #[cfg(test)]
    if let Some(url) = &_config.direct_test_url {
        let mut request = spec;
        let (host, path) = _config.direct_test_destination();
        assert_eq!(request.url, format!("https://{host}{path}"));
        request.url = url.clone();
        return request;
    }
    #[cfg(test)]
    assert!(!spec.url.starts_with("https://ollama.com/"), "a test sends Ollama Cloud requests to its loopback origin");
    spec
}

fn build_failure(failure: BuildError, config: &OpenAiConfig, budget: &Budget) -> Failure {
    match failure {
        BuildError::Unsupported(name) => http::diagnostic("unsupported", Stage::Request, Some(name), None, None),
        BuildError::Thrown(text) => match config.secrets(&[], budget).and_then(|secrets| secrets.shown(&text, budget)) {
            Ok(message) => http::diagnostic("type", Stage::Request, Some("openai-request"), None, Some(message)),
            Err(error) => error,
        },
        BuildError::Fail(_) => Failure::Type { stage: Stage::Request, operation: "openai-request" },
        BuildError::Budget(error) => transport::at(Stage::Request, error),
    }
}

// The `previewBody` result: the request `build` makes for these messages, as TS shows it instead of sending.
pub(super) fn preview(messages: Vec<PromptMessage>, config: &OpenAiConfig, budget: &Budget) -> Result<Text, Failure> {
    build(messages, config, budget).and_then(|built| built.preview(budget)).map_err(|error| build_failure(error, config, budget))
}

/// A buffered reply: one text, or the texts of a `multiline` result in choice order.
enum Received { Text(Text), Lines(Vec<Text>) }

async fn execute(messages: Vec<PromptMessage>, config: &OpenAiConfig, tools: Option<&mut ToolSession>, limits: TransportLimits,
    context: &TransportContext) -> Result<Received, Failure> {
    let budget = &context.budget;
    let built = build(messages, config, budget).map_err(|error| match error {
        // requestOpenAI returns this failure before globalFetch, without the localized HTTP error prefix.
        BuildError::Fail(message) if config.multi_gen() && !config.offered.is_empty() =>
            http::diagnostic("decode", Stage::Request, Some("multi-gen-tools"), None, Some(message.units().collect())),
        error => build_failure(error, config, budget),
    })?;
    http::global_fetch_url_refusal(&built)?;
    let fetch_error = built.fetch_error;
    let secrets = config.secrets(&built.spec.headers, budget)?;
    let output_secrets = DiagnosticSecrets::new(config.authorization(&built.spec.headers), budget)?;
    // A selected client may list nothing. TS then skips each call but still sends the assistant message again.
    let tools = tools.filter(|session| session.has_entries() && config.serves_tool_loop());
    let stage = Stage::BufferedJson;
    let at = |error| transport::at(stage, error);
    let empty = Text::from_str("", budget).map_err(at)?;
    let (wire, kept) = if let Some(session) = tools {
        let mut machine = ChatToolLoop::buffered(built, config.chat_loop_options(&empty, budget).map_err(at)?);
        (tool_wire(&mut machine, config, context).await?, Some((session, machine)))
    } else {
        let mut wire = wire_request(built.spec, config);
        let label = if config.is_responses() { "openai_response_api" } else { "openai_basic" };
        http::intercept(&mut wire, label, http::BodyForm::Object, context).await?;
        (wire, None)
    };
    http::fetch_refusal(fetch_error)?;
    let opened = http::exchange(wire, limits, context, "native-generation-openai").await?;
    let status = opened.status;
    let body = http::read_body_text(opened, limits, context).await?;
    let data = match json::parse_json(body.as_unicode().expect("the network UTF-8 decoder produces Unicode"), budget) {
        Ok(data) => data,
        Err(Error::Syntax { .. }) => return Err(secrets.invalid_json(status, &body, budget)?),
        Err(error) => return Err(transport::at(Stage::BufferedJson, error)),
    };
    let body = kept.is_some().then_some(body);
    let unsupported = || http::diagnostic("decode", stage, Some("unsupported-reply"), Some(status), None);
    if config.is_responses() {
        let parse = ResponsesContext { extract_json: config.extract_json.as_ref(), http_error_prefix: &empty };
        let outcome = responses_response::read_buffered(&BufferedReply::Json { status, data: &data }, &parse, budget)
            .map_err(|error| match error { BuildError::Budget(error) => at(error), _ => unsupported() })?;
        return match outcome.result {
            ResponsesOutcome::Success(text) => output_secrets.output(text, budget).map(Received::Text),
            ResponsesOutcome::Fail(shown) => {
                let category = if (200..300).contains(&status) { "decode" } else { "http" };
                Err(http::diagnostic(category, stage, None, Some(status), Some(secrets.shown(&shown, budget)?)))
            }
        };
    }
    let parse = ParseContext { flags: &config.projected.model.flags, multi_gen: config.multi_gen(),
        extract_json: config.extract_json.as_ref(), http_error_prefix: &empty };
    let multiline = |texts: Vec<Text>| texts.into_iter().map(|text| output_secrets.output(text, budget)).collect::<Result<_, _>>()
        .map(Received::Lines);
    let outcome = read_buffered(&BufferedReply::Json { status, data: &data }, &parse, budget);
    match outcome {
        Ok(outcome) => match outcome.result {
            Buffered::Success(text) => output_secrets.output(text, budget).map(Received::Text),
            Buffered::Multiline(texts) => multiline(texts),
            Buffered::Fail(shown) => {
                let category = if outcome.failure.is_some_and(|failure| failure.category == FailureCategory::Http) { "http" } else { "decode" };
                Err(http::diagnostic(category, stage, None, Some(status), Some(secrets.shown(&shown, budget)?)))
            }
            Buffered::ToolCalls(_) => {
                drop(data);
                let (Some((session, mut machine)), Some(body)) = (kept, body) else { return Err(unsupported()) };
                let mut sender = ChatFollowUp { config, limits };
                match tool_driver::run_buffered(&mut machine, status, &body, session, &mut sender, context).await? {
                    LoopOutcome::Success(text) => output_secrets.output(text, budget).map(Received::Text),
                    LoopOutcome::Multiline(texts) => multiline(texts),
                    LoopOutcome::Fail { text, failure, .. } => {
                        let category = if failure.is_some_and(|failure| failure.category == FailureCategory::Http) { "http" } else { "decode" };
                        Err(http::diagnostic(category, stage, None, Some(status), Some(secrets.shown(&text, budget)?)))
                    }
                    LoopOutcome::Closed | LoopOutcome::Errored(_) | LoopOutcome::Raised(_) =>
                        Err(Failure::Type { stage, operation: "tool-loop" }),
                }
            }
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

async fn tool_wire(machine: &mut ChatToolLoop, config: &OpenAiConfig, context: &TransportContext) -> Result<HttpRequestSpec, Failure> {
    let mut wire = wire_request(machine.request().spec.clone(), config);
    if let Some(body) = http::intercept_tool_round(&mut wire, "openai_basic", context).await? {
        machine.retain_body(&body, &context.budget).map_err(|error| build_failure(error, config, &context.budget))?;
    }
    Ok(wire)
}

/// A follow-up request of the Chat Completions loop: `requestHTTPOpenAI` again, through `globalFetch` with the
/// `openai_basic` interceptors.
struct ChatFollowUp<'c> {
    config: &'c OpenAiConfig,
    limits: TransportLimits,
}

impl FollowUpSend<ChatToolLoop> for ChatFollowUp<'_> {
    fn send<'a>(&'a mut self, machine: &'a mut ChatToolLoop, context: &'a TransportContext) -> Pending<'a, Result<(u16, Text), Failure>> {
        Box::pin(async move {
            let wire = tool_wire(machine, self.config, context).await?;
            let opened = http::exchange(wire, self.limits, context, "native-generation-openai").await?;
            let status = opened.status;
            Ok((status, http::read_body_text(opened, self.limits, context).await?))
        })
    }
}

pub(super) async fn generate(messages: Vec<PromptMessage>, config: &OpenAiConfig, limits: TransportLimits,
    context: &TransportContext, sink: &mut dyn OutputSink) -> Outcome {
    generate_with_tools(messages, config, None, limits, context, sink).await
}

/// [`generate`] for a send whose listed tools `config` offers: the tool rounds of the reply run through `tools`.
pub(super) async fn generate_with_tools(messages: Vec<PromptMessage>, config: &OpenAiConfig, tools: Option<&mut ToolSession>,
    limits: TransportLimits, context: &TransportContext, sink: &mut dyn OutputSink) -> Outcome {
    let mut result = execute(messages, config, tools, limits, context).await;
    if let Err(Failure::Provider { category, stage, detail, message: Some(_), prefix, .. }) = &mut result {
        if *detail != Some("multi-gen-tools")
            && (!config.is_responses() || *stage != Stage::BufferedJson || *category == "http" || *detail == Some("invalid-json")) {
            *prefix = Some(http::HTTP_ERROR_PREFIX);
        }
    }
    let result = match result {
        Ok(Received::Text(text)) => Ok(text),
        Ok(Received::Lines(texts)) => {
            let mut delivery = Delivery::new(context, sink);
            let result = delivery.publish_multiline(MessageRole::Char, texts, limits).await;
            return delivery.settle(result);
        }
        Err(failure) => Err(failure),
    };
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
        let extract_json = config.extract_json.as_ref().map(|key| key.copy(budget)).transpose()
            .map_err(|error| transport::at(Stage::StreamJson, error))?;
        if config.is_responses() { return Ok(Self::Responses(responses_stream::StreamSession::new(extract_json))); }
        // With `multiGen` the choices accumulate by index and the reply is choice 0, as TS stores it.
        StreamSession::new(StreamContext { flags: config.projected.model.flags.clone(), multi_gen: config.multi_gen(), extract_json },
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
    let built = build(messages, config, budget).map_err(|error| build_failure(error, config, budget))?;
    let fetch_error = built.fetch_error;
    let secrets = config.secrets(&built.spec.headers, budget)?;
    let output_secrets = DiagnosticSecrets::new(config.authorization(&built.spec.headers), budget)?;
    let mut wire = wire_request(built.spec, config);
    let label = if config.is_responses() { "openai_response_api_streaming" } else { "openai_streaming" };
    http::intercept(&mut wire, label, http::BodyForm::Text, context).await?;
    http::fetch_refusal(fetch_error)?;
    let opened = http::exchange_streamed(wire, limits, context, "native-generation-openai", config.local_idle).await?;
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
            if let Some(ready) = pending.then(|| delivery.stream_ready()).flatten() {
                tokio::select! { biased;
                    _ = ready => {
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
