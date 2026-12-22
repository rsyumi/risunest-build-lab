use super::{
    profile::TextOptions,
    ollama_transport::{self as transport, Failure, Outcome, OutputSink, Stage, TransportContext, TransportLimits},
    provider_http::{self as http, BufferedResponse, DiagnosticSecrets},
};
use crate::native_tokenizer::{GenerationCountError, GenerationCounter};
use risunest_ir::{chat::PromptMessage, provider::{FailureCategory, HttpRequestSpec, ProviderCall}, Budget, Charge, Text};
use risunest_providers::{
    common::{built::BuiltRequest, owner::BufferedReply, reformat::reformat, BuildError},
    novelai::{build_request, project::Projected, read_buffered, NovelAiOutcome, ReplyContext, PREVIEW_RESULT},
};

// `requestNovelAI` sends one buffered request, whatever the streaming setting. The reply is cut at the speaker names of
// the selected character and the user, which the send captured.
pub(super) struct NovelAiConfig {
    projected: Projected,
    bias: Vec<(Text, f64)>,
    bias_tokens: BiasTokens,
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

#[derive(Debug, Default)]
pub(super) struct BiasTokens {
    sequences: Vec<Vec<f64>>,
    _storage: Vec<Charge>,
}

// Encode the prepared strings with the same model that counted the prompt, once for all attempts.
pub(super) fn bias_tokens(counter: &GenerationCounter, bias: &[(Text, f64)], budget: &Budget)
    -> Result<BiasTokens, GenerationCountError> {
    let stage = |error: risunest_ir::Error| GenerationCountError::Stage(error.into());
    let rows = bias.len().saturating_mul(size_of::<Vec<f64>>());
    let charges = (bias.len() + 1).saturating_mul(size_of::<Charge>());
    let buffers = budget.reserve_owned(rows.saturating_add(charges)).map_err(stage)?;
    let mut storage = Vec::with_capacity(bias.len() + 1);
    storage.push(buffers);
    let mut tokens = Vec::with_capacity(bias.len());
    for (text, _) in bias {
        let ids = counter.model_ids(text, budget)?;
        budget.work(ids.len()).map_err(stage)?;
        let _ids = budget.reserve_owned(ids.capacity().saturating_mul(size_of::<u32>())).map_err(stage)?;
        storage.push(budget.reserve_owned(ids.len().saturating_mul(size_of::<f64>())).map_err(stage)?);
        tokens.push(ids.into_iter().map(f64::from).collect());
    }
    Ok(BiasTokens { sequences: tokens, _storage: storage })
}

#[test]
fn bias_sequences_remain_charged_until_released() {
    let counter = GenerationCounter::resolve(risunest_tokenizer::id::TokenizerId::NovelAi).unwrap();
    let budget = Budget::new(super::prepare::PREPARATION_LIMITS, Default::default()).unwrap();
    let text = || Text::from_str(&"synthetic bias ".repeat(16), &budget).unwrap();
    let bias = [(text(), 1.0), (text(), -1.0)];
    let before = budget.owned_bytes();
    let tokens = bias_tokens(&counter, &bias, &budget).unwrap();
    let rows = std::mem::size_of_val(tokens.sequences.as_slice());
    let bytes: usize = tokens.sequences.iter().map(|ids| std::mem::size_of_val(ids.as_slice())).sum();
    assert!(budget.owned_bytes() >= before + rows + bytes, "retained bias sequences");
    drop(tokens);
    assert_eq!(budget.owned_bytes(), before);
}

impl NovelAiConfig {
    pub(super) fn new(projected: Projected, options: TextOptions, retry_count: u32, char_name: String, user_name: String) -> Self {
        Self { projected, options, bias: Vec::new(), bias_tokens: BiasTokens::default(), retry_count, char_name, user_name, #[cfg(test)] test_origin: None }
    }

    pub(super) fn set_bias(&mut self, bias: Vec<(Text, f64)>, tokens: BiasTokens) {
        self.bias = bias;
        self.bias_tokens = tokens;
    }

    pub(super) fn take_bias(&mut self) -> (Vec<(Text, f64)>, BiasTokens) {
        (std::mem::take(&mut self.bias), std::mem::take(&mut self.bias_tokens))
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
        let _pairs = budget.reserve_owned(std::mem::size_of_val(self.bias.as_slice()))?;
        let mut bias = Vec::with_capacity(self.bias.len());
        for (text, weight) in &self.bias {
            bias.push((text.copy(budget)?, *weight));
        }
        let call = ProviderCall {
            model: projected.model_copy(budget)?, messages, sampling: Vec::new(), bias, tools: Vec::new(),
            schema: None, stream: false, mode: Text::from_str(self.options.mode, budget)?,
        };
        let (char_name, user_name) = (Text::from_str(&self.char_name, budget)?, Text::from_str(&self.user_name, budget)?);
        let mut inputs = projected.inputs(&char_name, &user_name);
        inputs.continued = self.options.continuing;
        if let Some(max_tokens) = self.options.max_tokens { inputs.max_tokens = max_tokens; }
        if let Some(temperature) = self.options.temperature { inputs.temperature = temperature; }
        inputs.bias_tokens = &self.bias_tokens.sequences;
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
    let stored = config.projected.credential().and_then(Text::as_unicode);
    // The default Bearer header spells out an absent key as "undefined" or "null".
    let missing = if stored.is_none() { config.projected.settings.token.as_unicode() } else { None };
    let credentials = || {
        let sent = spec.headers.iter().filter(|(name, value)| {
            http::auth_header(name) && !(name.eq_ignore_ascii_case("authorization")
                && missing.is_some_and(|placeholder| value.strip_prefix("Bearer ") == Some(placeholder)))
        });
        DiagnosticSecrets::credential_versions(stored).chain(sent.flat_map(|(name, value)| http::header_secrets(name, value)))
    };
    let secrets = DiagnosticSecrets::credentials(credentials(), budget)?;
    let output = DiagnosticSecrets::new(credentials(), budget)?;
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
            NovelAiOutcome::Success(text) => output.output(text, budget),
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
