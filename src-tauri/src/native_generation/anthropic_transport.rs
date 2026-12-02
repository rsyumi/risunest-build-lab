use super::{
    ollama_transport::{self as transport, Failure, Outcome, OutputSink, Stage, TransportContext, TransportLimits},
    provider_http::{self as http, BufferedResponse, DiagnosticSecrets},
};
use risunest_ir::{chat::PromptMessage, provider::{FailureCategory, ProviderCall}, Budget, Text};
use risunest_providers::{
    anthropic::{
        owner::{read_buffered, BufferedReply},
        project::Projected,
        request::{build_request, BuiltRequest},
        response::{Buffered, ParseContext},
        BuildError,
    },
    common::{attempts::AttemptRule, reformat::reformat},
};

pub(super) struct AnthropicConfig {
    projected: Projected,
    #[cfg(test)]
    direct_url: Option<String>,
}

impl std::fmt::Debug for AnthropicConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("AnthropicConfig").finish_non_exhaustive()
    }
}

impl AnthropicConfig {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn new(mut projected: Projected) -> Self {
        projected.settings.use_plain_fetch = false;
        Self { projected, #[cfg(test)] direct_url: None }
    }

    pub(super) fn attempt_rule(&self) -> AttemptRule { self.projected.attempts }

    pub(super) fn model_label(&self) -> String {
        let label = &self.projected.label;
        label.as_unicode().map(str::to_owned).unwrap_or_else(|| String::from_utf16_lossy(&label.units().collect::<Vec<_>>()))
    }

    #[cfg(test)]
    pub(super) fn at_direct_test_url(mut self, url: String) -> Self {
        self.direct_url = Some(url);
        self
    }

    fn key(&self) -> impl Iterator<Item = &str> {
        self.projected.key.as_ref().and_then(Text::as_unicode).into_iter().flat_map(raw_and_trimmed)
    }

    fn custom_headers(&self) -> impl Iterator<Item = (&str, &str)> {
        self.projected.settings.additional_params.iter().filter_map(|(name, value)| {
            Some((name.as_unicode()?.strip_prefix("header::")?, value.as_unicode()?))
        })
    }

    fn secrets(&self, budget: &Budget) -> Result<DiagnosticSecrets, Failure> {
        DiagnosticSecrets::new(self.key().chain(self.custom_headers().flat_map(|(_, value)| raw_and_trimmed(value))), budget)
    }

    fn reply_keys(&self, headers: &[(String, String)], budget: &Budget) -> Result<DiagnosticSecrets, Failure> {
        let missing = if self.projected.key.is_none() {
            self.projected.http_inputs().key.and_then(Text::as_unicode)
        } else { None };
        let sent = headers.iter().filter_map(|(name, value)| {
            (name.eq_ignore_ascii_case("x-api-key") && missing != Some(value.as_str())).then_some(value.as_str())
        });
        DiagnosticSecrets::new(sent.flat_map(raw_and_trimmed), budget)
    }
}

fn raw_and_trimmed(value: &str) -> impl Iterator<Item = &str> {
    let trimmed = http::header_value(value);
    std::iter::once(value).chain((trimmed != value).then_some(trimmed))
}

fn build(messages: Vec<PromptMessage>, config: &AnthropicConfig, budget: &Budget) -> Result<BuiltRequest, BuildError> {
    let projected = &config.projected;
    let messages = reformat(messages, &projected.descriptor.flags, &projected.system_replacement(), budget)?;
    let call = ProviderCall {
        model: projected.model_copy(budget)?, messages, sampling: projected.sampling_copy(budget)?,
        bias: Vec::new(), tools: Vec::new(), schema: None, stream: false, mode: Text::from_str("model", budget)?,
    };
    let request = build_request(&call, &projected.http_inputs(), &mut |_| Ok(None), budget)?;
    #[cfg(test)]
    let request = if let Some(url) = &config.direct_url {
        let mut request = request;
        assert_eq!(request.spec.url, "https://api.anthropic.com/v1/messages");
        request.spec.url = url.clone();
        request
    } else { request };
    Ok(request)
}

fn build_failure(error: BuildError, config: &AnthropicConfig, budget: &Budget) -> Failure {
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

async fn execute(messages: Vec<PromptMessage>, config: &AnthropicConfig, limits: TransportLimits, context: &TransportContext,
    overloaded: &mut bool) -> Result<Text, Failure> {
    let budget = &context.budget;
    let built = build(messages, config, budget).map_err(|error| build_failure(error, config, budget))?;
    let reply_keys = config.reply_keys(&built.spec.headers, budget)?;
    let opened = http::exchange(built.spec, limits, context, "native-generation-anthropic").await?;
    let stage = Stage::BufferedJson;
    let at = |error| transport::at(stage, error);
    let (status, data) = match http::read_buffered(opened, limits, context).await? {
        BufferedResponse::Json { status, data } => (status, data),
        BufferedResponse::NotJson { status, .. } => {
            let message = format!("HTTP {status} returned invalid JSON").encode_utf16().collect();
            return Err(http::diagnostic("decode", stage, Some("invalid-json"), Some(status), Some(message)));
        }
    };
    let empty = Text::from_str("", budget).map_err(at)?;
    let parse = ParseContext { extract_json: None, additional_output: &empty, bedrock: false };
    let outcome = read_buffered(&BufferedReply::Json { status, data: &data }, &parse, budget);
    drop(data);
    match outcome {
        Ok(outcome) => match outcome.result {
            Buffered::Success(text) => reply_keys.output(text, budget),
            Buffered::Fail { text, server_error } => {
                *overloaded = server_error;
                let category = if outcome.failure.is_some_and(|failure| failure.category == FailureCategory::Http) { "http" } else { "decode" };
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
    let mut overloaded = false;
    let result = execute(messages, config, limits, context, &mut overloaded).await;
    (http::deliver(result, limits, context, sink).await, overloaded)
}

pub(super) fn retryable(failure: &Failure) -> bool {
    matches!(failure, Failure::Provider { category: "network" | "http" | "decode", detail, .. }
        if !matches!(detail, Some("unsupported-reply" | "unexpected-tool-use")))
}

#[cfg(test)]
#[path = "anthropic_transport_tests.rs"]
pub(super) mod tests;
