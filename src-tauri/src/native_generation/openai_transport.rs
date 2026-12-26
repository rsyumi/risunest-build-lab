use super::{
    chat_template::ChatTemplate,
    ollama_decode::DecodeError,
    ollama_transport::{self as transport, Delivery, Failure, Outcome, OutputSink, Stage, TransportContext, TransportLimits},
    provider_http::{self as http, DiagnosticSecrets},
    tool_driver::{self, FollowUpSend, ToolLoopSettings, ToolSession},
    tool_records::ToolRecords,
    tools::Pending,
};
use risunest_ir::{chat::{copy_value, MessageRole, PromptMessage}, json, provider::{FailureCategory, HttpRequestSpec, LlmFlag, LlmFormat, ProviderCall, ToolSpec}, Budget, Error, Text, Value};
use risunest_providers::common::tool_loop::{Outcome as LoopOutcome, Reply, Step, ToolLoop};
use risunest_providers::openai_compatible::{
    owner::{read_buffered, BufferedReply},
    project::Projected,
    reformat::reformat,
    request::{build_request, prepare_instruct_messages, BuiltRequest},
    response::{Buffered, ParseContext},
    responses_response::{self, ResponsesContext, ResponsesOutcome, ResponsesRead},
    responses_stream,
    stream::{stream_start, SessionOptions, StreamContext, StreamEnd, StreamSession, StreamStart},
    tool_loop::{ChatLoopOptions, ChatToolLoop},
    BuildError,
};
use std::{sync::Arc, time::Duration};

mod openrouter;
#[path = "responses_transport.rs"]
mod responses_transport;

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
    pub(super) instruct_template: Option<ChatTemplate>,
    tool_loop: ToolLoopSettings,
    /// The tools `getTools()` listed for this send, which the request offers.
    offered: Vec<ToolSpec>,
    mode: &'static str,
    no_multi_gen: bool,
    caller_bias: Vec<(Text, f64)>,
    schema: Option<Value>,
    extract_json: Option<Text>,
    /// The id of the chat a send or its preview belongs to, which keys the prompt cache.
    chat_id: Option<String>,
    #[cfg(test)]
    direct_test_url: Option<String>,
    continuing: bool,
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
            continuing: false, caller_bias: Vec::new(), schema: None, extract_json: None, chat_id: None, instruct_template: None }
    }

    pub(super) fn sends_schema(&self) -> bool {
        self.is_responses() || !self.projected.model.flags.contains(&LlmFlag::NoStructuredOutput)
    }

    pub(super) fn set_schema(&mut self, schema: Option<Value>, extract: Option<Text>) {
        self.schema = schema;
        self.extract_json = extract;
    }

    pub(super) fn set_chat(&mut self, id: Option<&str>) { self.chat_id = id.map(str::to_owned); }

    pub(super) fn with_mode(mut self, mode: &'static str, no_multi_gen: bool) -> Self {
        self.mode = mode;
        self.no_multi_gen = no_multi_gen;
        self
    }

    pub(super) fn with_bias(mut self, bias: Vec<(Text, f64)>) -> Self {
        self.caller_bias = bias;
        self
    }

    pub(super) fn set_chat_bias(&mut self, bias: Vec<(Text, f64)>) {
        if !self.is_responses() { self.caller_bias = bias; }
    }

    pub(super) fn take_chat_bias(&mut self) -> Vec<(Text, f64)> { std::mem::take(&mut self.caller_bias) }

    /// A Continue send, which TS sends without `multiGen`.
    pub(super) fn with_continue(mut self, continuing: bool) -> Self {
        self.continuing = continuing;
        self
    }

    /// `arg.multiGen` of a Chat Completions request; the Responses API leaves it out.
    pub(super) fn multi_gen(&self) -> bool { !self.is_responses() && self.projected.multi_gen(self.continuing, self.no_multi_gen) }

    /// Takes the choice counts of the page, whose settings can be newer than the stored ones: genTime, and the nonempty
    /// additional parameters named `n`, which replace it in order.
    pub(super) fn set_choices(&mut self, gen_time: Option<f64>, overrides: &[String], budget: &Budget) -> Result<(), Error> {
        let settings = &mut self.projected.settings;
        if let Some(count) = gen_time { settings.gen_time = count; }
        let mut live = overrides.iter();
        let mut params = Vec::with_capacity(settings.additional_params.len());
        for (key, value) in std::mem::take(&mut settings.additional_params) {
            if !key.equals_ascii(b"n") || value.len_units() == 0 {
                params.push((key, value));
            } else if let Some(value) = live.next() {
                params.push((key, Text::from_str(value, budget)?));
            }
        }
        for value in live { params.push((Text::from_str("n", budget)?, Text::from_str(value, budget)?)); }
        settings.additional_params = params;
        Ok(())
    }

    pub(super) fn with_tool_loop(mut self, settings: ToolLoopSettings) -> Self {
        self.tool_loop = settings;
        self
    }

    /// Offers the listed tools in the request.
    pub(super) fn offer(&mut self, tools: Vec<ToolSpec>) { self.offered = tools; }

    pub(super) fn take_offered(&mut self) -> Vec<ToolSpec> { std::mem::take(&mut self.offered) }
    pub(super) fn rejects_tools(&self) -> bool { self.multi_gen() && !self.offered.is_empty() }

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

    pub(super) fn is_responses(&self) -> bool { self.projected.model.format == LlmFormat::OpenAIResponseAPI }

    #[cfg(test)]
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

    #[cfg(test)]
    fn is_nanogpt(&self) -> bool { self.projected.model.format == LlmFormat::NanoGPT }

    #[cfg(test)]
    fn is_deepseek(&self) -> bool {
        self.projected.ai_model.as_unicode().is_some_and(risunest_providers::catalog::is_direct_deepseek)
    }

    #[cfg(test)]
    fn is_deepinfra(&self) -> bool {
        self.projected.ai_model.as_unicode().is_some_and(risunest_providers::catalog::is_direct_deepinfra)
    }

    pub(super) fn with_tool_records(mut self, records: ToolRecords) -> Self {
        self.tool_records = records;
        self
    }

    pub(super) fn retry_count(&self) -> u32 { self.retry_count }

    #[cfg(test)]
    pub(super) fn has_fixed_url(&self) -> bool { self.projected.provider_is_openai || self.projected.custom_url.is_none() }

    #[cfg(test)]
    pub(super) fn set_direct_test_origin(&mut self, origin: &str) {
        let (_, path) = self.direct_test_destination();
        self.set_direct_test_url(format!("{origin}{path}"));
    }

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
            // A model that no list has also goes to OpenAI.
            assert!(self.has_fixed_url());
            ("api.openai.com", if self.is_responses() { "/v1/responses" } else { "/v1/chat/completions" })
        }
    }

    pub(super) fn model_label(&self) -> String {
        let label = &self.projected.label;
        label.as_unicode().map(str::to_owned).unwrap_or_else(|| String::from_utf16_lossy(&label.units().collect::<Vec<_>>()))
    }

    fn authorization(built_headers: &[(String, String)]) -> impl Iterator<Item = &str> {
        built_headers.iter().filter(|(name, _)| http::auth_header(name)).flat_map(|(name, value)| {
            let value = http::header_value(value);
            // Preserve the Bearer prefix and apply the output threshold to the token alone.
            let bearer = name.eq_ignore_ascii_case("authorization")
                && value.split_once([' ', '\t']).is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"));
            http::header_secrets(name, value).filter(move |part| !bearer || *part != value)
        })
    }

    fn secrets(&self, built_headers: &[(String, String)], budget: &Budget) -> Result<DiagnosticSecrets, Failure> {
        let headers = self.projected.settings.additional_params.iter().filter_map(|(name, value)| {
            name.as_unicode()?.strip_prefix("header::")?;
            value.as_unicode()
        });
        let headers = headers.flat_map(|value| std::iter::once(value)
            .chain(Some(http::header_value(value)).filter(|trimmed| *trimmed != value)));
        let key = self.projected.key.as_ref().and_then(Text::as_unicode);
        DiagnosticSecrets::new(key.into_iter().chain(Self::authorization(built_headers)).chain(headers), budget)
    }
}

/// Validate an auxiliary target without a catalog lookup or rendering a synthetic conversation.
pub(super) fn validate(messages: Vec<PromptMessage>, config: &mut OpenAiConfig, budget: &Budget) -> Result<(), BuildError> {
    let projected = &config.projected;
    let messages = reformat(messages, &projected.model.flags, &projected.settings, budget)?;
    let prompt = config.instruct_template.as_ref().map(|_| Text::from_str("", budget)).transpose()?;
    let original = if config.is_free_openrouter() {
        Some(std::mem::replace(&mut config.projected.settings.openrouter_request_model, Text::from_str("probe", budget)?))
    } else { None };
    let result = build_formatted(messages, config, prompt, budget);
    if let Some(model) = original { config.projected.settings.openrouter_request_model = model; }
    result.map(|_| ())
}

fn format_messages(messages: Vec<PromptMessage>, config: &OpenAiConfig, budget: &Budget)
    -> Result<(Vec<PromptMessage>, Option<Text>), Failure> {
    let projected = &config.projected;
    let failure = |error| build_failure(error, config, budget);
    let mut messages = reformat(messages, &projected.model.flags, &projected.settings, budget).map_err(failure)?;
    let prompt = if let Some(template) = &config.instruct_template {
        prepare_instruct_messages(&mut messages, &projected.model.flags, &projected.settings, budget).map_err(failure)?;
        Some(template.render(&messages, &risunest_ir::clock::System, budget)?)
    } else { None };
    Ok((messages, prompt))
}

#[cfg(test)]
pub(super) fn build(messages: Vec<PromptMessage>, config: &OpenAiConfig, budget: &Budget) -> Result<BuiltRequest, Failure> {
    let (messages, prompt) = format_messages(messages, config, budget)?;
    build_formatted(messages, config, prompt, budget).map_err(|error| build_failure(error, config, budget))
}

fn build_formatted(messages: Vec<PromptMessage>, config: &OpenAiConfig, prompt: Option<Text>, budget: &Budget) -> Result<BuiltRequest, BuildError> {
    let projected = &config.projected;
    let tools = tool_driver::copy_tools(&config.offered, budget)?;
    let call = ProviderCall {
        model: projected.model_copy(budget)?, messages, sampling: projected.sampling_copy(budget)?,
        bias: Vec::new(), tools, schema: config.schema.as_ref().map(|schema| copy_value(schema, 0, budget)).transpose()?,
        stream: config.is_streaming(), mode: Text::from_str(config.mode, budget)?,
    };
    let records = &config.tool_records;
    let chat_id = config.chat_id.as_ref().map(|id| Text::from_str(id, budget)).transpose()?;
    if config.is_responses() {
        return projected.build_responses_request(&call, chat_id.as_ref(), &mut |marker| records.decode(marker, budget), budget);
    }
    let mut inputs = projected.inputs(&config.caller_bias, config.multi_gen());
    inputs.instruct_prompt = prompt;
    inputs.chat_session_id = chat_id.as_ref();
    build_request(&call, inputs, &mut |marker| records.chat(marker, budget), budget)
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
    assert!(!["https://ollama.com/", "https://api.openai.com/"].iter().any(|origin| spec.url.starts_with(origin)),
        "a test sends its requests to a loopback origin");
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
    build_for_send(messages, config, budget)?.preview(budget).map_err(|error| build_failure(error, config, budget))
}

/// A buffered reply: one text, or the texts of a `multiline` result in choice order.
enum Received { Text(Text), Lines(Vec<Text>) }

/// A buffered reply and why the model ended each of its results.
type Finished = (Received, Vec<Option<String>>);

fn build_for_send(messages: Vec<PromptMessage>, config: &OpenAiConfig, budget: &Budget) -> Result<BuiltRequest, Failure> {
    let (messages, prompt) = format_messages(messages, config, budget)?;
    build_formatted(messages, config, prompt, budget).map_err(|error| match error {
        // requestOpenAI returns this failure before globalFetch, without the localized HTTP error prefix.
        BuildError::Fail(message) if config.rejects_tools() =>
            http::diagnostic("decode", Stage::Request, Some("multi-gen-tools"), None, Some(message.units().collect())),
        error => build_failure(error, config, budget),
    })
}

// A follow-up serializes the updated input again, so only the parsed body needs to survive the first send.
fn first_spec(request: &mut BuiltRequest) -> HttpRequestSpec {
    let body = std::mem::take(&mut request.spec.body);
    HttpRequestSpec { body, ..request.spec.clone() }
}

async fn execute(messages: Vec<PromptMessage>, config: &OpenAiConfig, tools: Option<&mut ToolSession>, limits: TransportLimits,
    context: &TransportContext) -> Result<Finished, Failure> {
    let budget = &context.budget;
    // Even without offers, a provider may ask for tools. Only listed names can run.
    let mut built = build_for_send(messages, config, budget)?;
    // A charset retry retains the offered tools on the wire, but cannot execute them again.
    let tools = tools.filter(|session| !session.tools_ran());
    http::global_fetch_url_refusal(&built)?;
    let fetch_error = built.fetch_error;
    let secrets = config.secrets(&built.spec.headers, budget)?;
    let output_secrets = Arc::new(DiagnosticSecrets::new(OpenAiConfig::authorization(&built.spec.headers), budget)?);
    let mut responses = None;
    let stage = Stage::BufferedJson;
    let at = |error| transport::at(stage, error);
    let empty = Text::from_str("", budget).map_err(at)?;
    let (wire, kept) = match tools {
        Some(session) if config.is_responses() => {
            let wire = responses_transport::wire(first_spec(&mut built), config, context).await?;
            responses = Some((session, built));
            (wire, None)
        }
        Some(session) => {
            let wire = first_spec(&mut built);
            let mut machine = ChatToolLoop::buffered(built, config.chat_loop_options(&empty, budget).map_err(at)?);
            machine.set_reply_filter(http::tool_reply_filter(&output_secrets));
            (tool_wire(wire, &mut machine, config, context).await?, Some((session, machine)))
        }
        None => {
            let mut wire = wire_request(built.into_spec(), config);
            let label = if config.is_responses() { "openai_response_api" } else { "openai_basic" };
            http::intercept(&mut wire, label, http::BodyForm::Object, context).await?;
            (wire, None)
        }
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
    let unsupported = || http::diagnostic("decode", stage, Some("unsupported-reply"), Some(status), None);
    if config.is_responses() {
        let parse = ResponsesContext { extract_json: config.extract_json.as_ref(), http_error_prefix: &empty };
        let reply = BufferedReply::Json { status, data: &data };
        let decode_error = |error| match error {
            BuildError::Budget(error) => at(error),
            _ => unsupported(),
        };
        let outcome = if let Some((session, built)) = responses {
            match responses_response::read_buffered_round(&reply, &parse, budget).map_err(decode_error)? {
                ResponsesRead::Done(outcome) => outcome,
                ResponsesRead::Round(round) => {
                    drop(data);
                    drop(body);
                    return responses_transport::follow_up(built, config, session, limits, context, &secrets, &output_secrets, round).await;
                }
            }
        } else {
            responses_response::read_buffered(&reply, &parse, budget).map_err(decode_error)?
        };
        return match outcome.result {
            // Only a streamed answer of the Responses API says why it ended.
            ResponsesOutcome::Success(text) => Ok((Received::Text(output_secrets.output(text, budget)?), Vec::new())),
            ResponsesOutcome::Fail(shown) => {
                let category = if (200..300).contains(&status) { "decode" } else { "http" };
                Err(http::diagnostic(category, stage, None, Some(status), Some(secrets.shown(&shown, budget)?)))
            }
        };
    }
    let body = kept.is_some().then_some(body);
    let parse = ParseContext { flags: &config.projected.model.flags, multi_gen: config.multi_gen(),
        extract_json: config.extract_json.as_ref(), http_error_prefix: &empty };
    let multiline = |texts: Vec<Text>| texts.into_iter().map(|text| output_secrets.output(text, budget)).collect::<Result<_, _>>()
        .map(Received::Lines);
    let finish = |reasons: Vec<Option<&Text>>| transport::finish_reasons(reasons, &output_secrets, budget);
    let outcome = read_buffered(&BufferedReply::Json { status, data: &data }, &parse, budget);
    match outcome {
        Ok(outcome) => match outcome.result {
            Buffered::Success(text) => Ok((Received::Text(output_secrets.output(text, budget)?), finish(outcome.finish.iter().map(Option::as_ref).collect())?)),
            Buffered::Multiline(texts) => Ok((multiline(texts)?, finish(outcome.finish.iter().map(Option::as_ref).collect())?)),
            Buffered::Fail(shown) => {
                let category = if outcome.failure.is_some_and(|failure| failure.category == FailureCategory::Http) { "http" } else { "decode" };
                Err(http::diagnostic(category, stage, None, Some(status), Some(secrets.shown(&shown, budget)?)))
            }
            Buffered::ToolCalls(_) => {
                drop(data);
                let (Some((session, mut machine)), Some(body)) = (kept, body) else { return Err(unsupported()) };
                let mut sender = ChatFollowUp { config, limits };
                match tool_driver::run_buffered(&mut machine, status, &body, session, &mut sender, context).await? {
                    LoopOutcome::Success(text) => Ok((Received::Text(output_secrets.output(text, budget)?), finish(machine.finish_reasons())?)),
                    LoopOutcome::Multiline(texts) => Ok((multiline(texts)?, finish(machine.finish_reasons())?)),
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

async fn tool_wire(spec: HttpRequestSpec, machine: &mut ChatToolLoop, config: &OpenAiConfig, context: &TransportContext) -> Result<HttpRequestSpec, Failure> {
    let mut wire = wire_request(spec, config);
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
            let wire = tool_wire(machine.spec().clone(), machine, self.config, context).await?;
            let opened = http::exchange(wire, self.limits, context, "native-generation-openai").await?;
            let status = opened.status;
            Ok((status, http::read_body_text(opened, self.limits, context).await?))
        })
    }
}

#[cfg(test)]
pub(super) async fn generate(messages: Vec<PromptMessage>, config: &OpenAiConfig, limits: TransportLimits,
    context: &TransportContext, sink: &mut dyn OutputSink) -> Outcome {
    generate_with_tools(messages, config, None, limits, context, sink).await
}

/// [`generate`] for a send whose listed tools `config` offers: the tool rounds of the reply run through `tools`.
pub(super) async fn generate_with_tools(messages: Vec<PromptMessage>, config: &OpenAiConfig, tools: Option<&mut ToolSession>,
    limits: TransportLimits, context: &TransportContext, sink: &mut dyn OutputSink) -> Outcome {
    let mut result = execute(messages, config, tools, limits, context).await;
    if let Err(Failure::Provider { category, stage, detail, message: Some(_), prefix, .. }) = &mut result {
        if !matches!(*detail, Some("multi-gen-tools" | "chat-template"))
            && (!config.is_responses() || *stage != Stage::BufferedJson || *category == "http" || *detail == Some("invalid-json")) {
            *prefix = Some(http::HTTP_ERROR_PREFIX);
        }
    }
    let mut delivery = Delivery::new(context, sink);
    let result = match result {
        Ok((reply, finish)) => {
            delivery.finished(finish);
            match reply {
                Received::Text(text) => delivery.publish_buffered(Value::Text(text), limits).await,
                Received::Lines(texts) => delivery.publish_multiline(MessageRole::Char, texts, limits).await,
            }
        }
        Err(failure) => Err(failure),
    };
    delivery.settle(result)
}

fn stream_failure(error: BuildError, stage: Stage, detail: &'static str, status: u16) -> Failure {
    match error {
        BuildError::Budget(error) => transport::at(stage, error),
        _ => http::diagnostic("decode", stage, Some(detail), Some(status), None),
    }
}

type StreamLoop = dyn ToolLoop + Send;

enum OpenAiStream<'a> {
    Chat(StreamSession),
    Responses(responses_stream::StreamSession),
    Tools(Box<StreamLoop>, &'a mut ToolSession),
}

enum RoundEnd<'a> {
    Complete(Option<Text>),
    FollowUp(ToolRound<'a>, Option<Text>),
}

struct ToolRound<'a> {
    machine: &'a mut StreamLoop,
    tools: &'a mut ToolSession,
    step: Step,
    status: u16,
}

// One read can yield several cumulative snapshots. Acknowledge each before asking for more data.
fn tool_snapshots(machine: &mut StreamLoop, reply: Reply<'_>, budget: &Budget) -> Result<(Step, Option<Text>), BuildError> {
    let mut step = machine.resume(reply, budget)?;
    let mut latest = None;
    while let Step::Show(text) = step {
        latest = Some(text);
        step = machine.resume(Reply::Ack, budget)?;
    }
    Ok((step, latest))
}

impl OpenAiStream<'_> {
    fn new(config: &OpenAiConfig, budget: &Budget) -> Result<Self, Failure> {
        let extract_json = config.extract_json.as_ref().map(|key| key.copy(budget)).transpose()
            .map_err(|error| transport::at(Stage::StreamJson, error))?;
        if config.is_responses() { return Ok(Self::Responses(responses_stream::StreamSession::new(extract_json))); }
        // With `multiGen` the choices accumulate by index and the reply is choice 0, as TS stores it.
        StreamSession::new(StreamContext { flags: config.projected.model.flags.clone(), multi_gen: config.multi_gen(), extract_json },
            SessionOptions { simplified_tool_use: false, deepseek_thinking_enabled: false }, budget).map(Self::Chat)
            .map_err(|error| transport::at(Stage::StreamJson, error))
    }

    /// Whether these bytes gave something to show, which [`Self::text`] builds.
    fn push(&mut self, bytes: &[u8], status: u16, budget: &Budget) -> Result<bool, Failure> {
        match self {
            Self::Chat(session) => session.push(bytes, budget),
            Self::Responses(session) => session.push(bytes, budget),
            Self::Tools(machine, _) => machine.read_chunk(bytes, budget),
        }.map_err(|error| stream_failure(error, Stage::StreamJson, "stream-reply", status))
    }

    fn text(&self, status: u16, budget: &Budget) -> Result<Text, Failure> {
        match self {
            Self::Chat(session) => session.snapshot(budget),
            Self::Responses(session) => session.snapshot(budget),
            Self::Tools(machine, _) => machine.stream_text(budget),
        }.map_err(|error| stream_failure(error, Stage::StreamJson, "stream-reply", status))
    }

    /// Why the model ended the answer, once the stream is over.
    fn finish_reasons(&self) -> Vec<Option<&Text>> {
        match self {
            Self::Chat(session) => vec![session.finish_reason()],
            Self::Responses(session) => vec![session.finish_reason()],
            Self::Tools(machine, _) => machine.finish_reasons(),
        }
    }

    fn finish(&mut self, secrets: &DiagnosticSecrets, status: u16, budget: &Budget) -> Result<RoundEnd<'_>, Failure> {
        let failed = |error| stream_failure(error, Stage::StreamJson, "stream-reply", status);
        let tools = || http::diagnostic("decode", Stage::StreamJson, Some("unsupported-reply"), Some(status), None);
        match self {
            Self::Chat(session) => {
                // The end of the body can complete one more event.
                let latest = session.end(budget).map_err(failed)?.then(|| session.snapshot(budget)).transpose().map_err(failed)?;
                match session.finish(budget).map_err(failed)? {
                    StreamEnd::Complete => Ok(RoundEnd::Complete(latest)),
                    StreamEnd::ToolRound(_) => Err(tools()),
                }
            }
            Self::Responses(session) => {
                let end = session.finish_latest(budget).map_err(failed)?;
                if end.decline.is_some() { return Err(tools()); }
                if !end.final_event { return Ok(RoundEnd::Complete(None)); }
                Ok(RoundEnd::Complete(end.snapshots.into_iter().last()))
            }
            Self::Tools(machine, session) => {
                let machine = machine.as_mut();
                let (step, latest) = tool_snapshots(machine, Reply::Ended, budget).map_err(failed)?;
                match step {
                    Step::Done(LoopOutcome::Closed) => Ok(RoundEnd::Complete(latest)),
                    Step::Done(LoopOutcome::Errored(message)) => Err(http::diagnostic("decode", Stage::StreamJson, Some("stream-reply"),
                        Some(status), Some(secrets.shown(&message, budget)?))),
                    _ => Ok(RoundEnd::FollowUp(ToolRound { machine, tools: session, step, status }, latest)),
                }
            }
        }
    }
}

async fn stream_follow_up(round: ToolRound<'_>, config: &OpenAiConfig, limits: TransportLimits, context: &TransportContext,
    secrets: &DiagnosticSecrets, output_secrets: &DiagnosticSecrets, delivery: &mut Delivery<'_>, latest: &mut Option<Text>)
    -> Result<Option<(http::OpenResponse, Option<Text>)>, Failure> {
    let ToolRound { machine, tools, mut step, mut status } = round;
    let budget = &context.budget;
    let mut effects = tool_driver::loop_budget(context)?;
    let invalid = || Failure::Type { stage: Stage::StreamJson, operation: "tool-loop" };
    loop {
        if context.cancel.is_cancelled() { return Err(Failure::Cancelled); }
        match tool_driver::advance(machine, step, tools, context, &mut effects, status).await? {
            Step::Show(prefix) => {
                // Responses publishes the tool marker before the follow-up is claimed, even if all attempts fail.
                delivery.stream_updated();
                publish_streamed(latest.insert(prefix), output_secrets, delivery, limits, budget, false).await?;
                step = machine.resume(Reply::Ack, budget)
                    .map_err(|error| stream_failure(error, Stage::StreamJson, "stream-reply", status))?;
                continue;
            }
            Step::Send => (),
            Step::Done(LoopOutcome::Closed) => return Ok(None),
            _ => return Err(invalid()),
        }
        // fetchNative receives JSON.stringify(body). A replacement affects only this exchange.
        let mut wire = wire_request(machine.spec().clone(), config);
        let label = if config.is_responses() { "openai_response_api_tool" } else { "openai_tool" };
        http::intercept(&mut wire, label, http::BodyForm::Text, context).await?;
        let opened = http::exchange_streamed(wire, limits, context, "native-generation-openai", config.local_idle).await?;
        status = opened.status;
        let content_type = opened.content_type(budget)?;
        let reply = Reply::Opened { status, content_type: content_type.as_ref() };
        // Chat publishes the prefix only after the follow-up stream was accepted.
        let (next, prefix) = tool_snapshots(machine, reply, budget)
            .map_err(|error| stream_failure(error, Stage::Headers, "stream-content-type", status))?;
        match next {
            Step::Read => return Ok(Some((opened, prefix))),
            Step::Send | Step::Alert(_) => step = next,
            Step::Done(LoopOutcome::Errored(message)) => return Err(http::diagnostic("decode", Stage::StreamJson,
                Some("stream-reply"), Some(status), Some(secrets.shown(&message, budget)?))),
            _ => return Err(invalid()),
        }
    }
}

/// The text to show, built from the reader when it is ahead.
fn latest_text<'a>(latest: &'a mut Option<Text>, session: &OpenAiStream<'_>, status: u16, budget: &Budget) -> Result<&'a Text, Failure> {
    let text = match latest.take() { Some(text) => text, None => session.text(status, budget)? };
    Ok(latest.insert(text))
}

async fn publish_streamed(text: &Text, secrets: &DiagnosticSecrets, delivery: &mut Delivery<'_>,
    limits: TransportLimits, budget: &Budget, terminal: bool) -> Result<(), Failure> {
    let text = text.copy(budget).map_err(|error| transport::at(Stage::Transform, error))?;
    let text = secrets.output(text, budget)?;
    delivery.publish_snapshot(Value::Text(text), limits, false, terminal).await
}

async fn execute_streamed(messages: Vec<PromptMessage>, config: &OpenAiConfig, tools: Option<&mut ToolSession>, limits: TransportLimits,
    context: &TransportContext, delivery: &mut Delivery<'_>, allow_retry: &mut bool) -> Result<(), Failure> {
    let budget = &context.budget;
    let mut built = build_for_send(messages, config, budget)?;
    let fetch_error = built.fetch_error;
    let secrets = config.secrets(&built.spec.headers, budget)?;
    let output_secrets = Arc::new(DiagnosticSecrets::new(OpenAiConfig::authorization(&built.spec.headers), budget)?);
    let (spec, mut machine) = if let Some(session) = tools {
        let spec = first_spec(&mut built);
        let mut machine: Box<StreamLoop> = if config.is_responses() {
            Box::new(responses_transport::machine(built, config, true, budget, &output_secrets)?)
        } else {
            let at = |error| transport::at(Stage::StreamJson, error);
            let empty = Text::from_str("", budget).map_err(at)?;
            let options = config.chat_loop_options(&empty, budget).map_err(at)?;
            let mut machine = ChatToolLoop::streaming(built, options, budget).map_err(at)?;
            machine.set_reply_filter(http::tool_reply_filter(&output_secrets));
            Box::new(machine)
        };
        if !matches!(machine.start().map_err(|error| build_failure(error, config, budget))?, Step::Send) {
            return Err(Failure::Type { stage: Stage::Request, operation: "tool-loop-start" });
        }
        (spec, Some((machine, session)))
    } else { (built.into_spec(), None) };
    let mut wire = wire_request(spec, config);
    let label = if config.is_responses() { "openai_response_api_streaming" } else { "openai_streaming" };
    http::intercept(&mut wire, label, http::BodyForm::Text, context).await?;
    http::fetch_refusal(fetch_error)?;
    let opened = http::exchange_streamed(wire, limits, context, "native-generation-openai", config.local_idle).await?;
    let mut status = opened.status;
    let content_type = opened.content_type(budget)?;
    let failed = |error| stream_failure(error, Stage::Headers, "stream-content-type", status);
    let accepted = if let Some((machine, _)) = &mut machine {
        match machine.resume(Reply::Opened { status, content_type: content_type.as_ref() }, budget).map_err(failed)? {
            Step::Read => true,
            Step::ReadBody => false,
            _ => return Err(Failure::Type { stage: Stage::Headers, operation: "tool-loop-open" }),
        }
    } else {
        !(config.is_responses() && content_type.is_none())
            && stream_start(status, content_type.as_ref(), budget).map_err(failed)? != StreamStart::Reject
    };
    if !accepted {
        drop(machine);
        let body = http::read_body_text(opened, limits, context).await?;
        let category = if status == 200 { "decode" } else { "http" };
        let message = secrets.shown(&body, budget)?;
        // Only a rejected response whose body was read successfully is returned for retry.
        *allow_retry = true;
        return Err(http::diagnostic(category, Stage::Headers, Some("stream-rejected"), Some(status), Some(message)));
    }

    delivery.stream_opened();
    let mut session = match machine {
        Some((machine, session)) => OpenAiStream::Tools(machine, session),
        None => OpenAiStream::new(config, budget)?,
    };
    // The text shown last or to show next. `None` until it is built, when the reader is ahead of it.
    let mut latest = Some(Text::from_str("", budget).map_err(|error| transport::at(Stage::StreamJson, error))?);
    let mut pending = false;
    let mut body = opened.into_body(limits.streamed(), context)?;
    let result = loop {
        transport::next_read(budget)?;
        let part = {
            let pull = body.pull(&context.cancel);
            tokio::pin!(pull);
            loop {
                let Some(ready) = pending.then(|| delivery.stream_ready()).flatten() else { break pull.await };
                tokio::select! { biased;
                    _ = ready => {
                        if delivery.stream_stopping() { break Err(DecodeError::Cancelled); }
                        publish_streamed(latest_text(&mut latest, &session, status, budget)?, &output_secrets, delivery, limits, budget, false).await?;
                        pending = delivery.stream_kept()?;
                    }
                    part = &mut pull => break part,
                }
            }
        };
        match part {
            Ok(Some(part)) => match session.push(part.bytes(), status, budget) {
                Ok(true) => latest = None,
                Ok(false) => continue,
                Err(error) => {
                    // The reader kept what came before the part it cannot read.
                    if pending { latest = None; }
                    break Err(error);
                }
            },
            Ok(None) => {
                drop(body);
                latest_text(&mut latest, &session, status, budget)?;
                match session.finish(&secrets, status, budget) {
                    Ok(RoundEnd::Complete(terminal)) => break Ok(terminal),
                    Ok(RoundEnd::FollowUp(round, terminal)) => {
                        // Flush even an unterminated final event before a tool can block or Stop can freeze the text.
                        if let Some(text) = terminal {
                            latest = Some(text);
                            delivery.stream_updated();
                            pending = true;
                        }
                        if let Some(text) = latest.as_ref().filter(|_| pending) {
                            publish_streamed(text, &output_secrets, delivery, limits, budget, false).await?;
                            pending = false;
                        }
                        let Some((next, prefix)) = stream_follow_up(round, config, limits, context, &secrets,
                            &output_secrets, delivery, &mut latest).await? else { break Ok(None) };
                        status = next.status;
                        body = next.into_body(limits.streamed(), context)?;
                        let Some(prefix) = prefix else { continue };
                        latest = Some(prefix);
                    }
                    Err(error) => break Err(error),
                }
            }
            Err(error) => {
                drop(body);
                break Err(http::read_failure(error.into(), status));
            }
        }
        delivery.stream_updated();
        pending = delivery.stream_ready_at().is_some();
        if !pending { publish_streamed(latest_text(&mut latest, &session, status, budget)?, &output_secrets, delivery, limits, budget, false).await?; }
    };
    if let Ok(terminal) = result {
        if terminal.is_some() { delivery.stream_updated(); }
        delivery.finished(transport::finish_reasons(session.finish_reasons(), &output_secrets, budget)?);
        // Responses emits an empty fallback on its first flush. Chat can close without emitting anything.
        if !delivery.has_stream_update() && !config.is_responses() {
            return delivery.publish_snapshot(Value::Undefined, limits, false, true).await;
        }
        if let Some(text) = terminal { latest = Some(text); }
        return publish_streamed(latest_text(&mut latest, &session, status, budget)?, &output_secrets, delivery, limits, budget, true).await;
    }
    if pending && !context.cancel.is_cancelled() {
        // What was received before the failure is kept, whatever that read cost.
        transport::next_read(budget)?;
        publish_streamed(latest_text(&mut latest, &session, status, budget)?, &output_secrets, delivery, limits, budget, false).await?;
    }
    result.map(|_| ())
}

#[cfg(test)]
pub(super) async fn generate_streamed(messages: Vec<PromptMessage>, config: &OpenAiConfig, limits: TransportLimits,
    context: &TransportContext, sink: &mut dyn OutputSink) -> (Outcome, bool) {
    generate_streamed_with_tools(messages, config, None, limits, context, sink).await
}

pub(super) async fn generate_streamed_with_tools(messages: Vec<PromptMessage>, config: &OpenAiConfig, tools: Option<&mut ToolSession>,
    limits: TransportLimits, context: &TransportContext, sink: &mut dyn OutputSink) -> (Outcome, bool) {
    let mut delivery = Delivery::new(context, sink);
    let mut allow_retry = false;
    let result = execute_streamed(messages, config, tools, limits, context, &mut delivery, &mut allow_retry).await;
    (delivery.settle(result), allow_retry)
}

pub(super) fn retryable(failure: &Failure) -> bool {
    matches!(failure, Failure::Provider { category: "network" | "http" | "decode", detail, .. }
        if *detail != Some("unsupported-reply"))
}

#[cfg(test)]
#[path = "openai_transport_tests.rs"]
pub(super) mod tests;
