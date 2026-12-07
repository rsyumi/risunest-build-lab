use super::{
    chat_template::ChatTemplate,
    ollama_transport::{self as transport, Failure, Outcome, OutputSink, Stage, TransportContext, TransportLimits},
    provider_http::{self as http, BufferedResponse, DiagnosticSecrets},
};
use risunest_ir::{chat::PromptMessage, provider::{FailureCategory, ModelDescriptor, ProviderCall, ProviderFailure}, Budget, Text};
use risunest_providers::{
    common::{built::BuiltRequest, owner::BufferedReply, reformat::reformat, BuildError},
    kobold::{self, project::Projected as KoboldProjected, KoboldOutcome},
    ooba::{completions, legacy, project::Projected as OobaProjected, OobaOutcome},
};

/// The stock models that send the rendered chat template: `kobold` (`requestKobold`), `ooba` (`requestOoba`) and
/// `mancer` (`requestOobaLegacy`). Each sends one buffered request.
pub(super) enum Family { Kobold(KoboldProjected), Ooba(OobaProjected) }

pub(super) struct TextTemplateConfig {
    family: Family,
    template: ChatTemplate,
    retry_count: u32,
}

/// A request built from one attempt's messages, with the messages after `reformater`, which the legacy reply cleanup
/// reads.
struct Built { request: BuiltRequest, formated: Vec<PromptMessage> }

/// A reply the family reads as TS does.
enum Read { Success(Text), Fail(Text, Option<ProviderFailure>) }

impl TextTemplateConfig {
    pub(super) fn new(family: Family, template: ChatTemplate, retry_count: u32) -> Self { Self { family, template, retry_count } }

    pub(super) fn retry_count(&self) -> u32 { self.retry_count }

    /// `requestKobold` fails with `noRetry`, and what it throws is not repeated either.
    pub(super) fn retries(&self) -> bool { !matches!(self.family, Family::Kobold(_)) }

    pub(super) fn model_label(&self) -> String {
        let label = match &self.family { Family::Kobold(projected) => &projected.ai_model, Family::Ooba(projected) => &projected.ai_model };
        label.as_unicode().map(str::to_owned).unwrap_or_else(|| String::from_utf16_lossy(&label.units().collect::<Vec<_>>()))
    }

    /// The names the template and the legacy reply cleanup read.
    pub(super) fn set_names(&mut self, char_name: Option<String>, user_name: String) { self.template.set_names(char_name, user_name); }

    /// The evaluated `db.localStopStrings`, when the stored list is truthy; `ooba` and `mancer` send it.
    pub(super) fn set_stop_strings(&mut self, list: Option<Vec<Text>>) {
        if let Family::Ooba(projected) = &mut self.family { projected.settings.local_stop_strings = list; }
    }

    fn descriptor(&self, budget: &Budget) -> Result<ModelDescriptor, risunest_ir::Error> {
        match &self.family { Family::Kobold(projected) => projected.model_copy(budget), Family::Ooba(projected) => projected.model_copy(budget) }
    }

    fn legacy(&self) -> bool { matches!(&self.family, Family::Ooba(projected) if projected.legacy()) }

    fn request(&self, prompt: &Text, budget: &Budget) -> Result<BuiltRequest, BuildError> {
        let call = ProviderCall {
            model: self.descriptor(budget)?, messages: Vec::new(), sampling: Vec::new(), bias: Vec::new(), tools: Vec::new(),
            schema: None, stream: false, mode: Text::from_str("model", budget)?,
        };
        match &self.family {
            Family::Kobold(projected) => kobold::build_request(&call, &projected.inputs(prompt), budget),
            Family::Ooba(projected) if projected.legacy() => legacy::build_request(&call, &projected.inputs(prompt), budget),
            Family::Ooba(projected) => completions::build_request(&call, &projected.inputs(prompt), budget),
        }
    }

    /// The request with an empty prompt, which reaches every refusal of the stored settings before a send starts.
    pub(super) fn check(&self, budget: &Budget) -> Result<(), BuildError> {
        self.request(&Text::from_str("", budget)?, budget).map(drop)
    }

    fn built(&self, messages: Vec<PromptMessage>, budget: &Budget) -> Result<Built, Failure> {
        let (flags, replacement) = match &self.family {
            Family::Kobold(projected) => (&projected.descriptor.flags, projected.system_replacement()),
            Family::Ooba(projected) => (&projected.descriptor.flags, projected.system_replacement()),
        };
        let formated = reformat(messages, flags, &replacement, budget).map_err(build_failure)?;
        let prompt = self.template.render(&formated, budget)?;
        let request = self.request(&prompt, budget).map_err(build_failure)?;
        Ok(Built { request, formated })
    }

    // The `previewBody` result: the request `build` makes for these messages, as TS shows it instead of sending.
    pub(super) fn preview(&self, messages: Vec<PromptMessage>, budget: &Budget) -> Result<Text, Failure> {
        self.built(messages, budget)?.request.preview(budget).map_err(build_failure)
    }

    /// The stored credential a request carries in a header: `db.mancerHeader` for `mancer`.
    fn credential(&self) -> Option<&Text> {
        match &self.family { Family::Kobold(_) => None, Family::Ooba(projected) => projected.credential() }
    }

    fn read(&self, reply: &BufferedReply<'_>, formated: &[PromptMessage], budget: &Budget) -> Result<Read, BuildError> {
        let Family::Ooba(projected) = &self.family else {
            let read = kobold::read_buffered(reply, budget)?;
            return Ok(match read.result { KoboldOutcome::Success(text) => Read::Success(text), KoboldOutcome::Fail(text) => Read::Fail(text, read.failure) });
        };
        // `language.errors.httpError` is the prefix the failure carries.
        let http_error = Text::from_str("", budget)?;
        let read = if projected.legacy() {
            let (char_name, user_name) = self.template.names();
            let (char_name, user_name) = (Text::from_str(char_name, budget)?, Text::from_str(user_name, budget)?);
            let context = legacy::ReplyContext { http_error: &http_error, formated, char_name: &char_name, user_name: &user_name };
            legacy::read_buffered(reply, &context, budget)?
        } else {
            completions::read_buffered(reply, &http_error, budget)?
        };
        Ok(match read.result { OobaOutcome::Success(text) => Read::Success(text), OobaOutcome::Fail(text) => Read::Fail(text, read.failure) })
    }
}

fn build_failure(error: BuildError) -> Failure {
    match error {
        BuildError::Unsupported(name) => http::diagnostic("unsupported", Stage::Request, Some(name), None, None),
        // What `reformater` throws for a prompt of system messages only, with TS's message.
        BuildError::Thrown(message) => http::diagnostic("type", Stage::Request, Some("thrown"), None, Some(message.units().collect())),
        BuildError::Fail(_) => Failure::Type { stage: Stage::Request, operation: "text-template-request" },
        BuildError::Budget(error) => transport::at(Stage::Request, error),
    }
}

async fn execute(messages: Vec<PromptMessage>, config: &TextTemplateConfig, limits: TransportLimits, context: &TransportContext)
    -> Result<Text, Failure> {
    let budget = &context.budget;
    let Built { request, formated } = config.built(messages, budget)?;
    let credential = config.credential().and_then(Text::as_unicode);
    let secrets = DiagnosticSecrets::for_credential(credential, budget)?;
    http::fetch_refusal(request.fetch_error)?;
    let opened = http::exchange(request.spec, limits, context, "native-generation-text-template").await?;
    let (status, data) = match http::read_buffered(opened, limits, context).await? {
        BufferedResponse::Json { status, data } => (status, data),
        BufferedResponse::NotJson { status, body } => return Err(secrets.invalid_json(status, &body, budget)?),
    };
    let stage = Stage::BufferedJson;
    let read = config.read(&BufferedReply::Json { status, data: &data }, &formated, budget);
    drop(data);
    match read {
        Ok(Read::Success(text)) => DiagnosticSecrets::for_output_credential(credential.unwrap_or(""), budget)?.output(text, budget),
        Ok(Read::Fail(text, failure)) => {
            let category = if failure.is_some_and(|failure| failure.category == FailureCategory::Http) { "http" } else { "decode" };
            Err(http::diagnostic(category, stage, None, Some(status), Some(secrets.shown(&text, budget)?)))
        }
        Err(BuildError::Budget(error)) => Err(transport::at(stage, error)),
        // `requestOobaLegacy` catches a reply it cannot read and fails, which TS repeats.
        Err(_) if config.legacy() => Err(http::diagnostic("decode", stage, Some("reply-shape"), Some(status), None)),
        // A reply TS throws on, which it does not repeat.
        Err(_) => Err(http::diagnostic("decode", stage, Some("unsupported-reply"), Some(status), None)),
    }
}

/// One attempt. The third value is whether a failed attempt may be repeated.
pub(super) async fn generate(messages: Vec<PromptMessage>, config: &TextTemplateConfig, limits: TransportLimits,
    context: &TransportContext, sink: &mut dyn OutputSink) -> (Outcome, bool, bool) {
    let mut result = execute(messages, config, limits, context).await;
    // Every `fail` result of `requestOoba` and `requestOobaLegacy` starts with `language.errors.httpError`; a Kobold
    // failure is the reply as it is.
    if config.retries() {
        if let Err(Failure::Provider { message: Some(_), prefix, category, .. }) = &mut result {
            if *category != "type" { *prefix = Some(http::HTTP_ERROR_PREFIX); }
        }
    }
    (http::deliver(result, limits, context, sink).await, false, config.retries())
}
