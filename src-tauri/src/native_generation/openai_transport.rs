use super::{
    ollama_transport::{self as transport, Failure, Outcome, OutputSink, Stage, TransportContext, TransportLimits},
    provider_http::{self as http, BufferedResponse, DiagnosticSecrets},
};
use risunest_ir::{chat::PromptMessage, json, provider::{FailureCategory, ProviderCall}, Budget, Text};
use risunest_providers::openai_compatible::{
    owner::{read_buffered, BufferedReply},
    project::Projected,
    reformat::reformat,
    request::{build_request, BuiltRequest},
    response::{Buffered, ParseContext},
    BuildError,
};

pub(super) struct OpenAiConfig {
    projected: Projected,
    retry_count: u32,
}

impl std::fmt::Debug for OpenAiConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("OpenAiConfig").field("retry_count", &self.retry_count).finish_non_exhaustive()
    }
}

impl OpenAiConfig {
    pub(super) fn new(projected: Projected, retry_count: u32) -> Self { Self { projected, retry_count } }

    pub(super) fn retry_count(&self) -> u32 { self.retry_count }

    pub(super) fn model_label(&self) -> String {
        let label = &self.projected.label;
        label.as_unicode().map(str::to_owned).unwrap_or_else(|| String::from_utf16_lossy(&label.units().collect::<Vec<_>>()))
    }

    fn secrets(&self, built_headers: &[(String, String)], budget: &Budget) -> Result<DiagnosticSecrets, Failure> {
        let projected = &self.projected;
        let headers = projected.settings.additional_params.iter().filter_map(|(name, value)| {
            name.as_unicode()?.strip_prefix("header::")?;
            value.as_unicode()
        });
        let key = projected.key.as_ref().and_then(Text::as_unicode);
        let authorization = built_headers.iter().filter(|(name, _)| name.eq_ignore_ascii_case("Authorization"))
            .map(|(_, value)| {
                let value = http::header_value(value);
                match value.split_once([' ', '\t']) {
                    Some((scheme, token)) if scheme.eq_ignore_ascii_case("bearer") => http::header_value(token),
                    _ => value,
                }
            });
        let headers = headers.flat_map(|value| std::iter::once(value)
            .chain(Some(http::header_value(value)).filter(|trimmed| *trimmed != value)));
        DiagnosticSecrets::new(key.into_iter().chain(authorization).chain(headers), budget)
    }
}

fn build(messages: Vec<PromptMessage>, config: &OpenAiConfig, budget: &Budget) -> Result<BuiltRequest, BuildError> {
    let projected = &config.projected;
    let messages = reformat(messages, &projected.model.flags, &projected.settings, budget)?;
    let call = ProviderCall {
        model: projected.model_copy(budget)?, messages, sampling: projected.sampling_copy(budget)?,
        bias: Vec::new(), tools: Vec::new(), schema: None, stream: false, mode: Text::from_str("model", budget)?,
    };
    build_request(&call, &projected.inputs(&[], false), &mut |_| Ok(None), budget)
}

pub(super) fn dry_check(mut messages: Vec<PromptMessage>, config: &OpenAiConfig) -> Result<(), super::inputs::PreparationError> {
    use super::profile::build_error;
    let limits = super::owner::OwnerLimits::production();
    let budget = Budget::new(limits.compat, std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)))
        .map_err(|error| build_error(error.into()))?;
    super::prepare::unescape_messages(&mut messages, &budget).map_err(|error| build_error(error.into()))?;
    let request = build(messages, config, &budget).map_err(build_error)?;
    if request.spec.body.len() > limits.transport.max_request_bytes || request.spec.url.len() > limits.transport.max_url_bytes {
        return Err(super::inputs::unsupported("requestBudget"));
    }
    Ok(())
}

fn build_failure(failure: BuildError) -> Failure {
    match failure {
        BuildError::Unsupported(name) => http::diagnostic("unsupported", Stage::Request, Some(name), None, None),
        BuildError::Fail(_) | BuildError::Thrown(_) => Failure::Type { stage: Stage::Request, operation: "openai-request" },
        BuildError::Budget(error) => transport::at(Stage::Request, error),
    }
}

async fn execute(messages: Vec<PromptMessage>, config: &OpenAiConfig, limits: TransportLimits, context: &TransportContext) -> Result<Text, Failure> {
    let budget = &context.budget;
    let built = build(messages, config, budget).map_err(build_failure)?;
    let secrets = config.secrets(&built.spec.headers, budget)?;
    let opened = http::exchange(built.spec, limits, context, "native-generation-openai").await?;
    let (status, data) = match http::read_buffered(opened, limits, context).await? {
        BufferedResponse::Json { status, data } => (status, data),
        BufferedResponse::NotJson { status, body } => return Err(secrets.invalid_json(status, &body, budget)?),
    };
    let stage = Stage::BufferedJson;
    let at = |error| transport::at(stage, error);
    let empty = Text::from_str("", budget).map_err(at)?;
    let parse = ParseContext { flags: &config.projected.model.flags, multi_gen: false, extract_json: None, http_error_prefix: &empty };
    let outcome = read_buffered(&BufferedReply::Json { status, data: &data }, &parse, budget);
    let unsupported = || http::diagnostic("decode", stage, Some("unsupported-reply"), Some(status), None);
    match outcome {
        Ok(outcome) => match outcome.result {
            Buffered::Success(text) => Ok(text),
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
    if let Err(Failure::Provider { message: Some(_), prefix, .. }) = &mut result { *prefix = Some(http::HTTP_ERROR_PREFIX); }
    http::deliver(result, limits, context, sink).await
}

pub(super) fn retryable(failure: &Failure) -> bool {
    matches!(failure, Failure::Provider { category: "network" | "http" | "decode", detail, .. }
        if *detail != Some("unsupported-reply"))
}

#[cfg(test)]
#[path = "openai_transport_tests.rs"]
pub(super) mod tests;
