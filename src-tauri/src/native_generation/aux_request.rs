use super::{
    anthropic_transport,
    cbs::HostCapture,
    gemini_transport::GeminiConfig,
    inputs::{array, effective_settings, truth, unsupported, PreparationError, PreparationSnapshot},
    memory,
    mistral_transport::MistralConfig,
    ollama_decode::Cancellation,
    ollama_transport::{self, CapturedOllamaConfig, ConsumerStop, Delivery, Failure, OfferResult, OutputSink, Settlement, Snapshot, Think,
        TransportContext, TransportLimits},
    openai_transport,
    operation::StoredHistory,
    owner::{CompatibleProvider, OwnerLimits},
    preparation_effects::{saved_text, stored},
    prepare::{self, PREPARATION_LIMITS},
    profile::{self, Profile, ProviderSource},
    sub_request::{self, MemoryRequestConfig},
    tool_records::ToolRecords,
};
use crate::persistent_store::{PersistentStore, StoreError, StoreResult};
use async_trait::async_trait;
use risunest_ir::{
    chat::{PromptMessage, Role},
    provider::{FailureCategory, OutputShape, ProviderFailure, ProviderOutput},
    stage::{HostReply, StageError, SubRequest},
    Budget, Error, Text, Value as Ir,
};
use risunest_providers::{
    anthropic::project as anthropic,
    catalog::{self, Source},
    common::attempts::{AttemptRule, Next},
    google::project as gemini,
    mistral::project as mistral,
    openai_compatible::{project as openai, BuildError},
};
use risunest_records::{modules::{select_conversation_modules, ModuleSources}, preset::Preset, root::Root, settings::Settings};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, VecDeque},
    mem::{size_of, size_of_val},
    sync::{atomic::AtomicBool, Arc, LazyLock, Mutex},
    time::Duration,
};

/// The buffered retry rules `requestChatData` applies around one provider call.
pub(super) enum BufferedAttempts {
    OpenAi { remaining: u32 },
    Anthropic { rule: AttemptRule, tries: f64 },
    Gemini { rule: AttemptRule, tries: f64 },
    Vertex { rule: AttemptRule, tries: f64 },
}

impl BufferedAttempts {
    pub(super) fn may_retry(&self) -> bool {
        match *self {
            Self::OpenAi { remaining } => remaining != 0,
            // Overloads spend the smallest possible share of the remaining budget.
            Self::Anthropic { rule, mut tries } | Self::Gemini { rule, mut tries } | Self::Vertex { rule, mut tries } =>
                matches!(rule.after_failure(&mut tries, true), Next::Retry { .. }),
        }
    }

    /// The wait `requestChatData` takes after a Gemini server error, before it decides whether to try again.
    pub(super) fn overload_wait_ms(&self, overloaded: bool) -> u32 {
        match self {
            Self::Gemini { rule, .. } if overloaded && !rule.half_on_overload => 1000,
            Self::Vertex { .. } if overloaded => 1000,
            _ => 0,
        }
    }

    // Anthropic's retry rule includes the delay when retrying the same model.
    fn fallback_wait_ms(&self, overloaded: bool) -> u32 {
        if overloaded && matches!(self, Self::Anthropic { .. }) { 1000 } else { 0 }
    }

    // A banned answer counts toward the next failure's retry bound but never ends the loop itself.
    fn after_banned(&mut self) {
        match self {
            Self::OpenAi { remaining } => *remaining = remaining.saturating_sub(1),
            Self::Anthropic { tries, .. } | Self::Gemini { tries, .. } | Self::Vertex { tries, .. } => *tries += 1.0,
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
            // Vertex bypasses the inner repeat. The shared loop already waited, even on its final failure.
            Self::Vertex { rule, tries } => match rule.after_failure(tries, overloaded) {
                Next::Retry { .. } => Next::Retry { wait_ms: 0 },
                Next::Stop => Next::Stop,
            },
            _ => Next::Stop,
        }
    }
}

/// The `requestChatData` arguments a caller sets that change the request.
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub(super) struct Overrides {
    pub(super) no_multi_gen: bool,
    pub(super) max_tokens: Option<f64>,
    // Buffered chat builders read the preset's sampling parameters even when the image caller passes a temperature.
    #[serde(rename = "temperature")]
    pub(super) _temperature: Option<f64>,
    pub(super) bias: BTreeMap<String, Option<f64>>,
    pub(super) direct: bool,
    pub(super) expected_model: Option<String>,
    pub(super) static_model: Option<String>,
    pub(super) block_plugins: bool,
    pub(super) use_streaming: bool,
    pub(super) force_streaming: bool,
    pub(super) has_current_char: bool,
    pub(super) ban_characterset: Vec<String>,
    pub(super) has_tools: bool,
    pub(super) has_schema: bool,
}

impl Overrides {
    fn streaming(&self, db: &Value) -> bool {
        self.force_streaming || (self.use_streaming && truth(&db["useStreaming"]))
    }
}

/// One sub-request's model and provider settings, read from the reserved records.
pub(super) struct AuxPlan {
    mode: &'static str,
    direct: bool,
    http_error_prefix: String,
    targets: Vec<Target>,
    blank_fallback: bool,
    banned: Vec<risunest_regex::engine::CompiledPattern>,
}

struct Target {
    explicit: Option<String>,
    attempt: Attempt,
}

enum Attempt {
    Ollama(OllamaTarget),
    Compatible(CompatibleProvider),
    /// The request builder throws before anything is sent, with this message.
    Thrown(Vec<u16>),
}

struct OllamaTarget { host: String, model: String, streaming: bool, think: Option<Think>, user_agent: String }

impl AuxPlan {
    /// The heap the plan holds outside any budget.
    pub(super) fn retained_bytes(&self) -> usize {
        let scripts = self.banned.iter().map(|pattern| size_of_val(pattern) + pattern.compiled_bytes()).sum::<usize>();
        self.http_error_prefix.len() + scripts + self.targets.iter().map(|target| {
            let bytes = match &target.attempt {
                Attempt::Ollama(target) => target.host.len() + target.model.len() + target.user_agent.len(),
                Attempt::Compatible(CompatibleProvider::OpenAiCompatible(config)) => size_of_val(config.as_ref()),
                Attempt::Compatible(CompatibleProvider::Anthropic(config)) => size_of_val(config.as_ref()),
                Attempt::Compatible(CompatibleProvider::Gemini(config)) => size_of_val(config.as_ref()),
                Attempt::Compatible(CompatibleProvider::Mistral(config)) => size_of_val(config.as_ref()),
                Attempt::Compatible(CompatibleProvider::TextTemplate(config)) => size_of_val(config.as_ref()),
                Attempt::Compatible(CompatibleProvider::NovelAi(config)) => size_of_val(config.as_ref()),
                Attempt::Compatible(CompatibleProvider::NovelList(config)) => size_of_val(config.as_ref()),
                Attempt::Compatible(CompatibleProvider::LegacyInstruct(config)) => size_of_val(config.as_ref()),
                Attempt::Compatible(CompatibleProvider::Echo(config)) => size_of_val(config.as_ref()),
                Attempt::Compatible(CompatibleProvider::Cohere(config)) => size_of_val(config.as_ref()),
                Attempt::Compatible(CompatibleProvider::Plugin(config)) => size_of_val(config.as_ref()),
                Attempt::Thrown(message) => message.len() * size_of::<u16>(),
            };
            size_of::<Target>() + target.explicit.as_ref().map_or(0, String::len) + bytes
        }).sum::<usize>()
    }

    #[cfg(test)]
    pub(super) fn ollama(host: &str, model: &str, user_agent: &str) -> Self {
        let attempt = Attempt::Ollama(OllamaTarget { host: host.into(), model: model.into(), streaming: false, think: None, user_agent: user_agent.into() });
        Self { mode: "memory", direct: false, http_error_prefix: DEFAULT_HTTP_ERROR_PREFIX.into(), targets: vec![Target { explicit: None, attempt }],
            blank_fallback: false, banned: Vec::new() }
    }

    #[cfg(test)]
    pub(super) fn provider_mut(&mut self) -> Option<&mut CompatibleProvider> {
        match &mut self.targets[0].attempt { Attempt::Compatible(provider) => Some(provider), _ => None }
    }

    #[cfg(test)]
    pub(super) fn thrown(&self) -> Option<String> {
        match &self.targets[0].attempt { Attempt::Thrown(message) => Some(String::from_utf16_lossy(message)), _ => None }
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
    if overrides.streaming(db) { return Err(unsupported("useStreaming")); }
    resolve_script(mode, overrides, snapshot, db, host, user_agent)
}

/// Script callers can also consume a stream, collected into one final text.
pub(super) fn resolve_script(mode: &'static str, overrides: Overrides, snapshot: &PreparationSnapshot, db: &Value,
    host: Option<&HostCapture>, user_agent: &str) -> Result<AuxPlan, PreparationError> {
    if overrides.has_schema { return Err(unsupported("jsonSchema")); }
    if overrides.has_tools { return Err(unsupported("tools")); }
    if host.is_some_and(|host| host.has_before_request() || host.has_after_request(false)) { return Err(hooks_refusal(mode)); }
    let mut banned = Vec::new();
    for entry in array(&db["banCharacterset"]) {
        let script = entry.as_str().filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphabetic() || b == b'_'))
            .ok_or_else(|| unsupported("banCharacterset"))?;
        let pattern = format!(r"\p{{Script={script}}}").encode_utf16().collect::<Vec<_>>();
        banned.push(risunest_regex::engine::CompiledPattern::compile(&pattern, "gu").map_err(|_| unsupported("banCharacterset"))?);
    }
    // The empty sentinel appended by requestChatData selects the mode model only at index zero.
    let fallback = array(&db["fallbackModels"][mode]);
    let single = overrides.static_model.as_deref().filter(|id| !id.is_empty());
    let mut targets = Vec::new();
    for index in 0..if single.is_some() { 1 } else { fallback.len().max(1) } {
        let explicit = single.or_else(|| fallback.get(index).and_then(Value::as_str).filter(|id| !id.is_empty()));
        if index != 0 && explicit.is_none() { continue; }
        let id = explicit.or_else(|| model_id(mode, snapshot, db).as_str()).ok_or_else(|| model_refusal(mode))?;
        let attempt = resolve_attempt(mode, id, &overrides, snapshot, db, host, user_agent)?;
        targets.push(Target { explicit: explicit.map(str::to_owned), attempt });
    }
    let http_error_prefix = host.and_then(HostCapture::http_error_prefix).unwrap_or(DEFAULT_HTTP_ERROR_PREFIX).into();
    let blank_fallback = single.is_none() && !fallback.is_empty() && truth(&db["fallbackWhenBlankResponse"]);
    Ok(AuxPlan { mode, direct: false, http_error_prefix, targets, blank_fallback, banned })
}

fn resolve_attempt(mode: &'static str, id: &str, overrides: &Overrides, snapshot: &PreparationSnapshot, db: &Value,
    host: Option<&HostCapture>, user_agent: &str) -> Result<Attempt, PreparationError> {
    if !overrides.no_multi_gen && id.starts_with("gpt") && db["genTime"].as_f64().is_some_and(|n| n > 1.0) {
        return Err(unsupported("multiGen"));
    }
    // A plugin result can end the fallback list early. Until its callback is wired, TS owns that whole list.
    if overrides.block_plugins && id.starts_with("pluginmodel:::") { return Err(model_refusal(mode)); }
    let profile = Profile::select_model(Some(id), &snapshot.preset, &snapshot.root).map_err(|error| match error {
        PreparationError::Unsupported(name) if name == "model" => model_refusal(mode),
        error => error,
    })?;
    match profile {
        Profile::Ollama => {
            if truth(&db["applyAdditionalParamsToAll"])
                && array(&db["additionalParams"]).iter().any(|pair| truth(&pair[0]) && truth(&pair[1])) {
                return Err(unsupported("additionalParams"));
            }
            let config = memory::ollama_config(db, user_agent).map_err(|_| model_refusal(mode))?;
            Ok(Attempt::Ollama(OllamaTarget { host: config.host.into(), model: config.model.into(), streaming: overrides.streaming(db),
                think: config.think, user_agent: user_agent.into() }))
        }
        // The sub-request transport has no Ollama Cloud request.
        Profile::OllamaCloud => return Err(model_refusal(mode)),
        // A chat template request renders with the send's names and CBS stop strings, which a sub-request does not
        // capture.
        Profile::TextTemplate(_) => return Err(model_refusal(mode)),
        // The plain text and Cohere requests have no sub-request plan yet.
        Profile::NovelAi | Profile::NovelList | Profile::LegacyInstruct | Profile::Echo | Profile::Cohere | Profile::Plugin => return Err(model_refusal(mode)),
        profile => {
            screen(profile, id, snapshot, db, host)?;
            compatible(profile, id, mode, overrides, snapshot, overrides.streaming(db))
        }
    }
}

// The settings each compatible request reads that its native build does not reproduce.
fn screen(profile: Profile, id: &str, snapshot: &PreparationSnapshot, db: &Value, host: Option<&HostCapture>)
    -> Result<(), PreparationError> {
    // globalFetch passes every compatible request through the plugins' body interceptors.
    if host.and_then(|host| host.plugins.as_ref()).is_some_and(|report| report.body_intercepters != 0) {
        return Err(unsupported("plugins"));
    }
    match profile {
        // A Messages batch returns a stream even for a caller that requested a buffered sub-request.
        Profile::Anthropic => if !catalog::is_bedrock_claude(id) && truth(&db["claudeBatching"]) { return Err(unsupported("useStreaming")); },
        Profile::OpenAiCompatible => {
            if profile::uses_responses(id, &snapshot.preset, &snapshot.root) {
                super::tool_entries::admit_model_tools(db)?;
            } else if id != "reverse_proxy" && truth(&db["cipherChat"]) {
                return Err(unsupported("cipherChat"));
            }
            if truth(&snapshot.preset["jsonSchemaEnabled"]) { return Err(unsupported("jsonSchema")); }
        }
        Profile::Gemini | Profile::Mistral | Profile::Ollama | Profile::OllamaCloud | Profile::TextTemplate(_) | Profile::NovelAi
            | Profile::NovelList | Profile::LegacyInstruct | Profile::Echo | Profile::Cohere | Profile::Plugin => {}
    }
    Ok(())
}

// Only override the model for builders that read the request target from aiModel.
struct TargetSource<'a> { settings: &'a ProviderSource<'a>, ai_model: Option<Ir>, max_tokens: Option<Ir> }

impl Source for TargetSource<'_> {
    fn get(&self, name: &str) -> Option<&Ir> {
        match name {
            "aiModel" => self.ai_model.as_ref(),
            "maxResponse" => self.max_tokens.as_ref(),
            _ => None,
        }.or_else(|| self.settings.get(name))
    }
    fn default(&self, name: &str) -> Option<&Ir> { self.settings.default(name) }
}

fn compatible(profile: Profile, id: &str, mode: &'static str, overrides: &Overrides, snapshot: &PreparationSnapshot, streaming: bool)
    -> Result<Attempt, PreparationError> {
    let provider_fields;
    let fields = match profile {
        Profile::Anthropic => {
            provider_fields = [anthropic::FIELDS, &["jsonSchemaEnabled", "extractJson", "jsonSchema"]].concat();
            &provider_fields
        }
        Profile::Gemini => gemini::FIELDS,
        Profile::Mistral => mistral::FIELDS,
        Profile::OpenAiCompatible if streaming => {
            provider_fields = [openai::FIELDS, &["localNetworkMode", "localNetworkTimeoutSec"]].concat();
            &provider_fields
        }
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
    // OpenAI's image support depends on the main model even on a sub-request.
    let ai_model = if profile == Profile::OpenAiCompatible { None }
        else { Some(Ir::Text(Text::from_str(id, &budget).map_err(budget_refusal)?)) };
    let target = TargetSource { settings: &source, ai_model, max_tokens: overrides.max_tokens.map(Ir::Number) };
    // The request builders replay `<tool_call>` markers from the conversation being sent, as `decodeToolCall` reads it.
    let records = || ToolRecords::capture(&snapshot.history.conversation);
    let built = (|| -> Result<CompatibleProvider, BuildError> {
        // A one-message request shows what every request of this plan refuses or throws.
        let messages = vec![PromptMessage::new(Role::User, Text::from_str(".", &budget)?)];
        Ok(match profile {
            Profile::Anthropic => {
                // requestClaude registers Messages requests for retrieval caching in every mode, except on Bedrock.
                let config = profile::anthropic_config_in_mode(&target, mode, &budget)?
                    .with_streaming(streaming).with_retrieval_caching(truth(&snapshot.root["claudeRetrivalCaching"])).with_tool_records(records());
                anthropic_transport::build(messages, &config, &budget)?;
                CompatibleProvider::Anthropic(Box::new(config))
            }
            Profile::Gemini => {
                let config = GeminiConfig::new(gemini::project(&target, &budget)?, streaming).with_mode(mode).with_tool_records(records());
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
                let bias = overrides.bias.iter().map(|(id, value)| Ok((Text::from_str(id, &budget)?, value.unwrap_or(f64::NAN))))
                    .collect::<Result<Vec<_>, Error>>()?;
                let config = profile::openai_config_in_mode(id, &target, &snapshot.root, mode, overrides.no_multi_gen, &budget)?
                    .with_streaming(streaming, profile::openai_stream_timeout(id, &source)).with_bias(bias).with_tool_records(records());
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
    pub(super) character_name: Option<&'a Text>,
    pub(super) hypa_v3: bool,
}

/// `requestChatData` for one planned request: its attempts and retries, until a reply, a failure TS returns, or
/// `cancel`. A throw TS observes is [`HostReply::Failed`].
pub(super) async fn run(plan: &mut AuxPlan, request: &SubRequest, context: AuxContext<'_>, cancel: &Cancellation)
    -> Result<HostReply, StageError> {
    run_targets(plan, request, context, cancel).await.map(|answer| answer.reply)
}

struct Answer {
    reply: HostReply,
    model: Option<String>,
    server_error: Option<bool>,
}

async fn run_targets(plan: &mut AuxPlan, request: &SubRequest, context: AuxContext<'_>, cancel: &Cancellation)
    -> Result<Answer, StageError> {
    if !request.mode.equals_ascii(plan.mode.as_bytes()) { return Err(invalid("aux-request-mode")); }
    let budget = context.budget;
    let count = plan.targets.len();
    for (index, target) in plan.targets.iter_mut().enumerate() {
        let mut attempts = match &target.attempt {
            Attempt::Compatible(provider) => provider.attempts(),
            _ => BufferedAttempts::OpenAi { remaining: 0 },
        };
        loop {
            let mut server_error = None;
            let reply = match &mut target.attempt {
                Attempt::Ollama(target) => {
                    let config = MemoryRequestConfig {
                        user_name: context.user_name.copy(budget)?, character_name: context.character_name, direct: plan.direct,
                        ollama: CapturedOllamaConfig { host: &target.host, model: &target.model, streaming: target.streaming,
                            think: target.think, browser_user_agent: &target.user_agent },
                    };
                    if target.streaming {
                        Box::pin(stream_ollama(request, &config, &context, cancel)).await?
                    } else {
                        sub_request::execute(request, &config, context.limits, budget, cancel, context.hypa_v3).await?
                    }
                }
                Attempt::Thrown(_) if cancel.is_cancelled() => aborted(budget)?,
                Attempt::Thrown(message) => HostReply::Failed { message: Text::from_units(message, budget)? },
                Attempt::Compatible(provider) => send(provider, request, &context, &plan.http_error_prefix, cancel,
                    &mut attempts, &mut server_error, plan.direct).await?,
            };
            let mut model = None;
            let advance = match &reply {
                // requestChatData only checks a buffered success for banned characters or a blank fallback.
                HostReply::Llm(Ok(output)) if output.shape == OutputShape::Text => {
                    let text = output.texts.first().ok_or_else(|| invalid("aux-output"))?;
                    if !plan.banned.is_empty() {
                        let value = text.units().collect::<Vec<_>>();
                        let mut banned = false;
                        for pattern in &plan.banned {
                            if pattern.test(&value, risunest_regex::engine::DEFAULT_MATCH_LIMITS, budget)? { banned = true; break; }
                        }
                        if banned {
                            attempts.after_banned();
                            // This sequential request repeats without a retry limit, retaining only the prompt and plan.
                            budget.clone().restart_interval()?;
                            continue;
                        }
                    }
                    let blank = plan.blank_fallback && text.trim(budget)?.len_units() == 0;
                    if !blank { model = target.explicit.clone(); }
                    if model.is_none() && matches!(target.attempt, Attempt::Ollama(_)) { model = Some("ollama-hosted".into()); }
                    blank
                }
                // Ollama HTTP errors throw in requestChatData. HypaV3 represents that throw as a failed dependency.
                HostReply::Llm(Err(failure)) => !matches!(target.attempt, Attempt::Ollama(_))
                    && failure.category != FailureCategory::Cancelled,
                _ => false,
            };
            if advance && index + 1 < count {
                let delay = attempts.fallback_wait_ms(server_error == Some(true));
                if delay != 0 && wait(cancel, delay).await.is_err() {
                    return Ok(Answer { reply: aborted(budget)?, model: None, server_error: None });
                }
                break;
            }
            return Ok(Answer { reply, model, server_error });
        }
    }
    Err(invalid("aux-request-model"))
}

fn invalid(reason: &'static str) -> StageError { StageError::Invalid(Cow::Borrowed(reason)) }

fn aborted(budget: &Budget) -> Result<HostReply, StageError> {
    Ok(sub_request::returned_cancelled(Text::from_str("Aborted", budget)?))
}

// The script sees the terminal snapshot only. Defer intermediate delivery until the provider finishes.
struct Accept;

#[async_trait]
impl OutputSink for Accept {
    fn stream_ready_at(&self) -> Option<tokio::time::Instant> { Some(tokio::time::Instant::now()) }
    fn stream_ready(&self) -> Option<ollama_transport::StreamReady> { None }
    async fn credit(&mut self) -> Result<(), ConsumerStop> { Ok(()) }
    async fn offer(&mut self, _: Arc<Snapshot>) -> OfferResult { OfferResult::Accepted }
}

async fn stream_ollama(request: &SubRequest, config: &MemoryRequestConfig<'_>, context: &AuxContext<'_>, cancel: &Cancellation)
    -> Result<HostReply, StageError> {
    let budget = context.budget;
    if cancel.is_cancelled() { return aborted(budget); }
    let body = sub_request::body(request, config, true, budget)?;
    let transport = TransportContext { budget: budget.clone(), cancel: cancel.clone(), interceptors: None };
    let mut sink = Accept;
    let mut delivery = Delivery::new(&transport, &mut sink);
    let result = ollama_transport::streamed_sub_request(&body, &config.ollama, context.limits, &mut delivery).await;
    match result {
        Ok(()) => completed(delivery.settle(Ok(())).last_accepted, budget, cancel),
        Err(error) => sub_request::failure(error, Text::from_str(THROWN_ABORT, budget)?, false, budget),
    }
}

fn completed(reply: Option<Arc<Snapshot>>, budget: &Budget, cancel: &Cancellation) -> Result<HostReply, StageError> {
    if cancel.is_cancelled() { return aborted(budget); }
    let reply = reply.ok_or_else(|| invalid("aux-delivery"))?;
    let Ir::Text(text) = &reply.value else { return Err(invalid("aux-output")); };
    let shape = if reply.buffered { OutputShape::Text } else { OutputShape::Streamed };
    Ok(HostReply::Llm(Ok(ProviderOutput { texts: vec![text.copy(budget)?], shape,
        thoughts: Vec::new(), tool_calls: Vec::new(), usage: None, finish: None })))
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
    cancel: &Cancellation, attempts: &mut BufferedAttempts, server_error: &mut Option<bool>, direct: bool) -> Result<HostReply, StageError> {
    let budget = context.budget;
    if cancel.is_cancelled() { return aborted(budget); }
    let mut messages = copy_messages(&request.messages, budget)?;
    if !direct { prepare::unescape_messages(&mut messages, budget)?; }
    if let CompatibleProvider::Gemini(config) = provider { config.clear_retry_request(); }
    // A sub-request does not call the plugin body interceptors: the plan refuses a send that registered any.
    let transport = TransportContext { budget: budget.clone(), cancel: cancel.clone(), interceptors: None };
    let mut sink = Accept;
    let (outcome, returned) = loop {
        let may_retry = !direct && attempts.may_retry();
        let prompt = if matches!(provider, CompatibleProvider::Gemini(config) if config.has_retry_request()) { Vec::new() }
            else if !may_retry { std::mem::take(&mut messages) }
            else { copy_messages(&messages, budget)? };
        let (outcome, overloaded, allow_retry) = provider.generate(prompt, context.limits, &transport, &mut sink).await;
        if !allow_retry { break (outcome, false); }
        *server_error = if overloaded { Some(true) }
            else if matches!(provider, CompatibleProvider::Anthropic(_))
                && matches!(outcome.settlement, Settlement::Failed(Failure::Provider { category: "http", .. })) { Some(false) }
            else { None };
        let Settlement::Failed(failure) = &outcome.settlement else { break (outcome, true); };
        // A direct call skips requestChatData's retry policy. Gemini can repeat its own wire request inside requestGoogle.
        if direct && !matches!(provider, CompatibleProvider::Gemini(config) if config.has_retry_request()) {
            break (outcome, true);
        }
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
        Settlement::Normal => completed(outcome.last_accepted, budget, cancel),
        // requestGoogle calls fetchNative, which rejects when the signal aborts the request.
        Settlement::Cancelled(_) if gemini => Ok(HostReply::Failed { message: Text::from_str(THROWN_ABORT, budget)? }),
        Settlement::Cancelled(_) => aborted(budget),
        Settlement::ConsumerCancelled => Err(invalid("aux-delivery")),
        // A thrown fetch or stream read cannot advance to another fallback model.
        Settlement::Failed(failure) if !returned => match failed(failure, http_error_prefix, budget)? {
            HostReply::Llm(Err(ProviderFailure { sdk_message: Some(message), .. })) => Ok(HostReply::Failed { message }),
            HostReply::Unsupported(reason) => Ok(HostReply::Failed { message: Text::from_str(&reason, budget)? }),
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

// A WebView request owns its cancellation independently of any Send running on the same conversation.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Request {
    pub(super) request_id: String,
    mode: String,
    messages: Vec<Value>,
    options: Overrides,
    expected_revision: i64,
    character_id: Option<String>,
    conversation_id: Option<String>,
    effective_preset_id: Option<String>,
    host: HostCapture,
}

#[derive(Serialize)]
#[serde(untagged)]
pub(crate) enum Response {
    Unsupported { unsupported: String },
    Success {
        #[serde(rename = "type")]
        kind: &'static str,
        result: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
    Failure {
        #[serde(rename = "type")]
        kind: &'static str,
        result: String,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        thrown: bool,
        #[serde(rename = "failByServerError", skip_serializing_if = "Option::is_none")]
        server_error: Option<bool>,
    },
}

impl From<PreparationError> for Response {
    fn from(error: PreparationError) -> Self { Self::refused(error) }
}

impl Response {
    pub(super) fn aborted() -> Self { Self::fail("Aborted".into(), false, None) }

    fn fail(result: String, thrown: bool, server_error: Option<bool>) -> Self {
        Self::Failure { kind: "fail", result, thrown, server_error }
    }

    fn refused(error: PreparationError) -> Self {
        let unsupported = match error {
            PreparationError::Unsupported(field) => field,
            _ => "requestBuild".into(),
        };
        Self::Unsupported { unsupported }
    }
}

#[derive(Default)]
struct Registry {
    running: HashMap<String, Cancellation>,
    early: VecDeque<String>,
}

static REGISTRY: LazyLock<Mutex<Registry>> = LazyLock::new(Default::default);

pub(super) struct Registration { id: String, pub(super) cancel: Cancellation }

impl Registration {
    pub(super) fn start(id: &str) -> StoreResult<Self> {
        let mut requests = REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if id.is_empty() || id.len() > 128 || requests.running.contains_key(id) {
            return Err(StoreError::Validation { message: "native-generation:aux-request-id".into() });
        }
        let cancel = Cancellation::new();
        if let Some(index) = requests.early.iter().position(|key| key == id) {
            requests.early.remove(index);
            cancel.cancel();
        }
        requests.running.insert(id.into(), cancel.clone());
        Ok(Self { id: id.into(), cancel })
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner).running.remove(&self.id);
    }
}

pub(super) fn cancel(id: String) {
    let mut requests = REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(cancel) = requests.running.get(&id) {
        cancel.cancel();
    } else if !id.is_empty() && id.len() <= 128 {
        // IPC can deliver the cancel first. Bound the IDs left behind by cancels that arrived after completion.
        if requests.early.len() == 128 { requests.early.pop_front(); }
        requests.early.push_back(id);
    }
}

fn screen_triggers(triggers: &[Value]) -> Result<(), PreparationError> {
    for trigger in triggers {
        if trigger["type"] == "request" { return Err(unsupported("triggers")); }
        let effects = array(&trigger["effect"]);
        if effects.first().is_some_and(|effect| effect["type"] == "triggerlua") {
            if effects.len() > 1 { return Err(unsupported("triggers")); }
            if super::lua_admission::has_request_listener(effects[0]["code"].as_str().unwrap_or_default()) {
                return Err(unsupported("lua-edit-request"));
            }
        }
    }
    Ok(())
}

pub(super) fn screen_request(snapshot: &PreparationSnapshot, db: &Value, budget: &Budget) -> Result<(), PreparationError> {
    prepare::plugin_participation(db, snapshot.host.as_ref(), true, false)?;
    if snapshot.host.as_ref().and_then(|host| host.plugins.as_ref()).is_some_and(|p| !p.mcp_ids.is_empty()) {
        return Err(unsupported("tools"));
    }
    if truth(&db["enableCustomFlags"]) { return Err(unsupported("customFlags")); }
    if truth(&snapshot.preset["jsonSchemaEnabled"]) { return Err(unsupported("jsonSchema")); }
    screen_triggers(array(&snapshot.history.character["triggerscript"]))?;
    let source = profile::provider_record(db, false, &["modules", "moduleIntergration", "enabledModules"], budget).map_err(budget_refusal)?;
    let character = prepare::ir_value(&snapshot.history.character["modules"], 0, budget).map_err(budget_refusal)?;
    let chat = prepare::ir_value(&snapshot.history.conversation["modules"], 0, budget).map_err(budget_refusal)?;
    let (_, bound) = super::inputs::selected_persona(db, &snapshot.history.conversation);
    let bound = bound.map(|persona| prepare::ir_value(persona, 0, budget)).transpose().map_err(budget_refusal)?;
    let sources = ModuleSources { root: &source, character_modules: Some(&character), chat_modules: Some(&chat), bound_persona: bound.as_ref() };
    for module in select_conversation_modules(&sources, budget).map_err(budget_refusal)? {
        if let Some(mcp) = module.get(b"mcp", budget).map_err(budget_refusal)? {
            if mcp.get(b"url", budget).map_err(budget_refusal)?.is_some_and(Ir::truthy) { return Err(unsupported("tools")); }
        }
        if let Some(triggers) = module.get(b"trigger", budget).map_err(budget_refusal)?.and_then(stored) {
            screen_triggers(array(&triggers))?;
        }
    }
    Ok(())
}

// runLLMModel calls requestChatDataMain directly. It selects exactly one provider and returns its own result shape.
fn direct_plan(mode: &'static str, options: &Overrides, snapshot: &PreparationSnapshot, db: &Value, user_agent: &str)
    -> Result<AuxPlan, Response> {
    let host = snapshot.host.as_ref();
    prepare::plugin_participation(db, host, false, false)?;
    let id = match options.static_model.as_deref().filter(|id| !id.is_empty()) {
        Some(id) => id,
        None => {
            let id = model_id(mode, snapshot, db).as_str().ok_or_else(|| model_refusal(mode))?;
            // The current page may have selected a different provider since the last save.
            if options.expected_model.as_deref() != Some(id) { return Err(model_refusal(mode).into()); }
            id
        }
    };
    if options.block_plugins && id.starts_with("pluginmodel:::") {
        return Err(Response::fail("Plugin calls are blocked by the caller.".into(), false, None));
    }
    // The page owns the provider permission check and can transfer a live stream back to the caller.
    if id == "custom" || id.starts_with("pluginmodel:::") { return Err(model_refusal(mode).into()); }
    // The hosted Ollama sub-request builds messages without the flag-dependent reformatter.
    if id == "ollama-hosted" && truth(&db["enableCustomFlags"]) { return Err(unsupported("customFlags").into()); }
    let attempt = resolve_attempt(mode, id, options, snapshot, db, host, user_agent)?;
    let http_error_prefix = host.and_then(HostCapture::http_error_prefix).unwrap_or(DEFAULT_HTTP_ERROR_PREFIX).into();
    Ok(AuxPlan { mode, direct: true, http_error_prefix, targets: vec![Target { explicit: None, attempt }],
        blank_fallback: false, banned: Vec::new() })
}

pub(super) struct Prepared {
    plan: AuxPlan,
    request: SubRequest,
    budget: Budget,
    user_name: Text,
    character_name: Option<Text>,
}

impl Request {
    fn read(&self, store: &PersistentStore, lease: &str) -> StoreResult<Option<PreparationSnapshot>> {
        let root = store.read_root(Some(lease))?.value;
        let selected = match &self.effective_preset_id {
            Some(id) => Some(id.clone()),
            None => store.generation_selected_preset_at_lease(&root, lease)?,
        };
        let Some(id) = selected.as_ref() else { return Ok(None) };
        let Some(preset) = store.read_preset(id, Some(lease))? else { return Ok(None) };
        let mut character = serde_json::json!({});
        let mut conversation = serde_json::json!({});
        if let Some(id) = self.character_id.as_ref() {
            let Some(card) = store.read_character(id, Some(lease))? else { return Ok(None) };
            character = card.value;
            if let Some(chat) = self.conversation_id.as_ref() {
                let Some(metadata) = store.read_conversation_metadata(id, chat, Some(lease))? else { return Ok(None) };
                conversation = metadata.value.conversation;
            }
        }
        let history = StoredHistory { revision: self.expected_revision, character, conversation, messages: Vec::new(), window: None };
        Ok(Some(PreparationSnapshot { root, preset: preset.value, history, host: Some(self.host.clone()), selected_preset_id: selected,
            hypa_v3_window: None, mode: Default::default(), streaming: None, defer_streaming_display: None, record_units: None }))
    }

    pub(super) fn capture(self, store: &mut PersistentStore, user_agent: &str) -> StoreResult<Result<Prepared, Response>> {
        let lease = match store.acquire_revision(self.expected_revision) {
            Ok(token) => token.lease,
            Err(StoreError::RevisionConflict { .. }) => return Ok(Err(Response::refused(unsupported("requestBuild")))),
            Err(error) => return Err(error),
        };
        let snapshot = self.read(store, &lease);
        store.release_revision(&lease)?;
        let Some(snapshot) = snapshot? else { return Ok(Err(Response::refused(unsupported("requestBuild")))) };
        Ok(self.prepare(snapshot, user_agent))
    }

    fn prepare(self, snapshot: PreparationSnapshot, user_agent: &str) -> Result<Prepared, Response> {
        let mode = ["model", "submodel", "memory", "emotion", "translate", "otherAx"].into_iter()
            .find(|mode| *mode == self.mode).ok_or_else(|| unsupported("model"))?;
        let budget = Budget::new(OwnerLimits::production().compat, Arc::new(AtomicBool::new(false))).map_err(budget_refusal)?;
        let db = effective_settings(&snapshot)?;
        let has_current_char = self.options.has_current_char;
        let plan = if self.options.direct {
            direct_plan(mode, &self.options, &snapshot, &db, user_agent)?
        } else {
            screen_request(&snapshot, &db, &budget)?;
            // The WebView cancels on changes to its live ban list. Never start with a different stored list.
            if array(&db["banCharacterset"]).iter().map(Value::as_str).ne(self.options.ban_characterset.iter().map(|s| Some(s.as_str()))) {
                return Err(unsupported("banCharacterset").into());
            }
            resolve(mode, self.options, &snapshot, &db, snapshot.host.as_ref(), user_agent)?
        };
        let mut messages = Vec::new();
        for raw in self.messages {
            if !array(&raw["multimodals"]).is_empty() { return Err(unsupported("requestBuild").into()); }
            let value = prepare::ir_value(&raw, 0, &budget).map_err(budget_refusal)?;
            messages.push(PromptMessage::from_value(value, &budget).map_err(|_| unsupported("requestBuild"))?);
        }
        let request = SubRequest { mode: Text::from_str(mode, &budget).map_err(budget_refusal)?, messages, options: Ir::Undefined };
        let names = prepare::names(&snapshot, &db, &budget)?;
        let user_name = Text::from_str(&names.user_name, &budget).map_err(budget_refusal)?;
        let character_name = has_current_char.then(|| Text::from_str(&names.character_name, &budget)).transpose().map_err(budget_refusal)?;
        Ok(Prepared { plan, request, budget, user_name, character_name })
    }
}

impl Prepared {
    pub(super) async fn execute(mut self, cancel: &Cancellation) -> Response {
        let context = AuxContext { limits: OwnerLimits::production().transport, budget: &self.budget, user_name: &self.user_name,
            character_name: self.character_name.as_ref(), hypa_v3: false };
        let answer = run_targets(&mut self.plan, &self.request, context, cancel).await;
        if cancel.is_cancelled() { return Response::aborted(); }
        // No post-dispatch error can re-enter the WebView's request loop.
        match answer {
            Ok(Answer { reply: HostReply::Llm(Ok(output)), model, .. }) => Response::Success {
                kind: "success", result: saved_text(&output.texts[0]), model },
            Ok(Answer { reply: HostReply::Llm(Err(ProviderFailure { sdk_message: Some(message), .. })), server_error, .. }) =>
                Response::fail(saved_text(&message), false, server_error),
            Ok(Answer { reply: HostReply::Failed { message }, .. }) => Response::fail(saved_text(&message), true, None),
            _ => Response::fail("Invalid auxiliary model response".into(), false, None),
        }
    }
}

#[cfg(test)]
#[path = "aux_request_tests.rs"]
mod tests;
