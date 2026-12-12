use super::{
    anthropic_transport,
    cbs::HostCapture,
    gemini_transport::GeminiConfig,
    inputs::{array, truth, unsupported, PreparationError, PreparationSnapshot},
    memory,
    mistral_transport::MistralConfig,
    ollama_decode::Cancellation,
    ollama_transport::{CapturedOllamaConfig, ConsumerStop, Failure, OfferResult, OutputSink, Settlement, Snapshot, Think,
        TransportContext, TransportLimits},
    openai_transport,
    owner::CompatibleProvider,
    prepare::{self, PREPARATION_LIMITS},
    profile::{self, Profile, ProviderSource},
    sub_request::{self, MemoryRequestConfig},
    tool_records::ToolRecords,
};
use async_trait::async_trait;
use risunest_ir::{
    chat::{PromptMessage, Role},
    provider::{FailureCategory, OutputShape, ProviderFailure, ProviderOutput},
    stage::{HostReply, StageError, SubRequest},
    Budget, Error, Text, Value as Ir,
};
use risunest_providers::{
    anthropic::project as anthropic,
    catalog::Source,
    common::attempts::{AttemptRule, Next},
    google::project as gemini,
    mistral::project as mistral,
    openai_compatible::{project as openai, BuildError},
};
use risunest_records::{preset::Preset, root::Root, settings::Settings};
use serde_json::Value;
use std::{borrow::Cow, mem::{size_of, size_of_val}, sync::{atomic::AtomicBool, Arc}, time::Duration};

/// The buffered retry rules `requestChatData` applies around one provider call.
pub(super) enum BufferedAttempts {
    OpenAi { remaining: u32 },
    Anthropic { rule: AttemptRule, tries: f64 },
    Gemini { rule: AttemptRule, tries: f64 },
}

impl BufferedAttempts {
    pub(super) fn may_retry(&self) -> bool {
        match *self {
            Self::OpenAi { remaining } => remaining != 0,
            // Overloads spend the smallest possible share of the remaining budget.
            Self::Anthropic { rule, mut tries } | Self::Gemini { rule, mut tries } =>
                matches!(rule.after_failure(&mut tries, true), Next::Retry { .. }),
        }
    }

    /// The wait `requestChatData` takes after a Gemini server error, before it decides whether to try again.
    pub(super) fn overload_wait_ms(&self, overloaded: bool) -> u32 {
        match self {
            Self::Gemini { rule, .. } if overloaded && !rule.half_on_overload => 1000,
            _ => 0,
        }
    }

    pub(super) fn after_failure(&mut self, failure: &Failure, overloaded: bool, offered: bool) -> Next {
        if offered { return Next::Stop; }
        match self {
            Self::OpenAi { remaining } if *remaining != 0 && openai_transport::retryable(failure) => {
                *remaining -= 1;
                Next::Retry { wait_ms: 0 }
            }
            Self::Anthropic { rule, tries } if anthropic_transport::retryable(failure) => rule.after_failure(tries, overloaded),
            Self::Gemini { rule, .. } if overloaded && rule.half_on_overload => Next::Retry { wait_ms: 0 },
            Self::Gemini { rule, tries } => rule.after_failure(tries, false),
            _ => Next::Stop,
        }
    }
}

/// The `requestChatData` arguments a caller sets that change the request.
pub(super) struct Overrides { pub(super) no_multi_gen: bool }

/// One sub-request's model and provider settings, read from the reserved records.
pub(super) struct AuxPlan {
    mode: &'static str,
    http_error_prefix: String,
    attempt: Attempt,
}

enum Attempt {
    Ollama(OllamaTarget),
    Compatible(CompatibleProvider),
    /// The request builder throws before anything is sent, with this message.
    Thrown(Vec<u16>),
}

struct OllamaTarget { host: String, model: String, think: Option<Think>, user_agent: String }

impl AuxPlan {
    /// The heap the plan holds outside any budget.
    pub(super) fn retained_bytes(&self) -> usize {
        self.http_error_prefix.len() + match &self.attempt {
            Attempt::Ollama(target) => target.host.len() + target.model.len() + target.user_agent.len(),
            Attempt::Compatible(CompatibleProvider::OpenAiCompatible(config)) => size_of_val(config.as_ref()),
            Attempt::Compatible(CompatibleProvider::Anthropic(config)) => size_of_val(config.as_ref()),
            Attempt::Compatible(CompatibleProvider::Gemini(config)) => size_of_val(config.as_ref()),
            Attempt::Compatible(CompatibleProvider::Mistral(config)) => size_of_val(config.as_ref()),
            Attempt::Compatible(CompatibleProvider::TextTemplate(config)) => size_of_val(config.as_ref()),
            Attempt::Compatible(CompatibleProvider::NovelAi(config)) => size_of_val(config.as_ref()),
            Attempt::Compatible(CompatibleProvider::LegacyInstruct(config)) => size_of_val(config.as_ref()),
            Attempt::Compatible(CompatibleProvider::Echo(config)) => size_of_val(config.as_ref()),
            Attempt::Compatible(CompatibleProvider::Cohere(config)) => size_of_val(config.as_ref()),
            Attempt::Thrown(message) => message.len() * size_of::<u16>(),
        }
    }

    #[cfg(test)]
    pub(super) fn ollama(host: &str, model: &str, user_agent: &str) -> Self {
        Self { mode: "memory", http_error_prefix: DEFAULT_HTTP_ERROR_PREFIX.into(), attempt: Attempt::Ollama(OllamaTarget {
            host: host.into(), model: model.into(), think: None, user_agent: user_agent.into() }) }
    }

    #[cfg(test)]
    pub(super) fn provider_mut(&mut self) -> Option<&mut CompatibleProvider> {
        match &mut self.attempt { Attempt::Compatible(provider) => Some(provider), _ => None }
    }

    #[cfg(test)]
    pub(super) fn thrown(&self) -> Option<String> {
        match &self.attempt { Attempt::Thrown(message) => Some(String::from_utf16_lossy(message)), _ => None }
    }
}

const DEFAULT_HTTP_ERROR_PREFIX: &str = "Error: error in request:";

/// `targ.aiModel` of a `requestChatData` call in `mode` that names no static model.
pub(super) fn model_id<'a>(mode: &str, snapshot: &'a PreparationSnapshot, db: &'a Value) -> &'a Value {
    let separate = &db["seperateModels"][mode];
    if truth(&db["seperateModelsForAxModels"]) && truth(separate) { return separate; }
    if mode == "model" { return &db["aiModel"]; }
    // setPreset keeps the root's subModel when the selected preset omits it, and loading the database gives a nullish
    // root subModel the default.
    static DEFAULT_SUB_MODEL: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| Value::from("gemini-3-flash-preview"));
    [snapshot.preset.get("subModel"), snapshot.root.get("subModel")].into_iter().flatten()
        .find(|model| !model.is_null()).unwrap_or(&*DEFAULT_SUB_MODEL)
}

fn model_refusal(mode: &str) -> PreparationError {
    if mode == "memory" { unsupported("memory-model") } else { unsupported("model") }
}

fn hooks_refusal(mode: &str) -> PreparationError {
    if mode == "memory" { unsupported("memory-request-hooks") } else { unsupported("plugins") }
}

fn budget_refusal<E>(_: E) -> PreparationError { unsupported("requestBudget") }

/// The plan of a `requestChatData` call in `mode`, or the refusal of a request the native transports do not send as TS
/// would. `db` is the effective settings of the reserved records.
pub(super) fn resolve(mode: &'static str, overrides: Overrides, snapshot: &PreparationSnapshot, db: &Value,
    host: Option<&HostCapture>, user_agent: &str) -> Result<AuxPlan, PreparationError> {
    // requestChatData tries each listed model before the selected one.
    if array(&db["fallbackModels"][mode]).iter().any(truth) { return Err(model_refusal(mode)); }
    let id = model_id(mode, snapshot, db).as_str().ok_or_else(|| model_refusal(mode))?;
    let profile = Profile::select_model(Some(id), &snapshot.preset, &snapshot.root).map_err(|error| match error {
        PreparationError::Unsupported(name) if name == "model" => model_refusal(mode),
        error => error,
    })?;
    // requestChatData applies both replacer registries to the buffered request. The send's own eligibility already
    // screens request triggers, module triggers, and Lua editRequest listeners.
    if host.is_some_and(|host| host.has_before_request() || host.has_after_request(false)) { return Err(hooks_refusal(mode)); }
    let attempt = match profile {
        Profile::Ollama => {
            if truth(&db["applyAdditionalParamsToAll"])
                && array(&db["additionalParams"]).iter().any(|pair| truth(&pair[0]) && truth(&pair[1])) {
                return Err(unsupported("additionalParams"));
            }
            let config = memory::ollama_config(db, user_agent).map_err(|_| model_refusal(mode))?;
            Attempt::Ollama(OllamaTarget { host: config.host.into(), model: config.model.into(), think: config.think,
                user_agent: user_agent.into() })
        }
        // The sub-request transport has no Ollama Cloud request.
        Profile::OllamaCloud => return Err(model_refusal(mode)),
        // A chat template request renders with the send's names and CBS stop strings, which a sub-request does not
        // capture.
        Profile::TextTemplate(_) => return Err(model_refusal(mode)),
        // The plain text and Cohere requests have no sub-request plan yet.
        Profile::NovelAi | Profile::LegacyInstruct | Profile::Echo | Profile::Cohere => return Err(model_refusal(mode)),
        profile => {
            screen(profile, id, snapshot, db, host)?;
            compatible(profile, id, mode, &overrides, snapshot)?
        }
    };
    let http_error_prefix = host.and_then(HostCapture::http_error_prefix).unwrap_or(DEFAULT_HTTP_ERROR_PREFIX).into();
    Ok(AuxPlan { mode, http_error_prefix, attempt })
}

// The settings each compatible request reads that its native build does not reproduce.
fn screen(profile: Profile, id: &str, snapshot: &PreparationSnapshot, db: &Value, host: Option<&HostCapture>)
    -> Result<(), PreparationError> {
    // globalFetch passes every compatible request through the plugins' body interceptors.
    if host.and_then(|host| host.plugins.as_ref()).is_some_and(|report| report.body_intercepters != 0) {
        return Err(unsupported("plugins"));
    }
    match profile {
        Profile::Anthropic => if truth(&db["claudeBatching"]) { return Err(unsupported("claudeBatching")); },
        Profile::OpenAiCompatible => {
            if profile::uses_responses(id, &snapshot.preset, &snapshot.root) {
                super::tool_entries::admit_model_tools(db)?;
            } else if id != "reverse_proxy" && truth(&db["cipherChat"]) {
                return Err(unsupported("cipherChat"));
            }
            if truth(&snapshot.preset["jsonSchemaEnabled"]) { return Err(unsupported("jsonSchema")); }
        }
        Profile::Gemini | Profile::Mistral | Profile::Ollama | Profile::OllamaCloud | Profile::TextTemplate(_) | Profile::NovelAi
            | Profile::LegacyInstruct | Profile::Echo | Profile::Cohere => {}
    }
    Ok(())
}

// The provider settings with `aiModel` answering the request's target, which `targ.aiModel` is in TS.
struct TargetSource<'a> { settings: &'a ProviderSource<'a>, ai_model: Ir }

impl Source for TargetSource<'_> {
    fn get(&self, name: &str) -> Option<&Ir> { if name == "aiModel" { Some(&self.ai_model) } else { self.settings.get(name) } }
    fn default(&self, name: &str) -> Option<&Ir> { self.settings.default(name) }
}

fn compatible(profile: Profile, id: &str, mode: &'static str, overrides: &Overrides, snapshot: &PreparationSnapshot)
    -> Result<Attempt, PreparationError> {
    let provider_fields;
    let fields = match profile {
        Profile::Anthropic => {
            provider_fields = [anthropic::FIELDS, &["jsonSchemaEnabled", "extractJson", "jsonSchema"]].concat();
            &provider_fields
        }
        Profile::Gemini => gemini::FIELDS,
        Profile::Mistral => mistral::FIELDS,
        _ => openai::FIELDS,
    };
    let budget = Budget::new(PREPARATION_LIMITS, Arc::new(AtomicBool::new(false))).map_err(budget_refusal)?;
    let custom_fields;
    let fields = if id.starts_with("xcustom:::") || snapshot.preset["aiModel"].as_str().is_some_and(|main| main.starts_with("xcustom:::")) {
        custom_fields = [fields, &["customModels"]].concat();
        &custom_fields[..]
    } else { fields };
    let root = profile::provider_record(&snapshot.root, false, fields, &budget).map_err(budget_refusal)?;
    let preset = profile::provider_record(&snapshot.preset, true, fields, &budget).map_err(budget_refusal)?;
    let root = Root::new(&root).map_err(budget_refusal)?;
    let preset = Preset::new(&preset).map_err(budget_refusal)?;
    let settings = Settings::derive(root, Some(preset), &budget).map_err(budget_refusal)?;
    let source = ProviderSource::new(&settings, fields, &budget).map_err(budget_refusal)?
        .with_defaults(&budget).map_err(budget_refusal)?;
    let target = TargetSource { settings: &source, ai_model: Ir::Text(Text::from_str(id, &budget).map_err(budget_refusal)?) };
    // The request builders replay `<tool_call>` markers from the conversation being sent, as `decodeToolCall` reads it.
    let records = || ToolRecords::capture(&snapshot.history.conversation);
    let built = (|| -> Result<CompatibleProvider, BuildError> {
        // A one-message request shows what every request of this plan refuses or throws.
        let messages = vec![PromptMessage::new(Role::User, Text::from_str(".", &budget)?)];
        Ok(match profile {
            Profile::Anthropic => {
                // requestClaude registers every request for retrieval caching, whatever the mode.
                let config = profile::anthropic_config_in_mode(&target, mode, &budget)?
                    .with_retrieval_caching(truth(&snapshot.root["claudeRetrivalCaching"])).with_tool_records(records());
                anthropic_transport::build(messages, &config, &budget)?;
                CompatibleProvider::Anthropic(Box::new(config))
            }
            Profile::Gemini => {
                let config = GeminiConfig::new(gemini::project(&target, &budget)?, false).with_mode(mode).with_tool_records(records());
                config.build(messages, &budget)?;
                CompatibleProvider::Gemini(Box::new(config))
            }
            Profile::Mistral => {
                let projected = mistral::project_in_mode(&target, &Text::from_str(mode, &budget)?, &budget)?;
                let retry_count = snapshot.root["requestRetrys"].as_f64().unwrap_or(2.0) as u32;
                let config = MistralConfig::new(projected, retry_count).with_mode(mode).with_tool_records(records());
                config.build(messages, &budget)?;
                CompatibleProvider::Mistral(Box::new(config))
            }
            _ => {
                // The OpenAI projector reads `aiModel` as the main model, whose image support the request follows.
                let config = profile::openai_config_in_mode(id, &source, &snapshot.root, mode, overrides.no_multi_gen, &budget)?
                    .with_tool_records(records());
                openai_transport::build(messages, &config, &budget)?;
                CompatibleProvider::OpenAiCompatible(Box::new(config))
            }
        })
    })();
    match built {
        Ok(provider) => Ok(Attempt::Compatible(provider)),
        Err(BuildError::Thrown(message)) => Ok(Attempt::Thrown(message.units().collect())),
        Err(BuildError::Unsupported(name)) => Err(unsupported(name)),
        Err(BuildError::Fail(_)) => Err(unsupported("requestBuild")),
        Err(BuildError::Budget(_)) => Err(unsupported("requestBudget")),
    }
}

pub(super) struct AuxContext<'a> {
    pub(super) limits: TransportLimits,
    pub(super) budget: &'a Budget,
    pub(super) user_name: &'a Text,
    pub(super) hypa_v3: bool,
}

/// `requestChatData` for one planned request: its attempts and retries, until a reply, a failure TS returns, or
/// `cancel`. A throw TS observes is [`HostReply::Failed`].
pub(super) async fn run(plan: &mut AuxPlan, request: &SubRequest, context: AuxContext<'_>, cancel: &Cancellation)
    -> Result<HostReply, StageError> {
    if !request.mode.equals_ascii(plan.mode.as_bytes()) { return Err(invalid("aux-request-mode")); }
    let budget = context.budget;
    let AuxPlan { attempt, http_error_prefix, .. } = plan;
    match attempt {
        Attempt::Ollama(target) => {
            let config = MemoryRequestConfig { user_name: context.user_name.copy(budget)?, ollama: CapturedOllamaConfig {
                host: &target.host, model: &target.model, streaming: false, think: target.think, browser_user_agent: &target.user_agent } };
            sub_request::execute(request, &config, context.limits, budget, cancel, context.hypa_v3).await
        }
        Attempt::Thrown(message) => {
            if cancel.is_cancelled() { return aborted(budget); }
            Ok(HostReply::Failed { message: Text::from_units(message, budget)? })
        }
        Attempt::Compatible(provider) => send(provider, request, &context, http_error_prefix, cancel).await,
    }
}

fn invalid(reason: &'static str) -> StageError { StageError::Invalid(Cow::Borrowed(reason)) }

fn aborted(budget: &Budget) -> Result<HostReply, StageError> {
    Ok(sub_request::returned_cancelled(Text::from_str("Aborted", budget)?))
}

// The buffered request has no consumer of its own: the reply is the call's result.
struct Accept;

#[async_trait]
impl OutputSink for Accept {
    async fn credit(&mut self) -> Result<(), ConsumerStop> { Ok(()) }
    async fn offer(&mut self, _: Arc<Snapshot>) -> OfferResult { OfferResult::Accepted }
}

async fn wait(cancel: &Cancellation, wait_ms: u32) -> Result<(), Failure> {
    tokio::select! { biased;
        _ = cancel.cancelled() => Err(Failure::Cancelled),
        _ = tokio::time::sleep(Duration::from_millis(u64::from(wait_ms))) => Ok(()),
    }
}

fn copy_messages(messages: &[PromptMessage], budget: &Budget) -> Result<Vec<PromptMessage>, Error> {
    messages.iter().map(|message| PromptMessage::from_value(message.to_value(budget)?, budget)).collect()
}

async fn send(provider: &mut CompatibleProvider, request: &SubRequest, context: &AuxContext<'_>, http_error_prefix: &str,
    cancel: &Cancellation) -> Result<HostReply, StageError> {
    let budget = context.budget;
    if cancel.is_cancelled() { return aborted(budget); }
    let mut messages = copy_messages(&request.messages, budget)?;
    prepare::unescape_messages(&mut messages, budget)?;
    if let CompatibleProvider::Gemini(config) = provider { config.clear_retry_request(); }
    // A sub-request does not call the plugin body interceptors: the plan refuses a send that registered any.
    let transport = TransportContext { budget: budget.clone(), cancel: cancel.clone(), interceptors: None };
    let mut sink = Accept;
    let mut attempts = provider.attempts();
    let (outcome, returned) = loop {
        let may_retry = attempts.may_retry();
        let prompt = if matches!(provider, CompatibleProvider::Gemini(config) if config.has_retry_request()) { Vec::new() }
            else if !may_retry { std::mem::take(&mut messages) }
            else { copy_messages(&messages, budget)? };
        let (outcome, overloaded, allow_retry) = provider.generate(prompt, context.limits, &transport, &mut sink).await;
        if !allow_retry { break (outcome, false); }
        let Settlement::Failed(failure) = &outcome.settlement else { break (outcome, true); };
        let offered = outcome.last_accepted.is_some() || outcome.in_flight.is_some();
        // requestChatData waits after a server error even if the failure exhausts the retry count.
        let overload_wait = attempts.overload_wait_ms(overloaded);
        let next = attempts.after_failure(failure, overloaded, offered);
        let wait_ms = match next { Next::Retry { wait_ms } => overload_wait.saturating_add(wait_ms), Next::Stop => overload_wait };
        if wait_ms != 0 && wait(cancel, wait_ms).await.is_err() {
            // The signal is read only when the loop tries again.
            if next == Next::Stop { break (outcome, true); }
            return aborted(budget);
        }
        if next == Next::Stop { break (outcome, true); }
    };
    let gemini = matches!(provider, CompatibleProvider::Gemini(_));
    match outcome.settlement {
        Settlement::Normal => {
            // requestChatData checks the signal again after the provider returns.
            if cancel.is_cancelled() { return aborted(budget); }
            let reply = outcome.last_accepted.ok_or_else(|| invalid("aux-delivery"))?;
            let Ir::Text(text) = &reply.value else { return Err(invalid("aux-output")); };
            Ok(HostReply::Llm(Ok(ProviderOutput { texts: vec![text.copy(budget)?], shape: OutputShape::Text,
                thoughts: Vec::new(), tool_calls: Vec::new(), usage: None, finish: None })))
        }
        // requestGoogle calls fetchNative, which rejects when the signal aborts the request.
        Settlement::Cancelled(_) if gemini => Ok(HostReply::Failed { message: Text::from_str(THROWN_ABORT, budget)? }),
        Settlement::Cancelled(_) => aborted(budget),
        Settlement::ConsumerCancelled => Err(invalid("aux-delivery")),
        // Every requestGoogle failure it does not return as a result is thrown from fetchNative or the body read.
        Settlement::Failed(failure) if gemini && !returned => match failed(failure, http_error_prefix, budget)? {
            HostReply::Llm(Err(ProviderFailure { sdk_message: Some(message), .. })) => Ok(HostReply::Failed { message }),
            reply => Ok(reply),
        },
        Settlement::Failed(failure) => failed(failure, http_error_prefix, budget),
    }
}

const THROWN_ABORT: &str = "This operation was aborted";

// The `{ type: 'fail' }` result TS returns for a failed compatible request. It has no transport stage, so the
// memory policies read it as a returned failure rather than a thrown HTTP error.
fn failed(failure: Failure, http_error_prefix: &str, budget: &Budget) -> Result<HostReply, StageError> {
    let (category, status, message) = match failure {
        Failure::Provider { category, detail, status, message: Some(message), prefix, .. } => {
            let category = match category { "http" => FailureCategory::Http, "network" => FailureCategory::Network,
                "decode" => FailureCategory::Decode, _ => return Ok(HostReply::Unsupported(Cow::Borrowed(detail.unwrap_or(category)))) };
            let mut units: Vec<u16> = if prefix.is_some() { http_error_prefix.encode_utf16().collect() } else { Vec::new() };
            units.extend(message);
            (category, status, Text::from_units(&units, budget)?)
        }
        // The native readers do not read this reply.
        Failure::Provider { category, detail, .. } => return Ok(HostReply::Unsupported(Cow::Borrowed(detail.unwrap_or(category)))),
        Failure::Network { .. } => (FailureCategory::Network, None, Text::from_str("Failed to fetch", budget)?),
        Failure::Decode(_) => (FailureCategory::Decode, None, Text::from_str("Response decoding failed", budget)?),
        Failure::InvalidHost => (FailureCategory::InvalidHost, None, Text::from_str("Invalid URL", budget)?),
        Failure::Userinfo => (FailureCategory::Userinfo, None, Text::from_str("Request URL includes credentials", budget)?),
        Failure::Type { operation, .. } =>
            (FailureCategory::Type(Cow::Borrowed(operation)), None, Text::from_str(&format!("Invalid request ({operation})"), budget)?),
        Failure::Sdk { message, .. } => (FailureCategory::Sdk, None, message),
        Failure::Http { status_code, message, .. } => (FailureCategory::Http, Some(status_code), message),
        Failure::Cancelled => return aborted(budget),
        Failure::Limit(kind) => return Err(StageError::Limit(Cow::Borrowed(kind))),
        Failure::Allocation => return Err(Error::Allocation.into()),
        Failure::Compat { error, .. } => return Err(error.into()),
        Failure::ConsumerCancelled | Failure::Consumer { .. } | Failure::DeliveryUnknown => return Err(invalid("aux-delivery")),
    };
    Ok(HostReply::Llm(Err(ProviderFailure { category, stage: None, http_status: status, sdk_message: Some(message), body_failure: None })))
}

#[cfg(test)]
#[path = "aux_request_tests.rs"]
mod tests;
