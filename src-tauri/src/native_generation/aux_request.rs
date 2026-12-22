use super::{
    anthropic_transport,
    cbs::{uses_unavailable_registration, HostCapture, PluginProvider},
    chat_template::{self, ChatTemplate},
    gemini_transport::GeminiConfig,
    host_port::{HostCall, HostPort},
    inputs::{array, effective_settings, truth, unsupported, PreparationError, PreparationSnapshot, SendMode},
    memory,
    mistral_transport::MistralConfig,
    ollama_decode::Cancellation,
    ollama_transport::{self, CapturedOllamaConfig, CloudRequest, ConsumerStop, Delivery, Failure, OfferResult, OutputSink, Settlement, Snapshot, Think,
        TransportContext, TransportLimits},
    openai_transport,
    operation::StoredHistory,
    owner::{self, CompatibleProvider, OwnerLimits},
    plugin_transport::{self, PluginConfig},
    preparation_effects::{saved_text, stored},
    prepare::{self, PREPARATION_LIMITS},
    profile::{self, Profile, ProviderSource, TextModel},
    sub_request::{self, MemoryRequestConfig},
    tool_driver::{FollowUps, ToolLoopSettings, ToolSession},
    tool_entries::{Entry, Internal, Kind, ToolSelection, RISU_ACCESS},
    tool_records::ToolRecords,
    tools,
};
use crate::persistent_store::{PersistentStore, StoreError, StoreResult};
use async_trait::async_trait;
use risunest_ir::{
    chat::{MessageRole, PromptMessage, Role},
    provider::{FailureCategory, OutputShape, ProviderFailure, ProviderOutput},
    stage::{HostReply, PageCall, StageError, SubRequest},
    Budget, Error, Text, Value as Ir,
};
use risunest_providers::{
    anthropic::project as anthropic,
    catalog,
    common::{attempts::{AttemptRule, Next}, reformat},
    google::project as gemini,
    mistral::project as mistral,
    openai_compatible::{project as openai, BuildError},
};
use risunest_prompt::templates::json_schema::{convert_interface_to_schema, is_interface};
use risunest_records::modules::{select_conversation_modules, ModuleSources};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    future::Future,
    mem::{size_of, size_of_val},
    pin::Pin,
    sync::{atomic::AtomicBool, Arc, LazyLock, Mutex},
    time::Duration,
};

#[path = "aux_context.rs"]
mod aux_context;

pub(super) const BLOCKED_PLUGIN_MESSAGE: &str = "Plugin calls are blocked by the caller.";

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
    pub(super) fn fallback_wait_ms(&self, overloaded: bool) -> u32 {
        if overloaded && matches!(self, Self::Anthropic { .. }) { 1000 } else { 0 }
    }

    // A banned answer and a caller-blocked model both consume a try without a transport failure.
    pub(super) fn count_attempt(&mut self) {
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
    pub(super) temperature: Option<f64>,
    pub(super) bias: BTreeMap<String, Option<f64>>,
    pub(super) direct: bool,
    pub(super) expected_model: Option<String>,
    pub(super) expected_gen_time: Option<f64>,
    pub(super) expected_n_overrides: Vec<String>,
    pub(super) static_model: Option<String>,
    pub(super) block_plugins: bool,
    pub(super) use_streaming: bool,
    pub(super) force_streaming: bool,
    /// A page caller that also takes a streamed reply, and a plugin provider's stream.
    pub(super) accept_stream: bool,
    pub(super) has_current_char: bool,
    pub(super) ban_characterset: Vec<String>,
    pub(super) has_tools: bool,
    /// Offers the tools of `internal:risuai`, which the page lists and runs.
    pub(super) risu_access: bool,
    pub(super) has_schema: bool,
    pub(super) schema: Option<String>,
}

impl Overrides {
    fn streaming(&self, db: &Value) -> bool {
        self.force_streaming || (self.use_streaming && truth(&db["useStreaming"]))
    }
}

#[derive(Debug, Default)]
pub(super) struct BannedScripts(Vec<risunest_regex::engine::CompiledPattern>);

impl BannedScripts {
    pub(super) fn compile(db: &Value) -> Result<Self, PreparationError> {
        Self::from_scripts(array(&db["banCharacterset"]).iter().map(Value::as_str))
    }

    pub(super) fn from_names(names: &[String]) -> Result<Self, PreparationError> {
        Self::from_scripts(names.iter().map(|name| Some(name.as_str())))
    }

    fn from_scripts<'a>(scripts: impl Iterator<Item = Option<&'a str>>) -> Result<Self, PreparationError> {
        let mut patterns = Vec::new();
        let mut seen = BTreeSet::new();
        for entry in scripts {
            let script = entry.filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphabetic() || b == b'_'))
                .ok_or_else(|| unsupported("banCharacterset"))?;
            if !seen.insert(script) { continue; }
            let pattern = format!(r"\p{{Script={script}}}").encode_utf16().collect::<Vec<_>>();
            patterns.push(risunest_regex::engine::CompiledPattern::compile(&pattern, "gu").map_err(|_| unsupported("banCharacterset"))?);
        }
        Ok(Self(patterns))
    }

    pub(super) fn is_empty(&self) -> bool { self.0.is_empty() }

    pub(super) fn matches(&self, text: &Text, budget: &Budget) -> Result<bool, StageError> {
        if self.is_empty() { return Ok(false); }
        let value = text.units().collect::<Vec<_>>();
        for pattern in &self.0 {
            if pattern.test(&value, risunest_regex::engine::DEFAULT_MATCH_LIMITS, budget)? { return Ok(true); }
        }
        Ok(false)
    }

    fn retained_bytes(&self) -> usize {
        self.0.iter().map(|pattern| size_of_val(pattern) + pattern.compiled_bytes()).sum()
    }
}

// None keeps the snapshot until the first edit. An explicit empty list clears even a nonempty snapshot.
pub(super) type BanUpdates = tokio::sync::watch::Receiver<Option<Arc<BannedScripts>>>;

/// A deferred view must still own the turn before any new provider attempt, including a retry.
pub(super) type AttemptGuard = Arc<dyn Fn() -> Pin<Box<dyn Future<Output = bool> + Send>> + Send + Sync>;

async fn check_attempt(guard: Option<&AttemptGuard>, cancel: &Cancellation) -> Result<(), StageError> {
    if let Some(current) = guard {
        if cancel.is_cancelled() || !current().await || cancel.is_cancelled() { return Err(StageError::Cancelled); }
    }
    Ok(())
}

/// Receives the text so far of a streamed reply.
pub(super) type Progress = Arc<dyn Fn(String) + Send + Sync>;

/// One sub-request's model and provider settings, read from the reserved records.
pub(super) struct AuxPlan {
    pub(super) guard: Option<AttemptGuard>,
    progress: Option<Progress>,
    risu_access: bool,
    mode: &'static str,
    direct: bool,
    http_error_prefix: String,
    targets: Vec<Target>,
    blank_fallback: bool,
    banned: BannedScripts,
    before_request: bool,
    after_request: bool,
    body_intercepters: bool,
}

struct Target {
    explicit: Option<String>,
    deferred_schema: bool,
    first_system: bool,
    attempt: Attempt,
}

/// Postpones rendering a stored schema to dispatch, for a caller that holds the conversation state it reads.
pub(super) struct SchemaDeferral<'a> { host: Option<&'a HostCapture>, used: bool }

impl<'a> SchemaDeferral<'a> {
    fn new(snapshot: &'a PreparationSnapshot) -> Self { Self { host: snapshot.host.as_ref(), used: false } }

    /// Every source the target renders goes through here. One the parser cannot serve would otherwise fail only at
    /// dispatch, after hooks and earlier paid attempts.
    pub(super) fn render(&mut self, source: &Text) -> Result<(), BuildError> {
        if uses_unavailable_registration(&saved_text(source), self.host) { return Err(BuildError::Unsupported("cbs")); }
        self.used = true;
        Ok(())
    }
}

impl Target {
    fn new(attempt: Attempt, first_system: bool) -> Self {
        Self { explicit: None, deferred_schema: false, first_system, attempt }
    }
}

enum Attempt {
    Ollama(OllamaTarget),
    Compatible(CompatibleProvider),
    BlockedPlugin(u32),
    /// The request builder throws before anything is sent, with this message.
    Thrown(Vec<u16>),
}

struct OllamaTarget {
    host: String, model: String, streaming: bool, think: Option<Think>, user_agent: String,
    cloud: Option<CloudRequest>,
    additional: Option<Ir>,
    format: Option<risunest_providers::common::reformat::MessageFormat>,
}

impl Attempt {
    fn openai(&self) -> Option<&openai_transport::OpenAiConfig> {
        match self {
            Self::Compatible(CompatibleProvider::OpenAiCompatible(config)) => Some(config),
            _ => None,
        }
    }

    fn intercepts_body(&self) -> bool {
        matches!(self, Self::Ollama(OllamaTarget { cloud: Some(_), .. }) |
            Self::Compatible(CompatibleProvider::OpenAiCompatible(_) | CompatibleProvider::Anthropic(_) |
                CompatibleProvider::Gemini(_) | CompatibleProvider::Mistral(_)))
    }

    fn can_replace_after(&self) -> bool {
        match self {
            Self::Ollama(target) => !target.streaming,
            Self::Compatible(CompatibleProvider::OpenAiCompatible(config)) => !config.is_streaming(),
            Self::Compatible(CompatibleProvider::Anthropic(config)) => !config.is_streaming(),
            Self::Compatible(CompatibleProvider::Gemini(config)) => !config.is_streaming(),
            Self::Compatible(_) => true,
            Self::BlockedPlugin(_) | Self::Thrown(_) => false,
        }
    }
}

impl AuxPlan {
    pub(super) fn set_template_names(&mut self, character: &str, user: &str) {
        for target in &mut self.targets {
            match &mut target.attempt {
                Attempt::Compatible(CompatibleProvider::OpenAiCompatible(config)) => {
                    if let Some(template) = &mut config.instruct_template {
                        template.set_names(Some(character.to_owned()), user.to_owned());
                    }
                }
                Attempt::Compatible(CompatibleProvider::TextTemplate(config)) =>
                    config.set_names(Some(character.to_owned()), user.to_owned()),
                _ => {}
            }
        }
    }

    /// Emotion token IDs depend on the main tokenizer and the history at the end of the primary turn.
    pub(super) fn set_bias(&mut self, bias: &BTreeMap<u32, f64>, budget: &Budget) -> Result<(), Error> {
        for target in &mut self.targets {
            if let Attempt::Compatible(CompatibleProvider::OpenAiCompatible(config)) = &mut target.attempt {
                let pairs = bias.iter().map(|(id, value)| Ok((Text::from_str(&id.to_string(), budget)?, *value)))
                    .collect::<Result<Vec<_>, Error>>()?;
                config.set_chat_bias(pairs);
            }
        }
        Ok(())
    }

    pub(super) fn needs_plugin_port(&self) -> bool {
        self.before_request || self.after_request || self.body_intercepters || self.risu_access
            || self.targets.iter().any(|target| matches!(target.attempt, Attempt::Compatible(CompatibleProvider::Plugin(_))))
    }

    /// The heap the plan holds outside any budget.
    pub(super) fn retained_bytes(&self) -> usize {
        self.http_error_prefix.len() + self.banned.retained_bytes() + self.targets.iter().map(|target| {
            let bytes = match &target.attempt {
                Attempt::Ollama(target) => target.host.len() + target.model.len() + target.user_agent.len()
                    + target.cloud.as_ref().map_or(0, CloudRequest::retained_bytes)
                    + target.format.as_ref().map_or(0, |format| format.flag_bytes()),
                Attempt::Compatible(CompatibleProvider::OpenAiCompatible(config)) => size_of_val(config.as_ref())
                    + config.instruct_template.as_ref().map_or(0, |template| {
                        let (character, user) = template.names();
                        character.len() + user.len() + template.retained_host_bytes()
                    }),
                Attempt::Compatible(CompatibleProvider::Anthropic(config)) => size_of_val(config.as_ref()),
                Attempt::Compatible(CompatibleProvider::Gemini(config)) => size_of_val(config.as_ref()),
                Attempt::Compatible(CompatibleProvider::Mistral(config)) => size_of_val(config.as_ref()),
                Attempt::Compatible(CompatibleProvider::TextTemplate(config)) => size_of_val(config.as_ref()) + config.retained_name_bytes(),
                Attempt::Compatible(CompatibleProvider::NovelAi(config)) => size_of_val(config.as_ref()) + config.retained_name_bytes(),
                Attempt::Compatible(CompatibleProvider::NovelList(config)) => size_of_val(config.as_ref()) + config.retained_name_bytes(),
                Attempt::Compatible(CompatibleProvider::LegacyInstruct(config)) => size_of_val(config.as_ref()),
                Attempt::Compatible(CompatibleProvider::Echo(config)) => size_of_val(config.as_ref()) + config.retained_name_bytes(),
                Attempt::Compatible(CompatibleProvider::Cohere(config)) => size_of_val(config.as_ref()),
                Attempt::Compatible(CompatibleProvider::Plugin(config)) => size_of_val(config.as_ref()) + config.retained_bytes(),
                Attempt::BlockedPlugin(_) | Attempt::Compatible(CompatibleProvider::BlockedPlugin(_)) => 0,
                Attempt::Thrown(message) => message.len() * size_of::<u16>(),
            };
            size_of::<Target>() + target.explicit.as_ref().map_or(0, String::len) + bytes
        }).sum::<usize>()
    }

    #[cfg(test)]
    pub(super) fn ollama(host: &str, model: &str, user_agent: &str) -> Self {
        let attempt = Attempt::Ollama(OllamaTarget { host: host.into(), model: model.into(), streaming: false, think: None,
            user_agent: user_agent.into(), cloud: None, additional: None, format: None });
        Self { guard: None, progress: None, risu_access: false, mode: "memory", direct: false, http_error_prefix: DEFAULT_HTTP_ERROR_PREFIX.into(), targets: vec![Target::new(attempt, false)],
            blank_fallback: false, banned: BannedScripts::default(), before_request: false, after_request: false, body_intercepters: false }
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
    if let Some(id) = super::inputs::separate_model(mode, &db["seperateModelsForAxModels"], &db["seperateModels"]) { return id; }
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

fn budget_refusal<E>(_: E) -> PreparationError { unsupported("requestBudget") }

/// The plan of a `requestChatData` call in `mode`, or the refusal of a request the native transports do not send as TS
/// would. `db` is the effective settings of the reserved records.
pub(super) fn resolve(mode: &'static str, overrides: Overrides, snapshot: &PreparationSnapshot, db: &Value,
    host: Option<&HostCapture>, user_agent: &str) -> Result<AuxPlan, PreparationError> {
    if overrides.streaming(db) { return Err(unsupported("useStreaming")); }
    resolve_targets(mode, &overrides, snapshot, db, host, user_agent, Caller::Auxiliary)
}

/// Post-commit views run after the preparation plugin port closes.
pub(super) fn resolve_view(mode: &'static str, overrides: Overrides, snapshot: &PreparationSnapshot, db: &Value,
    user_agent: &str, budget: &Budget) -> Result<AuxPlan, PreparationError> {
    screen_request(snapshot, db, budget)?;
    let plan = resolve(mode, overrides, snapshot, db, snapshot.host.as_ref(), user_agent)?;
    if plan.needs_plugin_port() { return Err(unsupported("plugins")); }
    Ok(plan)
}

/// Declarative Start triggers can also consume a stream, collected into one final text.
pub(super) fn resolve_script(mode: &'static str, overrides: Overrides, snapshot: &PreparationSnapshot, db: &Value,
    host: Option<&HostCapture>, user_agent: &str) -> Result<AuxPlan, PreparationError> {
    resolve_targets(mode, &overrides, snapshot, db, host, user_agent, Caller::Script)
}

// A memory stage needs complete history to render a summary against the live prompt.
pub(super) fn resolve_summary(snapshot: &PreparationSnapshot, db: &Value, user_agent: &str) -> Result<AuxPlan, PreparationError> {
    let full = snapshot.history.window.is_none() && snapshot.hypa_v3_window.is_none();
    summary_plan(snapshot, db, user_agent, full)
}

// Reopening a proposed suffix must still consider the full-history plan.
pub(super) fn summary_uses_schema_cbs(snapshot: &PreparationSnapshot, db: &Value) -> bool {
    summary_plan(snapshot, db, "", true).is_ok_and(|plan| plan.targets.iter().any(|target| target.deferred_schema))
}

fn summary_plan(snapshot: &PreparationSnapshot, db: &Value, user_agent: &str, full: bool) -> Result<AuxPlan, PreparationError> {
    let overrides = Overrides { no_multi_gen: true, ..Default::default() };
    resolve_targets("memory", &overrides, snapshot, db, snapshot.host.as_ref(), user_agent, Caller::Summary { full })
}

enum Caller { Standalone, Auxiliary, Script, Summary { full: bool } }

fn resolve_targets(mode: &'static str, overrides: &Overrides, snapshot: &PreparationSnapshot, db: &Value,
    host: Option<&HostCapture>, user_agent: &str, caller: Caller) -> Result<AuxPlan, PreparationError> {
    if overrides.has_schema != overrides.schema.is_some()
        || (overrides.has_schema && (!matches!(caller, Caller::Standalone) || mode != "translate")) {
        return Err(unsupported("jsonSchema"));
    }
    if overrides.has_tools { return Err(unsupported("tools")); }
    let banned = BannedScripts::compile(db)?;
    let schema_cbs = match caller {
        Caller::Standalone => true,
        Caller::Script => snapshot.history.window.is_none() && snapshot.hypa_v3_window.is_none(),
        Caller::Summary { full } => full,
        Caller::Auxiliary => false,
    };
    let providers = host.and_then(|host| host.plugins.as_ref()).filter(|report| report.settled)
        .map(|report| if matches!(caller, Caller::Script) { report.script_providers.as_slice() } else { report.aux_providers.as_slice() })
        .unwrap_or_default();
    // The empty sentinel appended by requestChatData selects the mode model only at index zero.
    let fallback = array(&db["fallbackModels"][mode]);
    let single = overrides.static_model.as_deref().filter(|id| !id.is_empty());
    let mut targets = Vec::new();
    for explicit in profile::ordered_targets(fallback, single) {
        let id = explicit.or_else(|| model_id(mode, snapshot, db).as_str()).ok_or_else(|| model_refusal(mode))?;
        let mut defer = SchemaDeferral::new(snapshot);
        let mut target = resolve_attempt(mode, id, overrides, snapshot, db, providers, user_agent, schema_cbs.then_some(&mut defer))?;
        target.deferred_schema = defer.used;
        // Only runLLMModel returns the provider's buffered choices directly to the caller.
        if target.attempt.openai().and_then(|config| config.multi_gen_count()).is_some() { return Err(unsupported("multiGen")); }
        target.explicit = explicit.map(str::to_owned);
        targets.push(target);
    }
    let http_error_prefix = host.and_then(HostCapture::http_error_prefix).unwrap_or(DEFAULT_HTTP_ERROR_PREFIX).into();
    let blank_fallback = single.is_none() && !fallback.is_empty() && truth(&db["fallbackWhenBlankResponse"]);
    let after_request = host.is_some_and(|host| host.has_after_request(false)) && targets.iter().any(|target| target.attempt.can_replace_after());
    let body_intercepters = host.is_some_and(HostCapture::has_body_intercepters) && targets.iter().any(|target| target.attempt.intercepts_body());
    Ok(AuxPlan { guard: None, progress: None, risu_access: overrides.risu_access, mode, direct: false, http_error_prefix, targets, blank_fallback, banned,
        before_request: host.is_some_and(HostCapture::has_before_request), after_request, body_intercepters })
}

fn resolve_attempt(mode: &'static str, id: &str, overrides: &Overrides, snapshot: &PreparationSnapshot, db: &Value,
    providers: &[PluginProvider], user_agent: &str, defer_schema: Option<&mut SchemaDeferral<'_>>) -> Result<Target, PreparationError> {
    if catalog::is_gemini_image_model(id) { return Err(model_refusal(mode)); }
    if overrides.block_plugins && id.starts_with("pluginmodel:::") {
        let retries = snapshot.root["requestRetrys"].as_f64().unwrap_or(2.0) as u32;
        return Ok(Target::new(Attempt::BlockedPlugin(retries), false));
    }
    let profile = if id == "custom" || id.starts_with("pluginmodel:::") {
        Profile::Plugin
    } else {
        Profile::select_model(Some(id), &snapshot.preset, &snapshot.root).map_err(|error| match error {
            PreparationError::Unsupported(name) if name == "model" => model_refusal(mode),
            error => error,
        })?
    };
    let transport = profile.transport(&snapshot.root);
    if overrides.schema.is_some() && !matches!(transport,
        Profile::OpenAiCompatible | Profile::Gemini | Profile::Anthropic | Profile::Mistral) {
        return Err(unsupported("jsonSchema"));
    }
    let streaming = transport.check_streaming(SendMode::Ordinary, &snapshot.root, overrides.streaming(db))?;
    if profile != Profile::Ollama { screen(transport, id, snapshot, db)?; }
    let format = if transport.is_ollama() {
        let budget = Budget::new(PREPARATION_LIMITS, Arc::new(AtomicBool::new(false))).map_err(budget_refusal)?;
        ollama_transport::message_format(snapshot, transport == Profile::OllamaCloud, &budget)?
    } else { None };
    let ollama = match transport {
        Profile::Ollama => {
            let config = memory::ollama_config(db, user_agent).map_err(|_| model_refusal(mode))?;
            OllamaTarget { host: config.host.into(), model: config.model.into(), streaming, think: config.think,
                user_agent: user_agent.into(), cloud: None, additional: ollama_transport::additional(db)?, format }
        }
        Profile::OllamaCloud => {
            let config = super::service::capture_ollama(&snapshot.root, streaming, profile)?;
            OllamaTarget { host: config.host, model: config.model, streaming, think: config.think,
                user_agent: user_agent.into(), cloud: config.cloud, additional: config.additional, format }
        }
        _ => return compatible(transport, id, mode, overrides, snapshot, providers, streaming, defer_schema),
    };
    // Ollama applies its full MessageFormat here in the dispatcher, before either transport.
    Ok(Target::new(Attempt::Ollama(ollama), false))
}

// The settings each compatible request reads that its native build does not reproduce.
fn screen(profile: Profile, id: &str, snapshot: &PreparationSnapshot, db: &Value) -> Result<(), PreparationError> {
    match profile {
        // A Messages batch returns a stream even for a caller that requested a buffered sub-request.
        Profile::Anthropic => if id != "ollama-cloud" && !catalog::is_bedrock_claude(id) && truth(&db["claudeBatching"]) {
            return Err(unsupported("useStreaming"));
        },
        Profile::OpenAiCompatible => {
            if profile::uses_responses(id, &snapshot.preset, &snapshot.root) {
                super::tool_entries::admit_model_tools(db)?;
            } else if id != "reverse_proxy" && truth(&db["cipherChat"]) {
                return Err(unsupported("cipherChat"));
            }
        }
        Profile::Gemini => {
            // Sub-requests have no destination for generated inlays.
            if truth(&snapshot.preset["outputImageModal"]) { return Err(unsupported("outputImageModal")); }
        }
        Profile::Mistral | Profile::Ollama | Profile::OllamaCloud | Profile::TextTemplate(_) | Profile::NovelAi
            | Profile::NovelList | Profile::LegacyInstruct | Profile::Echo | Profile::Cohere | Profile::Plugin => {}
    }
    Ok(())
}

fn request_schema(source: &dyn catalog::Source, explicit: Option<&str>, send_schema: bool, budget: &Budget,
    defer_schema: Option<&mut SchemaDeferral<'_>>) -> Result<(Option<Ir>, Option<Text>), BuildError> {
    match (static_schema(source, explicit, send_schema, budget), defer_schema) {
        (Err(BuildError::Unsupported("jsonSchema")), Some(defer)) if explicit.is_none() => {
            let text = |name: &str| source.get(name).unwrap_or(&Ir::Undefined).stored_text(budget);
            if send_schema {
                if let Some(schema) = text("jsonSchema")?.filter(is_interface) { defer.render(&schema)?; }
            }
            if let Some(extract) = text("extractJson")? { defer.render(&extract)?; }
            // Validate all other provider settings now. The live schema replaces this value before dispatch.
            Ok((send_schema.then_some(Ir::Null), None))
        }
        (result, _) => result,
    }
}

// Literal JSON bypasses rendering, even inside descriptions. A caller that names its schema reads the whole reply.
fn static_schema(source: &dyn catalog::Source, explicit: Option<&str>, send_schema: bool, budget: &Budget)
    -> Result<(Option<Ir>, Option<Text>), BuildError> {
    if explicit.is_none() && !source.get("jsonSchemaEnabled").is_some_and(Ir::truthy) { return Ok((None, None)); }
    let text = |name: &str| source.get(name).unwrap_or(&Ir::Undefined).stored_text(budget);
    let dynamic = |value: &Text| risunest_cbs_experimental::cbs::parser::has_cbs_syntax(&value.units().collect::<Vec<_>>());
    let schema = if send_schema {
        let input = match explicit {
            Some(input) => Text::from_str(input, budget)?,
            None => text("jsonSchema")?.map_or_else(|| Text::from_str("", budget), Ok)?,
        };
        match convert_interface_to_schema(&input, budget, |input| {
            if dynamic(input) { return Err(StageError::Unsupported("jsonSchema".into())); }
            Ok(input.copy(budget)?)
        }) {
            Ok(schema) => Some(schema),
            Err(StageError::Invalid(message)) => return Err(BuildError::Thrown(Text::from_str(&message, budget)?)),
            Err(StageError::Unsupported(_)) => return Err(BuildError::Unsupported("jsonSchema")),
            Err(_) => return Err(BuildError::Unsupported("requestBudget")),
        }
    } else { None };
    if explicit.is_some() { return Ok((schema, None)); }
    let extract = text("extractJson")?.filter(|key| key.len_units() != 0);
    if extract.as_ref().is_some_and(dynamic) { return Err(BuildError::Unsupported("jsonSchema")); }
    Ok((schema, extract))
}

fn compatible(profile: Profile, id: &str, mode: &'static str, overrides: &Overrides, snapshot: &PreparationSnapshot,
    providers: &[PluginProvider], streaming: bool, defer_schema: Option<&mut SchemaDeferral<'_>>) -> Result<Target, PreparationError> {
    let instruct = profile::uses_instruct(Some(id), &snapshot.preset);
    let mut provider_fields;
    let fields = match profile {
        Profile::Anthropic => {
            let fields = if id == "ollama-cloud" { anthropic::OLLAMA_CLOUD_FIELDS } else { anthropic::FIELDS };
            // Claude extracts only buffered replies, by the stored schema. Bedrock always buffers.
            if overrides.schema.is_some() || (streaming && !catalog::is_bedrock_claude(id)) { fields } else {
                provider_fields = [fields, &["jsonSchemaEnabled", "extractJson", "jsonSchema"]].concat();
                &provider_fields
            }
        }
        Profile::Gemini => {
            provider_fields = [gemini::FIELDS, &["jsonSchema", "extractJson"]].concat();
            &provider_fields
        }
        Profile::Mistral => mistral::FIELDS,
        Profile::Plugin => plugin_transport::FIELDS,
        Profile::OpenAiCompatible => {
            provider_fields = openai::FIELDS.to_vec();
            provider_fields.push("jsonSchema");
            if instruct { provider_fields.extend_from_slice(&chat_template::FIELDS); }
            if id == "ollama-cloud" { provider_fields.extend_from_slice(openai::OLLAMA_CLOUD_FIELDS); }
            if streaming { provider_fields.extend(["localNetworkMode", "localNetworkTimeoutSec"]); }
            &provider_fields
        }
        // Only runLLMModel accepts NovelList's per-line speakers. Other callers expect one text.
        Profile::NovelList if overrides.direct => risunest_providers::novellist::project::FIELDS,
        Profile::Ollama | Profile::OllamaCloud | Profile::NovelList => return Err(model_refusal(mode)),
        _ => {
            provider_fields = profile::text_fields(profile);
            &provider_fields
        }
    };
    let budget = Budget::new(PREPARATION_LIMITS, Arc::new(AtomicBool::new(false))).map_err(budget_refusal)?;
    let fields = profile::request_fields(snapshot, id, fields);
    let records = profile::ProviderRecords::capture(snapshot, &fields, &budget)?;
    let settings = records.settings(&budget)?;
    // Text builders distinguish caller overrides from the stored values, even within a single request.
    let text = matches!(profile, Profile::TextTemplate(_) | Profile::NovelAi | Profile::LegacyInstruct | Profile::Echo | Profile::Cohere);
    let max_tokens = if text { None } else { overrides.max_tokens };
    let target = ProviderSource::new(&settings, &fields, &budget).map_err(budget_refusal)?
        .with_main_plugin(snapshot)
        .with_defaults(&budget).map_err(budget_refusal)?
        .for_target(profile, id, max_tokens, &budget).map_err(budget_refusal)?;
    if profile == Profile::Plugin {
        let provider = providers.iter().find(|provider| provider.matches_model(id, &snapshot.preset, &snapshot.root))
            .ok_or_else(|| model_refusal(mode))?;
        let config = PluginConfig::capture(&target, &budget, id, mode, provider)?;
        let first_system = profile::first_system_only(id, &target, Some(&config), &budget)?;
        return Ok(Target::new(Attempt::Compatible(CompatibleProvider::Plugin(Box::new(config))), first_system));
    }
    let first_system = profile::first_system_only(id, &target, None, &budget)?;
    if profile == Profile::NovelList {
        let provider = profile::novellist_config(&target, snapshot, &budget)?;
        return Ok(Target::new(Attempt::Compatible(provider), first_system));
    }
    // The request builders replay `<tool_call>` markers from the conversation being sent, as `decodeToolCall` reads it.
    let records = || ToolRecords::capture(&snapshot.history.conversation);
    let built = (|| -> Result<CompatibleProvider, BuildError> {
        if text {
            return profile::text_config_in_mode(profile, &target, snapshot, mode, overrides.max_tokens, overrides.temperature, &budget);
        }
        // A one-message request shows what every request of this plan refuses or throws.
        let messages = vec![PromptMessage::new(Role::User, Text::from_str(".", &budget)?)];
        Ok(match profile {
            Profile::Anthropic => {
                // requestClaude registers Messages requests for retrieval caching in every mode, except on Bedrock.
                let config = profile::anthropic_config_in_mode(&target, mode, &budget, defer_schema)?
                    .with_streaming(streaming).with_retrieval_caching(truth(&snapshot.root["claudeRetrivalCaching"])).with_tool_records(records());
                anthropic_transport::build(messages, &config, &budget)?;
                CompatibleProvider::Anthropic(Box::new(config))
            }
            Profile::Gemini => {
                let mut config = GeminiConfig::new(gemini::project(&target, &budget)?, streaming).with_mode(mode).with_tool_records(records());
                let (schema, extract) = request_schema(&target, overrides.schema.as_deref(), true, &budget, defer_schema)?;
                config.set_schema(schema, extract);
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
                let mut config = profile::openai_config_in_mode(id, &target, &snapshot.root, mode, overrides.no_multi_gen, &budget)?
                    .with_streaming(streaming, profile::openai_stream_timeout(id, &target)).with_bias(bias).with_tool_records(records());
                if instruct {
                    let mut template = ChatTemplate::capture(&target, snapshot.host.as_ref(), &budget)?;
                    let names = profile::text_names(snapshot, &budget).map_err(|_| BuildError::Unsupported("requestBudget"))?;
                    template.set_names((!snapshot.history.character["name"].is_null()).then_some(names.character_name), names.user_name);
                    config.instruct_template = Some(template);
                }
                let (schema, extract) = request_schema(&target, overrides.schema.as_deref(), config.sends_schema(), &budget, defer_schema)?;
                config.set_schema(schema, extract);
                openai_transport::validate(messages, &mut config, &budget)?;
                CompatibleProvider::OpenAiCompatible(Box::new(config))
            }
        })
    })();
    match built {
        Ok(mut provider) => {
            if matches!(profile, Profile::TextTemplate(TextModel::Ooba | TextModel::Mancer)) {
                let stops = profile::local_stop_strings(snapshot, &budget)?;
                if stops.iter().flatten().any(|stop| risunest_cbs_experimental::cbs::parser::has_cbs_syntax(&stop.units().collect::<Vec<_>>())) {
                    return Err(unsupported("cbs"));
                }
                if let CompatibleProvider::TextTemplate(config) = &mut provider { config.set_stop_strings(stops); }
            }
            if overrides.risu_access {
                provider = provider.with_tool_loop(ToolLoopSettings { remember_tool_usage: false, ..profile::tool_loop_settings(&snapshot.root) });
            }
            Ok(Target::new(Attempt::Compatible(provider), first_system))
        }
        Err(BuildError::Thrown(message)) => Ok(Target::new(Attempt::Thrown(message.units().collect()), first_system)),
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
    pub(super) plugin_port: Option<Arc<HostPort>>,
}

/// `requestChatData` for one planned request: its attempts and retries, until a reply, a failure TS returns, or
/// `cancel`. A throw TS observes is [`HostReply::Failed`].
pub(super) async fn run(plan: &mut AuxPlan, request: &SubRequest, context: AuxContext<'_>, cancel: &Cancellation)
    -> Result<HostReply, StageError> {
    run_preparation(plan, request, context, cancel, None, None).await
}

pub(super) async fn run_preparation(plan: &mut AuxPlan, request: &SubRequest, context: AuxContext<'_>, cancel: &Cancellation,
    updates: Option<BanUpdates>, schema: Option<&mut prepare::RequestSchema>) -> Result<HostReply, StageError> {
    run_targets(plan, request, context, cancel, updates, schema, None).await.map(|answer| answer.reply)
}

#[derive(Default)]
struct FailureFlags {
    json_result: bool,
    server_error: Option<bool>,
    no_retry: bool,
}

struct Answer {
    reply: HostReply,
    model: Option<String>,
    flags: FailureFlags,
}

impl Answer {
    fn terminal(reply: HostReply) -> Self { Self { reply, model: None, flags: FailureFlags::default() } }
}

pub(super) fn plugin_error(detail: Option<&str>, message: Option<Vec<u16>>, budget: &Budget) -> Result<HostReply, StageError> {
    let message = match message {
        Some(message) => Text::from_units(&message, budget)?,
        None if detail == Some("limit") => Text::from_str("Plugin request exceeded the size limit", budget)?,
        None => Text::from_str("Invalid plugin response", budget)?,
    };
    Ok(HostReply::Failed { message })
}

fn replacer_error(error: super::owner::ReplacerFailure, budget: &Budget) -> Result<Answer, StageError> {
    use super::owner::ReplacerFailure;
    match error {
        ReplacerFailure::Cancelled => aborted(budget),
        ReplacerFailure::Failed { detail, message } => plugin_error(Some(detail), message, budget),
    }.map(Answer::terminal)
}

// The follow-up requests of a page's own request have no journal.
struct Unclaimed;

impl FollowUps for Unclaimed {
    fn claim(&mut self) -> tools::Pending<'_, Result<bool, Failure>> { Box::pin(async { Ok(true) }) }
}

/// One listing serves every target, as `requestChatData` passes the same `tools` to each of them.
async fn risu_access(port: Option<Arc<HostPort>>, context: &TransportContext) -> Result<ToolSession, Failure> {
    let entries = vec![Entry { key: RISU_ACCESS.into(), kind: Kind::Internal(Internal::RisuAi) }];
    let selection = ToolSelection { selected: vec![RISU_ACCESS.into()], call_only: Vec::new(), entries };
    let send_tools = owner::SendTools { registry: Default::default(), rng: Box::new(risunest_ir::rng::OsEntropy), alerts: None };
    let (mut tools, offered) = Box::pin(owner::list_tools(send_tools, selection, port, None, context)).await?;
    tools.begin_calls(&context.cancel);
    let mut session = ToolSession::new(tools, Box::new(Unclaimed), Arc::default());
    session.offered = offered;
    Ok(session)
}

async fn run_targets(plan: &mut AuxPlan, request: &SubRequest, context: AuxContext<'_>, cancel: &Cancellation,
    mut updates: Option<BanUpdates>, mut schema: Option<&mut prepare::RequestSchema>, mut edits: Option<Box<PreparationSnapshot>>)
    -> Result<Answer, StageError> {
    if !request.mode.equals_ascii(plan.mode.as_bytes()) { return Err(invalid("aux-request-mode")); }
    let budget = context.budget;
    if cancel.is_cancelled() { return Ok(Answer::terminal(aborted(budget)?)); }
    if schema.is_none() && plan.targets.iter().any(|target| target.deferred_schema) {
        return Err(invalid(if plan.mode == "memory" { "memory-config" } else { "trigger-llm-config" }));
    }
    let port = context.plugin_port.as_deref();
    let interceptors = if plan.body_intercepters { context.plugin_port.clone() } else { None };
    if port.is_none() && plan.needs_plugin_port() {
        return Ok(Answer::terminal(HostReply::Failed { message: Text::from_str("Plugin sandbox terminated", budget)? }));
    }
    let transport = TransportContext { budget: budget.clone(), cancel: cancel.clone(), interceptors };
    let mut session = match plan.risu_access {
        true => match risu_access(context.plugin_port.clone(), &transport).await {
            Ok(session) => Some(session),
            Err(failure) => return failed(failure, &plan.http_error_prefix, budget).map(Answer::terminal),
        },
        false => None,
    };
    let edit_request = plan.before_request || edits.is_some();
    let count = plan.targets.len();
    for (index, target) in plan.targets.iter_mut().enumerate() {
        let mut attempts = match &mut target.attempt {
            Attempt::Compatible(provider) => {
                if let Some(session) = &mut session { provider.offer_tools(session); }
                if let CompatibleProvider::Gemini(config) = provider { config.clear_retry_request(); }
                provider.attempts()
            }
            Attempt::BlockedPlugin(remaining) => BufferedAttempts::OpenAi { remaining: *remaining },
            _ => BufferedAttempts::OpenAi { remaining: 0 },
        };
        // Each fallback starts from the original prompt. Retries keep both replacer and trigger edits.
        let mut messages = if edit_request || target.first_system || matches!(target.attempt,
            Attempt::Compatible(_) | Attempt::Ollama(OllamaTarget { format: Some(_), .. })) {
            super::owner::copy_attempt_messages(&request.messages, budget)?
        } else { Vec::new() };
        if !plan.direct && !edit_request { prepare::unescape_messages(&mut messages, budget)?; }
        let mut previous = None;
        let mut first = true;
        loop {
            if updates.as_ref().is_some_and(|rx| rx.has_changed().is_err()) { return Err(StageError::Cancelled); }
            if cancel.is_cancelled() { return Ok(Answer::terminal(aborted(budget)?)); }
            // Even an initially empty list can change while the request is in flight.
            let retain = !plan.direct && (attempts.may_retry() || updates.is_some() || !plan.banned.is_empty());
            let wire_retry = matches!(&target.attempt, Attempt::Compatible(CompatibleProvider::Gemini(config)) if config.has_retry_request());
            let prompt = if wire_retry {
                // A Google wire repeat is internal to one requestChatDataMain call.
                Vec::new()
            } else if edit_request {
                use super::owner::{begin_request_edit, EditFailure};
                let edit = match begin_request_edit(&mut messages, &mut previous, port, &transport, first, plan.mode, plan.before_request).await {
                    Ok(edit) => edit,
                    Err(error) => return replacer_error(error, budget),
                };
                match edit.finish(edits.take(), retain).await {
                    Ok((prompt, snapshot)) => { edits = snapshot; prompt }
                    Err(EditFailure::Replacer(error)) => return replacer_error(error, budget),
                    Err(EditFailure::Trigger(error)) => return Err(error),
                }
            } else if retain { super::owner::copy_attempt_messages(&messages, budget)? }
            else { std::mem::take(&mut messages) };
            first = false;
            // A formatter throw precedes provider dispatch and must never become a retryable provider failure.
            if !wire_retry && target.first_system {
                if let Err(message) = reformat::first_system_prefix(&prompt) {
                    return Ok(Answer::terminal(HostReply::Failed { message: Text::from_str(message, budget)? }));
                }
            }
            let mut flags = FailureFlags::default();
            check_attempt(plan.guard.as_ref(), cancel).await?;
            let mut reply = match &mut target.attempt {
                Attempt::Ollama(target) => {
                    let prepared = match &target.format {
                        Some(format) => match format.apply(prompt, budget) {
                            Ok(messages) => Some(messages),
                            Err(BuildError::Budget(error)) => return Err(error.into()),
                            Err(BuildError::Fail(message) | BuildError::Thrown(message)) =>
                                return Ok(Answer::terminal(HostReply::Failed { message })),
                            Err(BuildError::Unsupported(name)) => return Err(StageError::Unsupported(Cow::Borrowed(name))),
                        },
                        None => edit_request.then_some(prompt),
                    };
                    let config = MemoryRequestConfig {
                        user_name: context.user_name.copy(budget)?, character_name: context.character_name, direct: plan.direct,
                        prepared: prepared.as_deref(),
                        cloud: target.cloud.as_ref(),
                        ollama: CapturedOllamaConfig { host: &target.host, model: &target.model, streaming: target.streaming,
                            think: target.think, additional: target.additional.as_ref(), browser_user_agent: &target.user_agent },
                    };
                    if target.streaming {
                        Box::pin(stream_ollama(request, &config, context.limits, &transport, plan.progress.as_ref())).await?
                    } else {
                        sub_request::execute(request, &config, context.limits, &transport, context.hypa_v3).await?
                    }
                }
                Attempt::BlockedPlugin(_) => {
                    // requestChatDataMain rejects this model without invoking the provider or naming a response model.
                    if edit_request && attempts.may_retry() {
                        attempts.count_attempt();
                        continue;
                    }
                    HostReply::Llm(Err(ProviderFailure { category: FailureCategory::Sdk, stage: None, http_status: None,
                        sdk_message: Some(Text::from_str(BLOCKED_PLUGIN_MESSAGE, budget)?), body_failure: None }))
                }
                Attempt::Thrown(message) => HostReply::Failed { message: Text::from_units(message, budget)? },
                Attempt::Compatible(provider) => match send(provider, prompt, session.as_mut(), &context, &plan.http_error_prefix, &transport,
                    &mut attempts, &mut flags, plan.direct, request.collect_plugin_stream, plan.progress.as_ref(),
                    schema.as_deref_mut().filter(|_| target.deferred_schema)).await? {
                    Dispatch::Retry => continue,
                    Dispatch::Done(reply) => reply,
                },
            };
            let mut model = match &target.attempt {
                Attempt::Compatible(CompatibleProvider::Plugin(config)) => Some(config.model_label()),
                _ => None,
            };
            let advance = match &mut reply {
                HostReply::Llm(Ok(output)) if output.shape == OutputShape::Text => {
                    let text = output.texts.first_mut().ok_or_else(|| invalid("aux-output"))?;
                    if plan.after_request {
                        use super::owner::AfterRequest;
                        match super::owner::replace_after_text(text, plan.mode, port, cancel, budget).await {
                            Ok(AfterRequest::Unchanged) => {}
                            Ok(AfterRequest::Replace(value)) => *text = value,
                            // A failed main Send can show the primitive. It is never a usable summary or prompt.
                            Ok(AfterRequest::Fallback(_)) => return plugin_error(None, None, budget).map(Answer::terminal),
                            Err(error) => return replacer_error(error, budget),
                        }
                    }
                    let echo = !plan.before_request && !plan.after_request
                        && matches!(target.attempt, Attempt::Compatible(CompatibleProvider::Echo(_)));
                    let retry = loop {
                        let current = updates.as_mut().and_then(|rx| rx.borrow_and_update().clone());
                        let banned = current.as_deref().unwrap_or(&plan.banned).matches(text, budget)?;
                        drop(current);
                        // An edit during matching invalidates the verdict before a paid retry.
                        if let Some(rx) = updates.as_ref() {
                            if rx.has_changed().map_err(|_| StageError::Cancelled)? { continue; }
                        }
                        if !banned || !echo { break banned; }
                        // Echo is deterministic. Hold its answer and retest only after a settings change.
                        if let Some(updates) = updates.as_mut() {
                            tokio::select! { biased;
                                _ = cancel.cancelled() => return Ok(Answer { reply: aborted(budget)?, model: None, flags }),
                                changed = updates.changed() => changed.map_err(|_| StageError::Cancelled)?,
                            }
                        } else {
                            drop(reply);
                            cancel.cancelled().await;
                            return Ok(Answer { reply: aborted(budget)?, model: None, flags });
                        }
                    };
                    if retry {
                        attempts.count_attempt();
                        // This sequential request repeats without a retry limit, retaining only the prompt and plan.
                        budget.clone().restart_interval()?;
                        continue;
                    }
                    let blank = plan.blank_fallback && text.trim(budget)?.len_units() == 0;
                    if !blank && model.is_none() { model = target.explicit.clone(); }
                    if let Attempt::Ollama(ollama) = &target.attempt {
                        model.get_or_insert_with(|| if ollama.cloud.is_some() { "ollama-cloud".into() } else { "ollama-hosted".into() });
                    }
                    blank
                }
                // A noRetry result ends the entire fallback list and names an explicitly selected model.
                HostReply::Llm(Err(_)) if flags.no_retry => {
                    model = target.explicit.clone();
                    false
                }
                // Ollama HTTP errors throw in requestChatData. HypaV3 represents that throw as a failed dependency.
                HostReply::Llm(Err(failure)) => model.is_none() && !matches!(target.attempt, Attempt::Ollama(_))
                    && failure.category != FailureCategory::Cancelled,
                _ => false,
            };
            // A tool can have changed the library. Its request never moves on to another model.
            if advance && index + 1 < count && !session.as_ref().is_some_and(ToolSession::tools_ran) {
                if let (Attempt::Compatible(provider), Some(session)) = (&mut target.attempt, &mut session) { provider.return_tools(session); }
                let delay = attempts.fallback_wait_ms(flags.server_error == Some(true));
                if delay != 0 && wait(cancel, delay).await.is_err() {
                    return Ok(Answer { reply: aborted(budget)?, model: None, flags: FailureFlags::default() });
                }
                break;
            }
            return Ok(Answer { reply, model, flags });
        }
    }
    Err(invalid("aux-request-model"))
}

fn invalid(reason: &'static str) -> StageError { StageError::Invalid(Cow::Borrowed(reason)) }

fn aborted(budget: &Budget) -> Result<HostReply, StageError> {
    Ok(sub_request::returned_cancelled(Text::from_str("Aborted", budget)?))
}

const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);

// The caller reads the terminal snapshot. Without a progress view, defer intermediate delivery until the provider finishes.
struct Accept<'a> { progress: Option<&'a Progress>, ready_at: tokio::time::Instant }

impl<'a> Accept<'a> {
    fn new(progress: Option<&'a Progress>) -> Self { Self { progress, ready_at: tokio::time::Instant::now() } }
}

#[async_trait]
impl OutputSink for Accept<'_> {
    fn stream_ready_at(&self) -> Option<tokio::time::Instant> { Some(self.ready_at) }
    fn stream_ready(&self) -> Option<ollama_transport::StreamReady> {
        self.progress.map(|_| Box::pin(tokio::time::sleep_until(self.ready_at)) as ollama_transport::StreamReady)
    }
    async fn credit(&mut self) -> Result<(), ConsumerStop> { Ok(()) }
    async fn offer(&mut self, snapshot: Arc<Snapshot>) -> OfferResult {
        if let (Some(progress), false, Ir::Text(text)) = (self.progress, snapshot.terminal, &snapshot.value) {
            progress(saved_text(text));
            self.ready_at = tokio::time::Instant::now() + PROGRESS_INTERVAL;
        }
        OfferResult::Accepted
    }
}

async fn stream_ollama(request: &SubRequest, config: &MemoryRequestConfig<'_>, limits: TransportLimits, transport: &TransportContext,
    progress: Option<&Progress>) -> Result<HostReply, StageError> {
    let budget = &transport.budget;
    let cancel = &transport.cancel;
    if cancel.is_cancelled() { return aborted(budget); }
    let body = sub_request::body(request, config, true, budget)?;
    let mut sink = Accept::new(progress);
    let mut delivery = Delivery::new(transport, &mut sink);
    let result = ollama_transport::streamed_sub_request(&body, &config.ollama, config.cloud, limits, &mut delivery, transport).await;
    match result {
        Ok(()) => completed(delivery.settle(Ok(())).last_accepted, None, budget, cancel),
        Err(error) => sub_request::failure(error, Text::from_str(THROWN_ABORT, budget)?, false, budget),
    }
}

fn completed(reply: Option<Arc<Snapshot>>, speakers: Option<Vec<MessageRole>>, budget: &Budget, cancel: &Cancellation)
    -> Result<HostReply, StageError> {
    if cancel.is_cancelled() { return aborted(budget); }
    let reply = reply.ok_or_else(|| invalid("aux-delivery"))?;
    let (texts, shape) = match (&reply.value, reply.multiline_role) {
        (Ir::Text(text), None) => (vec![text.copy(budget)?], if reply.buffered { OutputShape::Text } else { OutputShape::Streamed }),
        (Ir::Undefined, None) if !reply.buffered && reply.terminal => (vec![Text::from_str("", budget)?], OutputShape::Streamed),
        (Ir::Array(lines), Some(role)) if reply.buffered => {
            let mut texts = Vec::with_capacity(lines.as_slice().len());
            for line in lines.as_slice() {
                let Ir::Text(text) = line else { return Err(invalid("aux-output")); };
                texts.push(text.copy(budget)?);
            }
            let roles = speakers.unwrap_or_else(|| vec![role; texts.len()]);
            if roles.len() != texts.len() { return Err(invalid("aux-output")); }
            (texts, OutputShape::Multiline(roles))
        }
        _ => return Err(invalid("aux-output")),
    };
    Ok(HostReply::Llm(Ok(ProviderOutput { texts, shape,
        thoughts: Vec::new(), tool_calls: Vec::new(), usage: None, finish: None })))
}

async fn wait(cancel: &Cancellation, wait_ms: u32) -> Result<(), Failure> {
    tokio::select! { biased;
        _ = cancel.cancelled() => Err(Failure::Cancelled),
        _ = tokio::time::sleep(Duration::from_millis(u64::from(wait_ms))) => Ok(()),
    }
}

enum Dispatch { Retry, Done(HostReply) }

async fn send(provider: &mut CompatibleProvider, prompt: Vec<PromptMessage>, mut session: Option<&mut ToolSession>, context: &AuxContext<'_>, http_error_prefix: &str,
    transport: &TransportContext, attempts: &mut BufferedAttempts, flags: &mut FailureFlags, direct: bool,
    collect_plugin_stream: bool, progress: Option<&Progress>, schema: Option<&mut prepare::RequestSchema>) -> Result<Dispatch, StageError> {
    let budget = context.budget;
    let cancel = &transport.cancel;
    if cancel.is_cancelled() { return aborted(budget).map(Dispatch::Done); }
    let mut sink = Accept::new(progress);
    let mut speakers = None;
    let (outcome, overloaded, allow_retry) = if let CompatibleProvider::NovelList(config) = provider {
        let (outcome, roles) = Box::pin(super::novellist_transport::generate_direct(prompt, config, context.limits, transport, &mut sink)).await;
        speakers = Some(roles);
        flags.json_result = direct && matches!(outcome.settlement,
            Settlement::Failed(Failure::Provider { detail: Some("novellist-json"), .. }));
        (outcome, false, true)
    } else if let CompatibleProvider::Plugin(config) = provider {
        use plugin_transport::Reply;
        match Box::pin(plugin_transport::start_request(prompt, config, context.plugin_port.as_deref(), transport, collect_plugin_stream)).await {
            Ok(Reply::Stream { .. }) if !collect_plugin_stream => {
                if cancel.is_cancelled() { return aborted(budget).map(Dispatch::Done); }
                // Legacy and memory callers reject streams by shape without granting a read.
                return Ok(Dispatch::Done(HostReply::Llm(Ok(ProviderOutput {
                    texts: vec![Text::from_str("", budget)?], shape: OutputShape::Streamed,
                    thoughts: Vec::new(), tool_calls: Vec::new(), usage: None, finish: None,
                }))));
            }
            Ok(Reply::Stream { mut reply }) => {
                let first = Box::pin(plugin_transport::first_delta(&mut reply, transport)).await;
                let outcome = match first {
                    Ok(first) => Box::pin(plugin_transport::generate_streamed(reply, first, context.limits, transport, &mut sink)).await,
                    Err(error) => Delivery::new(transport, &mut sink).settle(Err(error)),
                };
                (outcome, false, false)
            }
            result => {
                let result = result.map(|reply| match reply { Reply::Buffered(text) => text, _ => unreachable!() });
                let retry = result.as_ref().is_err_and(plugin_transport::retryable);
                (super::provider_http::deliver(result, context.limits, transport, &mut sink).await, false, retry)
            }
        }
    } else {
        let tools = provider.attempt_tools(session.as_deref_mut());
        provider.generate_with_tools(prompt, tools, schema, context.limits, transport, &mut sink).await
    };
    if let (Some(session), Some(port)) = (session.as_deref_mut(), &context.plugin_port) {
        for alert in session.take_alerts() {
            port.call(HostCall::Dialog(PageCall::Error(Ir::Text(Text::from_str(&alert, budget)?))), cancel, budget).await;
        }
    }
    if !allow_retry {
        // Kobold failures and Horde poll failures return noRetry. A failed Horde fetch throws instead.
        if let (CompatibleProvider::TextTemplate(config), Settlement::Failed(Failure::Provider { category, .. })) =
            (&*provider, &outcome.settlement) {
            if config.is_horde() && *category == "network" {
                return Ok(Dispatch::Done(HostReply::Failed { message: Text::from_str("Failed to fetch", budget)? }));
            }
            flags.no_retry = true;
        }
    } else {
        flags.server_error = if overloaded { Some(true) }
            else if matches!(provider, CompatibleProvider::Anthropic(_))
                && matches!(outcome.settlement, Settlement::Failed(Failure::Provider { category: "http", .. })) { Some(false) }
            else { None };
        // Direct calls skip the outer retry policy. Google can repeat its own wire request.
        let retry = !(direct || session.as_deref().is_some_and(ToolSession::tools_ran))
            || matches!(provider, CompatibleProvider::Gemini(config) if config.has_retry_request());
        if let (true, Settlement::Failed(failure)) = (retry, &outcome.settlement) {
            let offered = outcome.last_accepted.is_some() || outcome.in_flight.is_some();
            // requestChatData waits after a server error even if the failure exhausts the retry count.
            let overload_wait = attempts.overload_wait_ms(overloaded);
            let next = attempts.after_failure(failure, overloaded, offered);
            let wait_ms = match next { Next::Retry { wait_ms } => overload_wait.saturating_add(wait_ms), Next::Stop => overload_wait };
            if wait_ms != 0 { let _ = wait(cancel, wait_ms).await; }
            // The signal is read only when the loop tries again.
            if next != Next::Stop { return Ok(Dispatch::Retry); }
        }
    }
    let gemini = matches!(provider, CompatibleProvider::Gemini(_));
    let reply = match outcome.settlement {
        Settlement::Normal => completed(outcome.last_accepted, speakers, budget, cancel),
        // requestGoogle calls fetchNative, which rejects when the signal aborts the request.
        Settlement::Cancelled(_) if gemini => Ok(HostReply::Failed { message: Text::from_str(THROWN_ABORT, budget)? }),
        Settlement::Cancelled(_) => aborted(budget),
        Settlement::ConsumerCancelled => Err(invalid("aux-delivery")),
        Settlement::Failed(Failure::Provider { category: "type", detail: Some("cohere-request" | "chat-template" | "json-schema" | "thrown" | "tool-loop"), message: Some(message), .. }) =>
            Ok(HostReply::Failed { message: Text::from_units(&message, budget)? }),
        Settlement::Failed(Failure::Provider { detail: Some("unsupported-reply"), .. }) if matches!(provider,
            CompatibleProvider::TextTemplate(_) | CompatibleProvider::NovelAi(_) | CompatibleProvider::NovelList(_)
            | CompatibleProvider::LegacyInstruct(_) | CompatibleProvider::Cohere(_)) =>
            Ok(HostReply::Failed { message: Text::from_str("Invalid provider response", budget)? }),
        // A thrown fetch or stream read cannot advance to another fallback model.
        Settlement::Failed(failure) if !allow_retry && !flags.no_retry => match failed(failure, http_error_prefix, budget)? {
            HostReply::Llm(Err(ProviderFailure { sdk_message: Some(message), .. })) => Ok(HostReply::Failed { message }),
            HostReply::Unsupported(reason) => Ok(HostReply::Failed { message: Text::from_str(&reason, budget)? }),
            reply => Ok(reply),
        },
        Settlement::Failed(failure) => failed(failure, http_error_prefix, budget),
    }?;
    Ok(Dispatch::Done(reply))
}

const THROWN_ABORT: &str = "This operation was aborted";

// The `{ type: 'fail' }` result TS returns for a failed compatible request. It has no transport stage, so the
// memory policies read it as a returned failure rather than a thrown HTTP error.
fn failed(failure: Failure, http_error_prefix: &str, budget: &Budget) -> Result<HostReply, StageError> {
    let (category, status, message) = match failure {
        Failure::Provider { category: "plugin", detail, message, .. } => return plugin_error(detail, message, budget),
        Failure::Provider { category: "type", detail: Some("plugin-request" | "anthropic-request"), message: Some(message), .. } =>
            return Ok(HostReply::Failed { message: Text::from_units(&message, budget)? }),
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
    #[serde(skip)]
    pub(super) progress: Option<Progress>,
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
    Multiline {
        #[serde(rename = "type")]
        kind: &'static str,
        result: Vec<(MessageRole, String)>,
        #[serde(skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
    Failure {
        #[serde(rename = "type")]
        kind: &'static str,
        result: Value,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        thrown: bool,
        #[serde(rename = "failByServerError", skip_serializing_if = "Option::is_none")]
        server_error: Option<bool>,
        #[serde(rename = "noRetry", skip_serializing_if = "std::ops::Not::not")]
        no_retry: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
}

impl From<PreparationError> for Response {
    fn from(error: PreparationError) -> Self { Self::refused(error) }
}

impl Response {
    pub(super) fn aborted() -> Self { Self::fail("Aborted".into(), false) }

    fn fail(result: String, thrown: bool) -> Self {
        Self::Failure { kind: "fail", result: Value::String(result), thrown, server_error: None, no_retry: false, model: None }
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
    running: HashMap<String, (Cancellation, Option<Arc<HostPort>>)>,
    early: VecDeque<String>,
}

static REGISTRY: LazyLock<Mutex<Registry>> = LazyLock::new(Default::default);

pub(super) struct Registration {
    id: String,
    pub(super) cancel: Cancellation,
    pub(super) plugin_port: Option<Arc<HostPort>>,
}

impl Registration {
    pub(super) fn start(id: &str, needs_host: bool) -> StoreResult<Self> {
        let mut requests = REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if id.is_empty() || id.len() > 128 || requests.running.contains_key(id) {
            return Err(StoreError::Validation { message: "native-generation:aux-request-id".into() });
        }
        let cancel = Cancellation::new();
        if let Some(index) = requests.early.iter().position(|key| key == id) {
            requests.early.remove(index);
            cancel.cancel();
        }
        let plugin_port = needs_host.then(|| Arc::new(HostPort::default().with_mcp()));
        requests.running.insert(id.into(), (cancel.clone(), plugin_port.clone()));
        Ok(Self { id: id.into(), cancel, plugin_port })
    }

    pub(super) fn port(id: &str) -> Option<Arc<HostPort>> {
        let requests = REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        requests.running.get(id).and_then(|(_, port)| port.clone())
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner).running.remove(&self.id);
        if let Some(port) = &self.plugin_port { port.close(); }
    }
}

pub(super) fn cancel(id: String) {
    let mut requests = REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((cancel, _)) = requests.running.get(&id) {
        cancel.cancel();
    } else if !id.is_empty() && id.len() <= 128 {
        // IPC can deliver the cancel first. Bound the IDs left behind by cancels that arrived after completion.
        if requests.early.len() == 128 { requests.early.pop_front(); }
        requests.early.push_back(id);
    }
}

fn screen_triggers(triggers: &[Value], standalone: bool) -> Result<bool, PreparationError> {
    let mut edits = false;
    for trigger in triggers {
        let effects = array(&trigger["effect"]);
        let lua = effects.first().is_some_and(|effect| effect["type"] == "triggerlua");
        if trigger["type"] == "request" {
            if !standalone || lua { return Err(unsupported("triggers")); }
            edits |= !effects.is_empty();
        }
        if lua {
            if effects.len() > 1 { return Err(unsupported("triggers")); }
            if super::lua_admission::has_request_listener(effects[0]["code"].as_str().unwrap_or_default()) {
                return Err(unsupported("lua-edit-request"));
            }
        }
    }
    Ok(edits)
}

pub(super) fn screen_request(snapshot: &PreparationSnapshot, db: &Value, budget: &Budget) -> Result<(), PreparationError> {
    screen_selected(snapshot, db, budget, false).map(|_| ())
}

fn screen_selected(snapshot: &PreparationSnapshot, db: &Value, budget: &Budget, standalone: bool) -> Result<bool, PreparationError> {
    prepare::plugin_participation(db, snapshot.host.as_ref(), false, false)?;
    // A page request states its tools itself and is never offered those of the conversation's MCP modules.
    if !standalone && snapshot.host.as_ref().and_then(|host| host.plugins.as_ref()).is_some_and(|p| !p.mcp_ids.is_empty()) {
        return Err(unsupported("tools"));
    }
    let mut edits = screen_triggers(array(&snapshot.history.character["triggerscript"]), standalone)?;
    let source = profile::provider_record(db, false, &["modules", "moduleIntergration", "enabledModules"], budget).map_err(budget_refusal)?;
    let character = prepare::ir_value(&snapshot.history.character["modules"], 0, budget).map_err(budget_refusal)?;
    let chat = prepare::ir_value(&snapshot.history.conversation["modules"], 0, budget).map_err(budget_refusal)?;
    let (_, bound) = super::inputs::selected_persona(db, &snapshot.history.conversation);
    let bound = bound.map(|persona| prepare::ir_value(persona, 0, budget)).transpose().map_err(budget_refusal)?;
    let sources = ModuleSources { root: &source, character_modules: Some(&character), chat_modules: Some(&chat), bound_persona: bound.as_ref() };
    for module in select_conversation_modules(&sources, budget).map_err(budget_refusal)? {
        if let Some(mcp) = module.get(b"mcp", budget).map_err(budget_refusal)?.filter(|_| !standalone) {
            if mcp.get(b"url", budget).map_err(budget_refusal)?.is_some_and(Ir::truthy) { return Err(unsupported("tools")); }
        }
        if let Some(triggers) = module.get(b"trigger", budget).map_err(budget_refusal)?.and_then(stored) {
            edits |= screen_triggers(array(&triggers), standalone)?;
        }
    }
    Ok(edits)
}

// runLLMModel calls requestChatDataMain directly. It selects exactly one provider and returns its own result shape.
fn direct_plan(mode: &'static str, options: &Overrides, snapshot: &PreparationSnapshot, db: &Value, user_agent: &str)
    -> Result<AuxPlan, Response> {
    if options.has_schema || options.schema.is_some() { return Err(unsupported("jsonSchema").into()); }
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
        return Err(Response::fail(BLOCKED_PLUGIN_MESSAGE.into(), false));
    }
    // The page captures the provider of the model it selected. It still checks the plugin's permission when it is called.
    let providers = host.and_then(|host| host.provider_for(id, &snapshot.preset, &snapshot.root)).map(std::slice::from_ref).unwrap_or_default();
    let mut defer = SchemaDeferral::new(snapshot);
    let mut target = resolve_attempt(mode, id, options, snapshot, db, providers, user_agent, Some(&mut defer))?;
    target.deferred_schema = defer.used;
    if let Some(config) = target.attempt.openai() {
        // A pending settings save must not change how many choices the caller pays for.
        let gpt_chat = id.starts_with("gpt") && catalog::is_direct_openai_chat(id);
        let expected = options.expected_gen_time.filter(|&n| n > 1.0 && !options.no_multi_gen && gpt_chat);
        if config.multi_gen_count() != expected || (expected.is_some() && config.is_streaming())
            || !config.matches_n_overrides(&options.expected_n_overrides) {
            return Err(unsupported("multiGen").into());
        }
    }
    let http_error_prefix = host.and_then(HostCapture::http_error_prefix).unwrap_or(DEFAULT_HTTP_ERROR_PREFIX).into();
    let body_intercepters = host.is_some_and(HostCapture::has_body_intercepters) && target.attempt.intercepts_body();
    Ok(AuxPlan { guard: None, progress: None, risu_access: false, mode, direct: true, http_error_prefix, targets: vec![target],
        blank_fallback: false, banned: BannedScripts::default(), before_request: false, after_request: false, body_intercepters })
}

pub(super) struct Prepared {
    plan: AuxPlan,
    request: SubRequest,
    budget: Budget,
    user_name: Text,
    character_name: Option<Text>,
    schema: Option<prepare::RequestSchema>,
    edits: Option<Box<PreparationSnapshot>>,
}

// The media type of an inline attachment. No asset lookup or remote fetch is needed for one.
fn inline_media(item: &Value) -> Option<&str> {
    let (mime, data) = item["base64"].as_str()?.strip_prefix("data:")?.split_once(";base64,")?;
    let content = data.trim_end_matches('=');
    (mime.bytes().all(|b| b.is_ascii_graphic() && !matches!(b, b',' | b';'))
        && !data.is_empty() && data.len().is_multiple_of(4) && data.len() - content.len() <= 2
        && content.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/'))).then_some(mime)
}

impl Request {
    fn screen_media(&self, budget: &Budget) -> Result<(), PreparationError> {
        // Each item can fit where all of them do not, and such a body fails only after the page gave the request away.
        let media: usize = self.messages.iter().flat_map(|raw| array(&raw["multimodals"])).filter_map(|item| item["base64"].as_str())
            .map(str::len).sum();
        let limit = budget.limits().max_json_bytes;
        if media > limit - limit / 16 { return Err(unsupported("requestBudget")); }
        let Some(schema) = self.options.schema.as_deref() else {
            let served = |item: &Value| matches!(item["type"].as_str(), Some("image" | "audio" | "video")) && inline_media(item).is_some();
            if !self.messages.iter().all(|raw| array(&raw["multimodals"]).iter().all(served)) { return Err(unsupported("requestBuild")); }
            return Ok(());
        };
        if !matches!(risunest_ir::parse_json(schema, budget), Ok(Ir::Object(_))) { return Err(unsupported("jsonSchema")); }
        // Playground translation supplies a canvas data URL.
        let [message] = self.messages.as_slice() else { return Err(unsupported("requestBuild")) };
        let [image] = array(&message["multimodals"]) else { return Err(unsupported("requestBuild")) };
        if message["role"] != "user" || image["type"] != "image" || image.as_object().is_none_or(|item| item.len() != 2)
            || inline_media(image) != Some("image/png") {
            return Err(unsupported("requestBuild"));
        }
        Ok(())
    }

    pub(super) fn needs_host(&self) -> bool {
        if self.options.direct { self.host.has_body_intercepters() || self.host.has_request_provider() }
        else { self.options.risu_access || self.host.needs_aux_exchange() }
    }

    fn read(&self, store: &PersistentStore, lease: &str) -> StoreResult<Option<PreparationSnapshot>> {
        let root = store.generation_root_at_lease(self.host.plugins.is_none(), lease)?;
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

    pub(super) fn capture(mut self, store: &mut PersistentStore, user_agent: &str) -> StoreResult<Result<Prepared, Response>> {
        let lease = match store.acquire_revision(self.expected_revision) {
            Ok(token) => token.lease,
            Err(StoreError::RevisionConflict { .. }) => return Ok(Err(Response::refused(unsupported("requestBuild")))),
            Err(error) => return Err(error),
        };
        let snapshot = self.read(store, &lease);
        store.release_revision(&lease)?;
        let Some(mut snapshot) = snapshot? else { return Ok(Err(Response::refused(unsupported("requestBuild")))) };
        let (mut prepared, edits) = match self.prepare(&snapshot, user_agent) {
            Ok(prepared) => prepared,
            Err(refusal) => return Ok(Err(refusal)),
        };
        let schema = prepared.plan.targets.iter().any(|target| target.deferred_schema);
        // Only a selected request rule or a provider that reads CBS needs the conversation at this revision.
        if edits || schema {
            if let Err(refusal) = self.load_history(store, &mut snapshot)? { return Ok(Err(refusal)); }
        }
        if edits {
            if let Err(error) = super::request_triggers::admit_selected(&snapshot, &prepared.budget) {
                let reason = match error {
                    StageError::Unsupported(name) => unsupported(&name),
                    StageError::Limit(_) => unsupported("requestBudget"),
                    _ => unsupported("triggers"),
                };
                return Ok(Err(reason.into()));
            }
        }
        if schema {
            prepared.schema = match aux_context::schema(&snapshot, &prepared.budget) {
                Ok(schema) => Some(schema),
                Err(error) => return Ok(Err(error.into())),
            };
        }
        if edits { prepared.edits = Some(Box::new(snapshot)); }
        Ok(Ok(prepared))
    }

    fn prepare(&mut self, snapshot: &PreparationSnapshot, user_agent: &str) -> Result<(Prepared, bool), Response> {
        let mode = ["model", "submodel", "memory", "emotion", "translate", "otherAx"].into_iter()
            .find(|mode| *mode == self.mode).ok_or_else(|| unsupported("model"))?;
        let budget = Budget::new(OwnerLimits::production().compat, Arc::new(AtomicBool::new(false))).map_err(budget_refusal)?;
        let db = effective_settings(snapshot)?;
        self.screen_media(&budget)?;
        let has_current_char = self.options.has_current_char;
        let (mut plan, edits) = if self.options.direct {
            (direct_plan(mode, &self.options, snapshot, &db, user_agent)?, false)
        } else {
            let edits = screen_selected(snapshot, &db, &budget, true)?;
            // The WebView cancels on changes to its live ban list. Never start with a different stored list.
            if array(&db["banCharacterset"]).iter().map(Value::as_str).ne(self.options.ban_characterset.iter().map(|s| Some(s.as_str()))) {
                return Err(unsupported("banCharacterset").into());
            }
            if self.options.streaming(&db) && !self.options.accept_stream { return Err(unsupported("useStreaming").into()); }
            (resolve_targets(mode, &self.options, snapshot, &db, snapshot.host.as_ref(), user_agent, Caller::Standalone)?, edits)
        };
        plan.progress = self.progress.take();
        let mut messages = Vec::new();
        for raw in std::mem::take(&mut self.messages) {
            let value = prepare::ir_value(&raw, 0, &budget).map_err(budget_refusal)?;
            messages.push(PromptMessage::from_value(value, &budget).map_err(|_| unsupported("requestBuild"))?);
        }
        let request = SubRequest { mode: Text::from_str(mode, &budget).map_err(budget_refusal)?, messages, options: Ir::Undefined,
            collect_plugin_stream: self.options.accept_stream };
        let names = prepare::names(snapshot, &db, &budget)?;
        let user_name = Text::from_str(&names.user_name, &budget).map_err(budget_refusal)?;
        let character_name = has_current_char.then(|| Text::from_str(&names.character_name, &budget)).transpose().map_err(budget_refusal)?;
        Ok((Prepared { plan, request, budget, user_name, character_name, schema: None, edits: None }, edits))
    }
}

impl Prepared {
    pub(super) async fn execute(mut self, cancel: &Cancellation, plugin_port: Option<Arc<HostPort>>) -> Response {
        let context = AuxContext { limits: OwnerLimits::production().transport, budget: &self.budget, user_name: &self.user_name,
            character_name: self.character_name.as_ref(), hypa_v3: false, plugin_port };
        let answer = run_targets(&mut self.plan, &self.request, context, cancel, None, self.schema.as_mut(), self.edits).await;
        if cancel.is_cancelled() { return Response::aborted(); }
        // No post-dispatch error can re-enter the WebView's request loop.
        match answer {
            Ok(Answer { reply: HostReply::Llm(Ok(output)), model, .. }) => match (output.shape, output.texts.as_slice()) {
                (OutputShape::Text, [text]) => Response::Success { kind: "success", result: saved_text(text), model },
                // The progress view may have shown part of this text. The reply always carries all of it.
                (OutputShape::Streamed, [text]) if self.request.collect_plugin_stream =>
                    Response::Success { kind: "streaming", result: saved_text(text), model },
                (OutputShape::Multiline(roles), texts) if self.plan.direct && roles.len() == texts.len() =>
                    Response::Multiline { kind: "multiline", result: roles.into_iter().zip(texts.iter().map(saved_text)).collect(), model },
                _ => Response::fail("Unexpected response type".into(), false),
            },
            Ok(Answer { reply: HostReply::Llm(Err(ProviderFailure { sdk_message: Some(message), .. })), model, flags }) => {
                // Restore NovelList's JSON only from the scrubbed diagnostic. A truncated body stays text.
                let message = saved_text(&message);
                let result = if flags.json_result { serde_json::from_str(&message).ok() } else { None };
                Response::Failure { kind: "fail", result: result.unwrap_or(Value::String(message)), thrown: false,
                    server_error: flags.server_error, no_retry: flags.no_retry, model }
            }
            Ok(Answer { reply: HostReply::Failed { message }, .. }) => Response::fail(saved_text(&message), true),
            _ => Response::fail("Invalid auxiliary model response".into(), false),
        }
    }
}

#[cfg(test)]
#[path = "aux_request_tests.rs"]
pub(super) mod tests;
