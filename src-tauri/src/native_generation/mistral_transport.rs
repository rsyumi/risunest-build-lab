use super::{
    ollama_transport::{self as transport, Failure, Outcome, OutputSink, Stage, TransportContext, TransportLimits},
    provider_http::{self as http, BufferedResponse, DiagnosticSecrets},
    tool_records::ToolRecords,
};
use risunest_ir::{chat::PromptMessage, provider::{FailureCategory, ProviderCall}, Budget, Text};
use risunest_providers::{
    common::{built::BuiltRequest, owner::BufferedReply, reformat::reformat},
    mistral::{project::Projected, request::build_request, response::{read_buffered, MistralOutcome}, BuildError},
};

// The Mistral branch of `requestOpenAI` always sends the buffered request, whatever the streaming setting.
pub(super) struct MistralConfig {
    projected: Projected,
    retry_count: u32,
    tool_records: ToolRecords,
    mode: &'static str,
    #[cfg(test)]
    test_origin: Option<String>,
}

impl MistralConfig {
    pub(super) fn new(projected: Projected, retry_count: u32) -> Self {
        Self { projected, retry_count, tool_records: ToolRecords::default(), mode: "model", #[cfg(test)] test_origin: None }
    }

    pub(super) fn with_mode(mut self, mode: &'static str) -> Self { self.mode = mode; self }

    pub(super) fn with_tool_records(mut self, records: ToolRecords) -> Self {
        self.tool_records = records;
        self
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
        let messages = reformat(messages, &projected.descriptor.flags, &projected.system_replacement(), budget)?;
        let call = ProviderCall {
            model: projected.model_copy(budget)?, messages, sampling: Vec::new(), bias: Vec::new(), tools: Vec::new(),
            schema: None, stream: false, mode: Text::from_str(self.mode, budget)?,
        };
        let records = &self.tool_records;
        let built = build_request(&call, &projected.inputs(), &mut |marker| records.chat(marker, budget), budget)?;
        Ok(built)
    }

    // The `previewBody` result: the request `build` makes for these messages, as TS shows it instead of sending.
    pub(super) fn preview(&self, messages: Vec<PromptMessage>, budget: &Budget) -> Result<Text, Failure> {
        self.built(messages, budget).and_then(|built| built.preview(budget)).map_err(build_failure)
    }

    pub(super) fn build(&self, messages: Vec<PromptMessage>, budget: &Budget) -> Result<BuiltRequest, BuildError> {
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

fn build_failure(error: BuildError) -> Failure {
    match error {
        BuildError::Unsupported(name) => http::diagnostic("unsupported", Stage::Request, Some(name), None, None),
        BuildError::Thrown(message) => http::diagnostic("type", Stage::Request, Some("thrown"), None, Some(message.units().collect())),
        BuildError::Fail(_) => Failure::Type { stage: Stage::Request, operation: "mistral-request" },
        BuildError::Budget(error) => transport::at(Stage::Request, error),
    }
}

async fn execute(messages: Vec<PromptMessage>, config: &MistralConfig, limits: TransportLimits, context: &TransportContext)
    -> Result<(Text, Vec<Option<String>>), Failure> {
    let budget = &context.budget;
    let mut built = config.build(messages, budget).map_err(build_failure)?;
    http::global_fetch_url_refusal(&built)?;
    let credential = config.projected.credential().and_then(Text::as_unicode);
    let secrets = DiagnosticSecrets::for_credential(credential, budget)?;
    http::intercept(&mut built.spec, "mistral", http::BodyForm::Object, context).await?;
    http::fetch_refusal(built.fetch_error)?;
    let opened = http::exchange(built.into_spec(), limits, context, "native-generation-mistral").await?;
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
            MistralOutcome::Success(text) => {
                let secrets = DiagnosticSecrets::for_output_credential(credential.unwrap_or(""), budget)?;
                Ok((secrets.output(text, budget)?, transport::finish_reasons([outcome.finish.as_ref()], &secrets, budget)?))
            }
            MistralOutcome::Fail(text) => {
                let category = if outcome.failure.is_some_and(|failure| failure.category == FailureCategory::Http) { "http" } else { "decode" };
                Err(http::diagnostic(category, stage, None, Some(status), Some(secrets.shown(&text, budget)?)))
            }
        },
        Err(BuildError::Budget(error)) => Err(at(error)),
        // A reply content that is not text, or a null error body, which TS would not retry.
        Err(_) => Err(http::diagnostic("decode", stage, Some("unsupported-reply"), Some(status), None)),
    }
}

pub(super) async fn generate(messages: Vec<PromptMessage>, config: &MistralConfig, limits: TransportLimits,
    context: &TransportContext, sink: &mut dyn OutputSink) -> Outcome {
    let mut result = execute(messages, config, limits, context).await;
    // Every `fail` result of the Mistral branch starts with `language.errors.httpError`.
    if let Err(Failure::Provider { message: Some(_), prefix, .. }) = &mut result {
        *prefix = Some(http::HTTP_ERROR_PREFIX);
    }
    transport::deliver_finished(result, limits, context, sink).await
}
