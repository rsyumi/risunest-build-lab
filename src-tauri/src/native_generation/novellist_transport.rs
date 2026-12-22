use super::{
    ollama_transport::{self as transport, Delivery, Failure, Outcome, OutputSink, Stage, TransportContext, TransportLimits},
    provider_http::{self as http, BufferedResponse, DiagnosticSecrets},
};
use risunest_ir::{chat::{MessageRole, PromptMessage}, json, provider::{FailureCategory, ProviderCall}, Budget, Text, Value};
use risunest_providers::{
    common::{built::BuiltRequest, owner::BufferedReply, reformat::reformat, BuildError},
    novellist::{build_request, project::Projected, read_buffered, NovelListOutcome, ReplyContext, Speaker},
};

pub(super) struct NovelListConfig {
    projected: Projected,
    bias: Vec<(Text, f64)>,
    retry_count: u32,
    char_name: String,
    user_name: String,
    continuing: bool,
    #[cfg(test)]
    test_origin: Option<String>,
}

// The reply parser needs the same speaker names and reformatted messages as the AIN prompt.
struct Built {
    request: BuiltRequest,
    formated: Vec<PromptMessage>,
    char_name: Text,
    user_name: Text,
}

impl NovelListConfig {
    pub(super) fn new(projected: Projected, retry_count: u32, char_name: String, user_name: String, continuing: bool) -> Self {
        Self { projected, bias: Vec::new(), retry_count, char_name, user_name, continuing, #[cfg(test)] test_origin: None }
    }

    pub(super) fn set_bias(&mut self, bias: Vec<(Text, f64)>) {
        self.bias = bias;
    }

    pub(super) fn retained_name_bytes(&self) -> usize { self.char_name.len() + self.user_name.len() }

    pub(super) fn take_bias(&mut self) -> Vec<(Text, f64)> { std::mem::take(&mut self.bias) }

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
        let messages = reformat(messages, &projected.descriptor.flags, &projected.system_replacement(), budget)?;
        self.request(messages, budget)
    }

    fn request(&self, messages: Vec<PromptMessage>, budget: &Budget) -> Result<Built, BuildError> {
        let projected = &self.projected;
        let _pairs = budget.reserve_owned(std::mem::size_of_val(self.bias.as_slice()))?;
        let mut bias = Vec::with_capacity(self.bias.len());
        for (text, weight) in &self.bias {
            bias.push((text.copy(budget)?, *weight));
        }
        let call = ProviderCall {
            model: projected.model_copy(budget)?, messages, sampling: Vec::new(), bias, tools: Vec::new(),
            schema: None, stream: false, mode: Text::from_str("model", budget)?,
        };
        let (char_name, user_name) = (Text::from_str(&self.char_name, budget)?, Text::from_str(&self.user_name, budget)?);
        let mut inputs = projected.inputs(&char_name, &user_name);
        inputs.continued = self.continuing;
        let request = build_request(&call, &inputs, budget)?;
        Ok(Built { request, formated: call.messages, char_name, user_name })
    }

    // Validate stored additional parameters against the request fields before reservation.
    pub(super) fn check(&self, budget: &Budget) -> Result<(), BuildError> { self.request(Vec::new(), budget).map(drop) }

    pub(super) fn preview(&self, messages: Vec<PromptMessage>, budget: &Budget) -> Result<Text, Failure> {
        self.built(messages, budget).and_then(|built| built.request.preview(budget)).map_err(build_failure)
    }
}

fn build_failure(error: BuildError) -> Failure {
    match error {
        BuildError::Unsupported(name) => http::diagnostic("unsupported", Stage::Request, Some(name), None, None),
        BuildError::Fail(_) | BuildError::Thrown(_) => Failure::Type { stage: Stage::Request, operation: "novellist-request" },
        BuildError::Budget(error) => transport::at(Stage::Request, error),
    }
}

async fn execute(messages: Vec<PromptMessage>, config: &NovelListConfig, limits: TransportLimits, context: &TransportContext,
    direct_roles: Option<&mut Vec<MessageRole>>)
    -> Result<(MessageRole, Vec<Text>), Failure> {
    let budget = &context.budget;
    let (spec, formated, char_name, user_name) = {
        let Built { request, formated, char_name, user_name } = config.built(messages, budget).map_err(build_failure)?;
        http::fetch_refusal(request.fetch_error)?;
        (request.spec, formated, char_name, user_name)
    };
    #[cfg(test)]
    let spec = if let Some(origin) = &config.test_origin {
        let mut spec = spec;
        let path = spec.url.strip_prefix("https://api.tringpt.com").expect("NovelList request origin");
        spec.url = format!("{origin}{path}");
        spec
    } else { spec };
    let stored = config.projected.credential().and_then(Text::as_unicode);
    // The default Bearer header spells out an absent key as "undefined" or "null".
    let missing = if stored.is_none() { config.projected.settings.api_key.as_unicode() } else { None };
    let credentials = || {
        let sent = spec.headers.iter().filter(|(name, value)| {
            http::auth_header(name) && !(name.eq_ignore_ascii_case("authorization")
                && missing.is_some_and(|placeholder| value.strip_prefix("Bearer ") == Some(placeholder)))
        });
        DiagnosticSecrets::credential_versions(stored).chain(sent.flat_map(|(name, value)| http::header_secrets(name, value)))
    };
    let secrets = DiagnosticSecrets::credentials(credentials(), budget)?;
    let output = DiagnosticSecrets::new(credentials(), budget)?;
    let opened = http::exchange(spec, limits, context, "native-generation-novellist").await?;
    let (status, data) = match http::read_buffered(opened, limits, context).await? {
        BufferedResponse::Json { status, data } => (status, data),
        BufferedResponse::NotJson { status, body } => return Err(secrets.invalid_json(status, &body, budget)?),
    };
    let stage = Stage::BufferedJson;
    let at = |error| transport::at(stage, error);
    let reply = ReplyContext { formated: &formated, char_name: &char_name, user_name: &user_name };
    let outcome = read_buffered(&BufferedReply::Json { status, data: &data }, &reply, budget);
    drop(data);
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(BuildError::Budget(error)) => return Err(at(error)),
        Err(_) => return Err(http::diagnostic("decode", stage, Some("unsupported-reply"), Some(status), None)),
    };
    match outcome.result {
        NovelListOutcome::Multiline(lines) => {
            // Send copies the first line's role to every variant. runLLMModel returns each speaker.
            let speakers = lines.iter().map(|(speaker, _)| match speaker {
                Speaker::User => MessageRole::User,
                Speaker::Char => MessageRole::Char,
            });
            let role = speakers.clone().next().unwrap_or(MessageRole::Char);
            if let Some(roles) = direct_roles { roles.extend(speakers); }
            let texts = lines.into_iter().map(|(_, text)| output.output(text, budget)).collect::<Result<_, _>>()?;
            Ok((role, texts))
        }
        NovelListOutcome::Fail(value) => {
            let category = if outcome.failure.is_some_and(|failure| failure.category == FailureCategory::Http) { "http" } else { "decode" };
            let detail = (direct_roles.is_some() && category == "http" && !matches!(value, Value::Text(_))).then_some("novellist-json");
            let text = match value {
                Value::Text(text) => text,
                other => json::stringify(&other, budget).map_err(at)?.ok_or(Failure::Type { stage, operation: "novellist-error" })?,
            };
            Err(http::diagnostic(category, stage, detail, Some(status), Some(secrets.shown(&text, budget)?)))
        }
    }
}

pub(super) async fn generate(messages: Vec<PromptMessage>, config: &NovelListConfig, limits: TransportLimits,
    context: &TransportContext, sink: &mut dyn OutputSink) -> Outcome {
    generate_with_roles(messages, config, limits, context, sink, None).await
}

/// [`generate`] with the speaker of every line, which only a main send leaves out.
pub(super) async fn generate_speakers(messages: Vec<PromptMessage>, config: &NovelListConfig, limits: TransportLimits,
    context: &TransportContext, sink: &mut dyn OutputSink) -> (Outcome, Vec<MessageRole>) {
    let mut roles = Vec::new();
    let outcome = generate_with_roles(messages, config, limits, context, sink, Some(&mut roles)).await;
    (outcome, roles)
}

async fn generate_with_roles(messages: Vec<PromptMessage>, config: &NovelListConfig, limits: TransportLimits,
    context: &TransportContext, sink: &mut dyn OutputSink, direct_roles: Option<&mut Vec<MessageRole>>) -> Outcome {
    let mut delivery = Delivery::new(context, sink);
    let result = match execute(messages, config, limits, context, direct_roles).await {
        Ok((role, texts)) => delivery.publish_multiline(role, texts, limits).await,
        Err(failure) => Err(failure),
    };
    delivery.settle(result)
}
