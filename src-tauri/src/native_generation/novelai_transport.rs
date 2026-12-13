use super::{
    profile::TextOptions,
    ollama_transport::{self as transport, Failure, Outcome, OutputSink, Stage, TransportContext, TransportLimits},
    provider_http::{self as http, BufferedResponse, DiagnosticSecrets},
};
use risunest_ir::{chat::PromptMessage, provider::{FailureCategory, HttpRequestSpec, ProviderCall}, Budget, Text};
use risunest_providers::{
    common::{built::BuiltRequest, owner::BufferedReply, reformat::reformat, BuildError},
    novelai::{build_request, project::Projected, read_buffered, NovelAiOutcome, ReplyContext, PREVIEW_RESULT},
};

// `requestNovelAI` sends one buffered request, whatever the streaming setting. The reply is cut at the speaker names of
// the selected character and the user, which the send captured.
pub(super) struct NovelAiConfig {
    projected: Projected,
    retry_count: u32,
    options: TextOptions,
    char_name: String,
    user_name: String,
    #[cfg(test)]
    test_origin: Option<String>,
}

// The request and what the reply reader needs from its build.
struct Built {
    spec: HttpRequestSpec,
    formated: Vec<PromptMessage>,
    char_name: Text,
    user_name: Text,
}

impl NovelAiConfig {
    pub(super) fn new(projected: Projected, options: TextOptions, retry_count: u32, char_name: String, user_name: String) -> Self {
        Self { projected, options, retry_count, char_name, user_name, #[cfg(test)] test_origin: None }
    }

    pub(super) fn retained_name_bytes(&self) -> usize { self.char_name.len() + self.user_name.len() }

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

    fn built(&self, messages: Vec<PromptMessage>, budget: &Budget) -> Result<Built, BuildError> {
        let projected = &self.projected;
        let call = ProviderCall {
            model: projected.model_copy(budget)?, messages, sampling: Vec::new(), bias: Vec::new(), tools: Vec::new(),
            schema: None, stream: false, mode: Text::from_str(self.options.mode, budget)?,
        };
        let (char_name, user_name) = (Text::from_str(&self.char_name, budget)?, Text::from_str(&self.user_name, budget)?);
        let mut inputs = projected.inputs(&char_name, &user_name);
        if let Some(max_tokens) = self.options.max_tokens { inputs.max_tokens = max_tokens; }
        if let Some(temperature) = self.options.temperature { inputs.temperature = temperature; }
        let request: BuiltRequest = build_request(&call, &inputs, budget)?;
        Ok(Built { spec: request.spec, formated: call.messages, char_name, user_name })
    }

    // The request the stored settings make, built once at capture so that a setting the request cannot hold refuses
    // before the send.
    pub(super) fn check(&self, budget: &Budget) -> Result<(), BuildError> { self.built(Vec::new(), budget).map(drop) }

    // The `previewBody` result, which TS returns after it writes the prompt and before it sends.
    pub(super) fn preview(&self, budget: &Budget) -> Result<Text, Failure> {
        Text::from_str(PREVIEW_RESULT, budget).map_err(|error| transport::at(Stage::Request, error))
    }

    fn build(&self, messages: Vec<PromptMessage>, budget: &Budget) -> Result<Built, BuildError> {
        let projected = &self.projected;
        let messages = reformat(messages, &projected.descriptor.flags, &projected.system_replacement(), budget)?;
        let built = self.built(messages, budget)?;
        #[cfg(test)]
        let built = if let Some(origin) = &self.test_origin {
            let spec = built.spec;
            let sent = reqwest::Url::parse(&spec.url).expect("request URL").origin().ascii_serialization();
            assert_eq!(sent, if self.projected.ai_model.equals_ascii(b"novelai_kayra") { "https://text.novelai.net" } else { "https://api.novelai.net" });
            let path = spec.url.strip_prefix(&sent).expect("request origin").to_owned();
            Built { spec: HttpRequestSpec { url: format!("{origin}{path}"), ..spec }, ..built }
        } else { built };
        Ok(built)
    }
}

fn build_failure(error: BuildError) -> Failure {
    match error {
        BuildError::Unsupported(name) => http::diagnostic("unsupported", Stage::Request, Some(name), None, None),
        BuildError::Fail(_) | BuildError::Thrown(_) => Failure::Type { stage: Stage::Request, operation: "novelai-request" },
        BuildError::Budget(error) => transport::at(Stage::Request, error),
    }
}

async fn execute(messages: Vec<PromptMessage>, config: &NovelAiConfig, limits: TransportLimits, context: &TransportContext)
    -> Result<Text, Failure> {
    let budget = &context.budget;
    let Built { spec, formated, char_name, user_name } = config.build(messages, budget).map_err(build_failure)?;
    let credential = config.projected.credential().and_then(Text::as_unicode);
    let secrets = DiagnosticSecrets::for_credential(credential, budget)?;
    let opened = http::exchange(spec, limits, context, "native-generation-novelai").await?;
    let (status, data) = match http::read_buffered(opened, limits, context).await? {
        BufferedResponse::Json { status, data } => (status, data),
        BufferedResponse::NotJson { status, body } => return Err(secrets.invalid_json(status, &body, budget)?),
    };
    let stage = Stage::BufferedJson;
    let at = |error| transport::at(stage, error);
    let empty = Text::from_str("", budget).map_err(at)?;
    let reply = ReplyContext { http_error: &empty, formated: &formated, char_name: &char_name, user_name: &user_name };
    let outcome = read_buffered(&BufferedReply::Json { status, data: &data }, &reply, budget);
    drop(data);
    match outcome {
        Ok(outcome) => match outcome.result {
            NovelAiOutcome::Success(text) => DiagnosticSecrets::for_output_credential(credential.unwrap_or(""), budget)?.output(text, budget),
            NovelAiOutcome::Fail(text) => {
                let category = if outcome.failure.is_some_and(|failure| failure.category == FailureCategory::Http) { "http" } else { "decode" };
                Err(http::diagnostic(category, stage, None, Some(status), Some(secrets.shown(&text, budget)?)))
            }
        },
        Err(BuildError::Budget(error)) => Err(at(error)),
        // An `output` that is not text, or a null reply, which TS throws for and does not retry.
        Err(_) => Err(http::diagnostic("decode", stage, Some("unsupported-reply"), Some(status), None)),
    }
}

pub(super) async fn generate(messages: Vec<PromptMessage>, config: &NovelAiConfig, limits: TransportLimits,
    context: &TransportContext, sink: &mut dyn OutputSink) -> Outcome {
    let mut result = execute(messages, config, limits, context).await;
    // Every `fail` result of `requestNovelAI` starts with `language.errors.httpError`.
    if let Err(Failure::Provider { message: Some(_), prefix, .. }) = &mut result {
        *prefix = Some(http::HTTP_ERROR_PREFIX);
    }
    http::deliver(result, limits, context, sink).await
}
