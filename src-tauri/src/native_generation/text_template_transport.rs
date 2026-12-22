use super::{
    profile::TextOptions,
    chat_template::ChatTemplate,
    prepare::RequestSchema,
    ollama_transport::{self as transport, Failure, Outcome, OutputSink, Stage, TransportContext, TransportLimits},
    provider_http::{self as http, BufferedResponse, DiagnosticSecrets},
};
use risunest_ir::{chat::PromptMessage, provider::{FailureCategory, ModelDescriptor, ProviderCall, ProviderFailure}, stage::StageError, Budget, Text};
use risunest_providers::{
    common::{built::BuiltRequest, owner::BufferedReply, reformat::reformat, BuildError},
    horde::{self, project::Projected as HordeProjected},
    kobold::{self, project::Projected as KoboldProjected, KoboldOutcome},
    ooba::{completions, legacy, project::Projected as OobaProjected, OobaOutcome},
    text_completion::unstringlize_chat,
    web_llm::{self, Projected as PageProjected},
};

mod mancer;

/// Models that send the rendered chat template. Horde also polls for the buffered reply, and the page runs `Page`.
pub(super) enum Family { Kobold(KoboldProjected), Ooba(OobaProjected), Horde(HordeProjected), Page(PageProjected) }

pub(super) struct TextTemplateConfig {
    family: Family,
    template: ChatTemplate,
    pub(super) clock: Box<dyn risunest_ir::clock::Clock + Send + Sync>,
    retry_count: u32,
    options: TextOptions,
    /// `db.localStopStrings` as stored, for a request that evaluates it at each attempt.
    stored_stops: Option<Vec<Text>>,
    #[cfg(test)]
    pub(super) horde_loopback: Option<super::horde_transport::Loopback>,
}

/// A request built from one attempt's messages, with the messages after `reformater`, which the legacy reply cleanup
/// reads.
struct Built { request: BuiltRequest, formated: Vec<PromptMessage> }

/// A reply the family reads as TS does.
enum Read { Success(Text), Fail(Text, Option<ProviderFailure>) }

impl TextTemplateConfig {
    pub(super) fn new(family: Family, template: ChatTemplate, options: TextOptions, retry_count: u32) -> Self {
        Self { family, template, options, clock: Box::new(risunest_ir::clock::System), retry_count, stored_stops: None, #[cfg(test)] horde_loopback: None }
    }

    pub(super) fn retained_name_bytes(&self) -> usize {
        let (character, user) = self.template.names();
        character.len() + user.len() + self.template.retained_host_bytes()
    }

    fn mancer_stream(&self) -> Option<&OobaProjected> {
        match &self.family {
            Family::Ooba(projected) if self.options.streaming && projected.legacy() => Some(projected),
            _ => None,
        }
    }

    pub(super) fn is_streaming(&self) -> bool { self.mancer_stream().is_some() }

    pub(super) fn retry_count(&self) -> u32 { self.retry_count }

    pub(super) fn is_horde(&self) -> bool { matches!(self.family, Family::Horde(_)) }

    fn retries(&self) -> bool { matches!(self.family, Family::Ooba(_)) }

    pub(super) fn model_label(&self) -> String {
        let label = match &self.family {
            Family::Kobold(projected) => &projected.ai_model,
            Family::Ooba(projected) => &projected.ai_model,
            Family::Horde(projected) => &projected.descriptor.id,
            Family::Page(projected) => &projected.ai_model,
        };
        label.as_unicode().map(str::to_owned).unwrap_or_else(|| String::from_utf16_lossy(&label.units().collect::<Vec<_>>()))
    }

    /// The names the template and the legacy reply cleanup read.
    pub(super) fn set_names(&mut self, char_name: Option<String>, user_name: String) { self.template.set_names(char_name, user_name); }

    /// The evaluated `db.localStopStrings`, when the stored list is truthy; `ooba` and `mancer` send it.
    pub(super) fn set_stop_strings(&mut self, list: Option<Vec<Text>>) {
        if let Family::Ooba(projected) = &mut self.family { projected.settings.local_stop_strings = list; }
    }

    pub(super) fn store_stop_strings(&mut self, list: Vec<Text>) { self.stored_stops = Some(list); }

    pub(super) fn render_stop_strings(&mut self, context: &mut RequestSchema, budget: &Budget) -> Result<(), StageError> {
        let Some(stored) = &self.stored_stops else { return Ok(()) };
        let list = stored.iter().map(|entry| context.render(entry, budget)).collect::<Result<_, _>>()?;
        self.set_stop_strings(Some(list));
        Ok(())
    }

    fn descriptor(&self, budget: &Budget) -> Result<ModelDescriptor, risunest_ir::Error> {
        match &self.family {
            Family::Kobold(projected) => projected.model_copy(budget),
            Family::Ooba(projected) => projected.model_copy(budget),
            Family::Horde(projected) => projected.model_copy(budget),
            Family::Page(_) => unreachable!("the page's model gets no request"),
        }
    }

    fn legacy(&self) -> bool { matches!(&self.family, Family::Ooba(projected) if projected.legacy()) }

    fn call(&self, budget: &Budget) -> Result<ProviderCall, BuildError> {
        Ok(ProviderCall {
            model: self.descriptor(budget)?, messages: Vec::new(), sampling: Vec::new(), bias: Vec::new(), tools: Vec::new(),
            schema: None, stream: false, mode: Text::from_str(self.options.mode, budget)?,
        })
    }

    fn request(&self, prompt: &Text, budget: &Budget) -> Result<BuiltRequest, BuildError> {
        let call = self.call(budget)?;
        match &self.family {
            Family::Horde(projected) => horde::build_request(&call, &projected.inputs(prompt), budget),
            Family::Kobold(projected) => {
                let mut inputs = projected.inputs(prompt);
                if let Some(max_tokens) = self.options.max_tokens { inputs.max_tokens = max_tokens; }
                kobold::build_request(&call, &inputs, budget)
            }
            Family::Ooba(projected) => {
                let mut inputs = projected.inputs(prompt);
                if let Some(max_tokens) = self.options.max_tokens { inputs.max_tokens = max_tokens; }
                if projected.legacy() { return legacy::build_request(&call, &inputs, budget); }
                if let Some(temperature) = self.options.temperature { inputs.temperature = temperature; }
                completions::build_request(&call, &inputs, budget)
            }
            Family::Page(_) => unreachable!("the page's model gets no request"),
        }
    }

    /// The request with an empty prompt, which reaches every refusal of the stored settings before a send starts.
    pub(super) fn check(&self, budget: &Budget) -> Result<(), BuildError> {
        if let Family::Page(projected) = &self.family { return self.page_settings(projected, budget).map(drop); }
        let prompt = Text::from_str("", budget)?;
        match self.mancer_stream() {
            Some(projected) => legacy::build_stream_request(&projected.inputs(&prompt), budget).map(drop),
            None => self.request(&prompt, budget).map(drop),
        }
    }

    fn page_settings(&self, projected: &PageProjected, budget: &Budget) -> Result<Text, BuildError> {
        projected.generation_config(self.options.temperature, self.options.max_tokens, budget)
    }

    fn render(&self, messages: Vec<PromptMessage>, budget: &Budget) -> Result<(Text, Vec<PromptMessage>), Failure> {
        let (flags, replacement) = match &self.family {
            Family::Horde(projected) => (&projected.descriptor.flags, projected.system_replacement()),
            Family::Kobold(projected) => (&projected.descriptor.flags, projected.system_replacement()),
            Family::Ooba(projected) => (&projected.descriptor.flags, projected.system_replacement()),
            Family::Page(projected) => (&projected.flags, projected.system_replacement()),
        };
        let formated = reformat(messages, flags, &replacement, budget).map_err(build_failure)?;
        let prompt = self.template.render(&formated, self.clock.as_ref(), budget)?;
        Ok((prompt, formated))
    }

    fn built(&self, messages: Vec<PromptMessage>, budget: &Budget) -> Result<Built, Failure> {
        let (prompt, formated) = self.render(messages, budget)?;
        let request = self.request(&prompt, budget).map_err(build_failure)?;
        Ok(Built { request, formated })
    }

    // The `previewBody` result: the request `build` makes for these messages, as TS shows it instead of sending.
    pub(super) fn preview(&self, messages: Vec<PromptMessage>, budget: &Budget) -> Result<Text, Failure> {
        if matches!(self.family, Family::Horde(_)) {
            return Text::from_str(horde::PREVIEW_RESULT, budget).map_err(|error| transport::at(Stage::Request, error));
        }
        if matches!(self.family, Family::Page(_)) {
            self.render(messages, budget)?;
            return Text::from_str(web_llm::PREVIEW_RESULT, budget).map_err(|error| transport::at(Stage::Request, error));
        }
        if let Some(projected) = self.mancer_stream() {
            let (prompt, _) = self.render(messages, budget)?;
            return self.call(budget).and_then(|call| legacy::preview(&call, &projected.inputs(&prompt), true, budget)).map_err(build_failure);
        }
        self.built(messages, budget)?.request.preview(budget).map_err(build_failure)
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
    let credential = match &config.family {
        Family::Ooba(projected) => projected.credential().and_then(Text::as_unicode),
        _ => None,
    };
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
        Err(_) if config.legacy() => Err(http::diagnostic("decode", stage,
            Some("reply-shape"), Some(status), Some("Invalid Mancer response".encode_utf16().collect()))),
        // A reply TS throws on, which it does not repeat.
        Err(_) => Err(http::diagnostic("decode", stage, Some("unsupported-reply"), Some(status), None)),
    }
}

async fn run_in_page(messages: Vec<PromptMessage>, config: &TextTemplateConfig, projected: &PageProjected, context: &TransportContext)
    -> Result<Text, Failure> {
    let budget = &context.budget;
    let (prompt, formated) = config.render(messages, budget)?;
    let settings = config.page_settings(projected, budget).map_err(build_failure)?;
    let settings = settings.as_unicode().expect("JSON escapes lone surrogates").to_owned();
    let model = String::from_utf16_lossy(&projected.repository.units().collect::<Vec<_>>());
    let reply = super::page_model::generate(&model, &prompt, settings, context).await?;
    let at = |error| transport::at(Stage::BufferedJson, error);
    let (char_name, user_name) = config.template.names();
    let (char_name, user_name) = (Text::from_str(char_name, budget).map_err(at)?, Text::from_str(user_name, budget).map_err(at)?);
    unstringlize_chat(&reply, &formated, &char_name, &user_name, budget).map_err(at)
}

/// One attempt. The third value is whether a failed attempt may be repeated.
pub(super) async fn generate(messages: Vec<PromptMessage>, config: &TextTemplateConfig, limits: TransportLimits,
    context: &TransportContext, sink: &mut dyn OutputSink) -> (Outcome, bool, bool) {
    if let Some(projected) = config.mancer_stream() {
        let request = config.render(messages, &context.budget).and_then(|(prompt, _)| {
            legacy::build_stream_request(&projected.inputs(&prompt), &context.budget).map_err(build_failure)
        });
        return mancer::generate(request, limits, context, sink).await;
    }
    if let Family::Page(projected) = &config.family {
        let result = run_in_page(messages, config, projected, context).await;
        return (http::deliver(result, limits, context, sink).await, false, false);
    }
    if config.is_horde() {
        let Built { request, formated } = match config.built(messages, &context.budget) {
            Ok(built) => built,
            Err(failure) => return (http::deliver(Err(failure), limits, context, sink).await, false, false),
        };
        return super::horde_transport::generate(request, formated, config.template.names(), limits, context, sink,
            #[cfg(test)] config.horde_loopback.as_ref().expect("Horde tests require a loopback server")).await;
    }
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
