use super::{
    ollama_transport::{self as transport, Failure, Outcome, OutputSink, Stage, TransportContext, TransportLimits},
    provider_http::{self as http, BufferedResponse, DiagnosticSecrets},
};
use risunest_ir::{chat::PromptMessage, provider::{FailureCategory, ProviderCall}, Budget, Text};
use risunest_providers::{
    cohere::{project::Projected, request::build_request, response::{read_buffered, CohereOutcome}, BuildError},
    common::{built::BuiltRequest, owner::BufferedReply, reformat::reformat},
};

// `requestCohere` always sends the buffered request, whatever the streaming setting.
pub(super) struct CohereConfig {
    projected: Projected,
    retry_count: u32,
    #[cfg(test)]
    test_origin: Option<String>,
}

impl CohereConfig {
    pub(super) fn new(projected: Projected, retry_count: u32) -> Self {
        Self { projected, retry_count, #[cfg(test)] test_origin: None }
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

    fn secrets(&self, budget: &Budget) -> Result<DiagnosticSecrets, Failure> {
        DiagnosticSecrets::for_credential(self.projected.credential().and_then(Text::as_unicode), budget)
    }

    fn built(&self, messages: Vec<PromptMessage>, budget: &Budget) -> Result<BuiltRequest, BuildError> {
        let projected = &self.projected;
        let messages = reformat(messages, &projected.descriptor.flags, &projected.system_replacement(), budget)?;
        let call = ProviderCall {
            model: projected.model_copy(budget)?, messages, sampling: Vec::new(), bias: Vec::new(), tools: Vec::new(),
            schema: None, stream: false, mode: projected.mode.copy(budget)?,
        };
        build_request(&call, &projected.inputs(), budget)
    }

    // The `previewBody` result: the request `build` makes for these messages, as TS shows it instead of sending.
    pub(super) fn preview(&self, messages: Vec<PromptMessage>, budget: &Budget) -> Result<Text, Failure> {
        self.built(messages, budget).and_then(|built| built.preview(budget)).map_err(|error| build_failure(error, self, budget))
    }

    fn build(&self, messages: Vec<PromptMessage>, budget: &Budget) -> Result<BuiltRequest, BuildError> {
        let built = self.built(messages, budget)?;
        #[cfg(test)]
        let built = match &self.test_origin {
            Some(origin) if built.fetch_error.is_none() => {
                let mut built = built;
                let sent = reqwest::Url::parse(&built.spec.url).expect("request URL").origin().ascii_serialization();
                let path = built.spec.url.strip_prefix(&sent).expect("request origin").to_owned();
                built.spec.url = format!("{origin}{path}");
                built
            }
            _ => built,
        };
        Ok(built)
    }
}

fn build_failure(error: BuildError, config: &CohereConfig, budget: &Budget) -> Failure {
    let (category, detail, text) = match error {
        // `requestChatData` retries this `fail` result as it retries a failed reply.
        BuildError::Fail(text) => ("decode", "request-rejected", text),
        BuildError::Thrown(text) => ("type", "cohere-request", text),
        BuildError::Unsupported(name) => return http::diagnostic("unsupported", Stage::Request, Some(name), None, None),
        BuildError::Budget(error) => return transport::at(Stage::Request, error),
    };
    match config.secrets(budget).and_then(|secrets| secrets.shown(&text, budget)) {
        Ok(message) => http::diagnostic(category, Stage::Request, Some(detail), None, Some(message)),
        Err(failure) => failure,
    }
}

async fn execute(messages: Vec<PromptMessage>, config: &CohereConfig, limits: TransportLimits, context: &TransportContext) -> Result<Text, Failure> {
    let budget = &context.budget;
    let built = config.build(messages, budget).map_err(|error| build_failure(error, config, budget))?;
    let credential = config.projected.credential().and_then(Text::as_unicode);
    let secrets = config.secrets(budget)?;
    http::fetch_refusal(built.fetch_error)?;
    let opened = http::exchange(built.spec, limits, context, "native-generation-cohere").await?;
    let (status, data) = match http::read_buffered(opened, limits, context).await? {
        BufferedResponse::Json { status, data } => (status, data),
        BufferedResponse::NotJson { status, body } => return Err(secrets.invalid_json(status, &body, budget)?),
    };
    let stage = Stage::BufferedJson;
    let outcome = read_buffered(&BufferedReply::Json { status, data: &data }, budget);
    drop(data);
    match outcome {
        Ok(outcome) => match outcome.result {
            CohereOutcome::Success(text) => DiagnosticSecrets::for_output_credential(credential.unwrap_or(""), budget)?.output(text, budget),
            // `JSON.stringify(res.data)`, shown as it is.
            CohereOutcome::Fail(text) => {
                let category = if outcome.failure.is_some_and(|failure| failure.category == FailureCategory::Http) { "http" } else { "decode" };
                Err(http::diagnostic(category, stage, None, Some(status), Some(secrets.shown(&text, budget)?)))
            }
        },
        Err(BuildError::Budget(error)) => Err(transport::at(stage, error)),
        // A truthy `text` that is not a string, which TS would return as the reply.
        Err(_) => Err(http::diagnostic("decode", stage, Some("unsupported-reply"), Some(status), None)),
    }
}

pub(super) async fn generate(messages: Vec<PromptMessage>, config: &CohereConfig, limits: TransportLimits,
    context: &TransportContext, sink: &mut dyn OutputSink) -> Outcome {
    let result = execute(messages, config, limits, context).await;
    http::deliver(result, limits, context, sink).await
}
