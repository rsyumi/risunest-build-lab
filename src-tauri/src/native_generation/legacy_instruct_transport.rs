use super::{
    profile::TextOptions,
    ollama_transport::{self as transport, Failure, Outcome, OutputSink, Stage, TransportContext, TransportLimits},
    provider_http::{self as http, BufferedResponse, DiagnosticSecrets},
};
use risunest_ir::{chat::PromptMessage, provider::{FailureCategory, HttpRequestSpec, ProviderCall}, Budget, Text};
use risunest_providers::{
    common::{built::BuiltRequest, owner::BufferedReply, reformat::reformat, BuildError},
    legacy_instruct::{build_request, project::Projected, read_buffered, LegacyInstructOutcome, PREVIEW_RESULT},
};

// `requestOpenAILegacyInstruct` sends one buffered request, whatever the streaming setting.
pub(super) struct LegacyInstructConfig {
    projected: Projected,
    retry_count: u32,
    options: TextOptions,
    #[cfg(test)]
    test_origin: Option<String>,
}

impl LegacyInstructConfig {
    pub(super) fn new(projected: Projected, options: TextOptions, retry_count: u32) -> Self {
        Self { projected, options, retry_count, #[cfg(test)] test_origin: None }
    }

    pub(super) fn retry_count(&self) -> u32 { self.retry_count }

    pub(super) fn model_label(&self) -> String {
        let label = &self.projected.label;
        label.as_unicode().map(str::to_owned).unwrap_or_else(|| String::from_utf16_lossy(&label.units().collect::<Vec<_>>()))
    }

    #[cfg(test)]
    pub(super) fn set_test_origin(&mut self, origin: &str) {
        let url = reqwest::Url::parse(origin).unwrap();
        assert_eq!((url.scheme(), url.host_str()), ("http", Some("127.0.0.1")));
        self.test_origin = Some(url.origin().ascii_serialization());
    }

    fn built(&self, messages: Vec<PromptMessage>, budget: &Budget) -> Result<BuiltRequest, BuildError> {
        let projected = &self.projected;
        let call = ProviderCall {
            model: projected.model_copy(budget)?, messages, sampling: Vec::new(), bias: Vec::new(), tools: Vec::new(),
            schema: None, stream: false, mode: Text::from_str(self.options.mode, budget)?,
        };
        let mut inputs = projected.inputs();
        if let Some(max_tokens) = self.options.max_tokens { inputs.max_tokens = max_tokens; }
        if let Some(temperature) = self.options.temperature { inputs.temperature = temperature; }
        build_request(&call, &inputs, budget)
    }

    // The `previewBody` result, which TS returns before it sends.
    pub(super) fn preview(&self, budget: &Budget) -> Result<Text, Failure> {
        Text::from_str(PREVIEW_RESULT, budget).map_err(|error| transport::at(Stage::Request, error))
    }

    fn build(&self, messages: Vec<PromptMessage>, budget: &Budget) -> Result<HttpRequestSpec, BuildError> {
        let projected = &self.projected;
        let messages = reformat(messages, &projected.descriptor.flags, &projected.system_replacement(), budget)?;
        let spec = self.built(messages, budget)?.spec;
        #[cfg(test)]
        let spec = if let Some(origin) = &self.test_origin {
            let sent = reqwest::Url::parse(&spec.url).expect("request URL").origin().ascii_serialization();
            assert_eq!(sent, "https://api.openai.com");
            let path = spec.url.strip_prefix(&sent).expect("request origin").to_owned();
            HttpRequestSpec { url: format!("{origin}{path}"), ..spec }
        } else { spec };
        Ok(spec)
    }
}

fn build_failure(error: BuildError) -> Failure {
    match error {
        BuildError::Unsupported(name) => http::diagnostic("unsupported", Stage::Request, Some(name), None, None),
        BuildError::Thrown(message) => http::diagnostic("type", Stage::Request, Some("thrown"), None, Some(message.units().collect())),
        BuildError::Fail(_) => Failure::Type { stage: Stage::Request, operation: "legacy-instruct-request" },
        BuildError::Budget(error) => transport::at(Stage::Request, error),
    }
}

async fn execute(messages: Vec<PromptMessage>, config: &LegacyInstructConfig, limits: TransportLimits, context: &TransportContext)
    -> Result<(Text, Vec<Option<String>>), Failure> {
    let budget = &context.budget;
    let spec = config.build(messages, budget).map_err(build_failure)?;
    let credential = config.projected.credential().and_then(Text::as_unicode);
    let secrets = DiagnosticSecrets::for_credential(credential, budget)?;
    let opened = http::exchange(spec, limits, context, "native-generation-legacy-instruct").await?;
    let (status, data) = match http::read_buffered(opened, limits, context).await? {
        BufferedResponse::Json { status, data } => (status, data),
        BufferedResponse::NotJson { status, body } => return Err(secrets.invalid_json(status, &body, budget)?),
    };
    let stage = Stage::BufferedJson;
    let at = |error| transport::at(stage, error);
    let empty = Text::from_str("", budget).map_err(at)?;
    let outcome = read_buffered(&BufferedReply::Json { status, data: &data }, &empty, budget);
    drop(data);
    match outcome {
        Ok(outcome) => match outcome.result {
            LegacyInstructOutcome::Success(text) => {
                let secrets = DiagnosticSecrets::for_output_credential(credential.unwrap_or(""), budget)?;
                Ok((secrets.output(text, budget)?, transport::finish_reasons([outcome.finish.as_ref()], &secrets, budget)?))
            }
            LegacyInstructOutcome::Fail(text) => {
                let category = if outcome.failure.is_some_and(|failure| failure.category == FailureCategory::Http) { "http" } else { "decode" };
                Err(http::diagnostic(category, stage, None, Some(status), Some(secrets.shown(&text, budget)?)))
            }
        },
        Err(BuildError::Budget(error)) => Err(at(error)),
        // A reply without `choices[0].text` as text, which TS throws for and does not retry.
        Err(_) => Err(http::diagnostic("decode", stage, Some("unsupported-reply"), Some(status), None)),
    }
}

pub(super) async fn generate(messages: Vec<PromptMessage>, config: &LegacyInstructConfig, limits: TransportLimits,
    context: &TransportContext, sink: &mut dyn OutputSink) -> Outcome {
    let mut result = execute(messages, config, limits, context).await;
    // Every `fail` result of `requestOpenAILegacyInstruct` starts with `language.errors.httpError`.
    if let Err(Failure::Provider { message: Some(_), prefix, .. }) = &mut result {
        *prefix = Some(http::HTTP_ERROR_PREFIX);
    }
    transport::deliver_finished(result, limits, context, sink).await
}
