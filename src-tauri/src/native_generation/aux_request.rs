use super::{
    anthropic_transport,
    cbs::{BannedText, Draws, HostCapture, PluginProvider},
    chat_template::{self, ChatTemplate},
    gemini_transport::{GeminiConfig, ReplyImage, ReplyImages},
    host_port::{HostCall, HostPort, REQUEST_LIMIT},
    inputs::{array, budget_error, effective_settings, truth, unsupported, PreparationError, PreparationSnapshot, SendMode},
    memory,
    mistral_transport::MistralConfig,
    ollama_decode::Cancellation,
    ollama_transport::{self, CapturedOllamaConfig, CloudRequest, ConsumerStop, Delivery, Failure, OfferResult, OutputSink, Settlement, Snapshot, StreamDue, Think,
        TransportContext, TransportLimits},
    openai_transport,
    operation::StoredHistory,
    owner::{self, CompatibleProvider, OwnerLimits},
    plugin_transport::{self, PluginConfig},
    preparation_effects::saved_text,
    prepare::{self, PREPARATION_LIMITS},
    profile::{self, Profile, ProviderSource, TextModel},
    sub_request::{self, MemoryRequestConfig},
    tool_driver::{FollowUps, ToolLoopSettings, ToolSession},
    tool_entries::{self, Entry, Internal, Kind, ToolSelection, ToolUse, RISU_ACCESS},
    tool_records::ToolRecords,
    tools,
};
use crate::persistent_store::{PersistentStore, StoreError, StoreResult};
use async_trait::async_trait;
use risunest_ir::{
    chat::{MessageRole, PromptMessage, Role},
    provider::{FailureCategory, OutputShape, ProviderFailure, ProviderOutput},
    stage::{Effect, HostReply, PageCall, StageError, SubRequest},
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
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    future::Future,
    mem::{size_of, size_of_val},
    pin::Pin,
    sync::{atomic::AtomicBool, Arc, LazyLock, Mutex, PoisonError},
    time::Duration,
};
use super::{inputs, novellist_transport, provider_http, request_triggers::{self, RequestView}, service};

mod resolve;
mod screen;
mod run;
mod standalone;

pub(super) use resolve::*;
pub(super) use screen::*;
pub(super) use run::*;
pub(crate) use standalone::*;

#[path = "aux_context.rs"]
mod aux_context;
pub(super) use aux_context::dynamic_texts;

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

    /// Spends a whole try on a banned reply or on a model the caller blocks, and says whether another one is left.
    pub(super) fn spend(&mut self) -> bool {
        match self {
            Self::OpenAi { remaining } => {
                let left = *remaining != 0;
                *remaining = remaining.saturating_sub(1);
                left
            }
            Self::Anthropic { rule, tries } | Self::Gemini { rule, tries } | Self::Vertex { rule, tries } =>
                rule.after_failure(tries, false) != Next::Stop,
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
    /// The choice counts of a direct request as the page holds them.
    pub(super) gen_time: Option<f64>,
    pub(super) n_overrides: Vec<String>,
    pub(super) static_model: Option<String>,
    pub(super) block_plugins: bool,
    pub(super) use_streaming: bool,
    pub(super) force_streaming: bool,
    /// A page caller that also takes a streamed reply, and a plugin provider's stream.
    pub(super) accept_stream: bool,
    pub(super) has_current_char: bool,
    pub(super) ban_characterset: Vec<String>,
    /// Offers the tools of `internal:risuai`, which the page lists and runs.
    pub(super) risu_access: bool,
    /// Offers the tools of the conversation's modules, whose switch the page read.
    pub(super) mcp_tools: bool,
    /// A schema the caller names in place of the stored one. It reads the whole reply.
    pub(super) schema: Option<String>,
}

impl Overrides {
    fn streaming(&self, db: &Value) -> bool {
        self.force_streaming || (self.use_streaming && truth(&db["useStreaming"]))
    }
}

/// The character sets a reply may not contain, by the names the settings store.
#[derive(Debug, Default)]
pub(super) struct BannedScripts(Vec<(String, risunest_regex::engine::CompiledPattern)>);

impl BannedScripts {
    pub(super) fn compile(db: &Value) -> Result<Self, PreparationError> {
        Self::from_scripts(array(&db["banCharacterset"]).iter().map(|name| name.as_str().unwrap_or_default()))
            .map_err(|_| PreparationError::Invalid("banCharacterset".into()))
    }

    /// Fails with the message TypeScript throws. It does so only after the reply.
    pub(super) fn from_names(names: &[String]) -> Result<Self, String> { Self::from_scripts(names.iter().map(String::as_str)) }

    fn from_scripts<'a>(scripts: impl Iterator<Item = &'a str>) -> Result<Self, String> {
        let mut patterns = Vec::new();
        let mut seen = BTreeSet::new();
        for script in scripts {
            if !seen.insert(script) { continue; }
            let unknown = || format!(r"Invalid regular expression: /\p{{Script={script}}}/gu: Invalid property name");
            if script.is_empty() || !script.bytes().all(|byte| byte.is_ascii_alphabetic() || byte == b'_') { return Err(unknown()); }
            let pattern = format!(r"\p{{Script={script}}}").encode_utf16().collect::<Vec<_>>();
            patterns.push((script.to_owned(), risunest_regex::engine::CompiledPattern::compile(&pattern, "gu").map_err(|_| unknown())?));
        }
        Ok(Self(patterns))
    }

    pub(super) fn is_empty(&self) -> bool { self.0.is_empty() }

    /// The first set of the list that `text` has a character of.
    pub(super) fn find(&self, text: &Text, budget: &Budget) -> Result<Option<&str>, StageError> {
        if self.is_empty() { return Ok(None); }
        let value = text.units().collect::<Vec<_>>();
        for (script, pattern) in &self.0 {
            if pattern.test(&value, risunest_regex::engine::DEFAULT_MATCH_LIMITS, budget)? { return Ok(Some(script)); }
        }
        Ok(None)
    }

    fn retained_bytes(&self) -> usize {
        self.0.iter().map(|script| size_of_val(script) + script.0.len() + script.1.compiled_bytes()).sum()
    }
}

// None keeps the snapshot until the first edit. An explicit empty list clears even a nonempty snapshot.
pub(super) type BanUpdates = tokio::sync::watch::Receiver<Option<Arc<BannedScripts>>>;

/// The list of a request, which follows the settings while the page sends their edits.
#[derive(Debug, Clone, Default)]
pub(super) struct Bans { pub(super) stored: Arc<BannedScripts>, pub(super) updates: Option<BanUpdates> }

impl Bans {
    /// The list to check a reply against, read when the reply is there.
    pub(super) fn current(&self) -> Arc<BannedScripts> {
        self.updates.as_ref().and_then(|updates| updates.borrow().clone()).unwrap_or_else(|| self.stored.clone())
    }

    /// Whether a reply can still be rejected. Even an empty list can change while the request is in flight.
    pub(super) fn can_reject(&self) -> bool {
        self.updates.as_ref().is_some_and(|updates| updates.has_changed().is_ok()) || !self.current().is_empty()
    }
}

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

/// The tools a request offers.
#[derive(Debug, Default)]
enum AuxTools {
    #[default]
    None,
    /// `internal:risuai`, which the page lists and runs.
    RisuAccess,
    /// Those of the conversation's modules, through the clients that its sends use.
    Modules(ToolSelection),
}

impl AuxTools {
    fn retained_bytes(&self) -> usize {
        let Self::Modules(tools) = self else { return 0 };
        tools.selected.iter().chain(&tools.call_only).map(|key| size_of::<String>() + key.len()).sum::<usize>()
            + tools.entries.iter().map(|entry| size_of::<Entry>() + entry.key.len()
                + match &entry.kind { Kind::Remote { url } => url.len(), _ => 0 }).sum::<usize>()
    }
}

/// One sub-request's model and provider settings, read from the reserved records.
pub(super) struct AuxPlan {
    pub(super) guard: Option<AttemptGuard>,
    progress: Option<Progress>,
    tools: AuxTools,
    mode: &'static str,
    direct: bool,
    http_error_prefix: String,
    targets: Vec<Target>,
    blank_fallback: bool,
    banned: Arc<BannedScripts>,
    banned_text: BannedText,
    before_request: bool,
    after_request: bool,
    body_intercepters: bool,
    /// What renders a deferred schema, for a caller without a prompt in progress to lend it.
    schema: Option<prepare::RequestSchema>,
    rules: RequestRules,
    /// Takes the images of the reply when the request has no port through which the page could store them.
    images: Option<Arc<ReplyImages>>,
}

/// The request triggers of the attempts. A caller captures them with the conversation as it stands at each request.
enum RequestRules { None, Pending, Captured(Box<request_triggers::Rules>) }

struct Target {
    explicit: Option<String>,
    deferred_schema: bool,
    first_system: bool,
    attempt: Attempt,
}

/// Postpones rendering stored CBS (a schema, or the stop strings of a chat template) to each attempt, for a caller
/// that holds the conversation state it reads.
#[derive(Default)]
pub(super) struct SchemaDeferral { used: bool }

impl SchemaDeferral {
    pub(super) fn defer(&mut self) { self.used = true; }
}

impl Target {
    fn new(attempt: Attempt, first_system: bool) -> Self {
        Self { explicit: None, deferred_schema: false, first_system, attempt }
    }
}

#[cfg(test)]
impl AuxPlan {
    pub(super) fn set_openai_test_url(&mut self, url: &str) {
        for target in &mut self.targets {
            if let Some(config) = target.attempt.openai_mut().filter(|config| config.has_fixed_url()) { config.set_direct_test_url(url.to_owned()); }
        }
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
    /// The further attempts after a banned reply. A request that fails throws instead.
    retries: u32,
    cloud: Option<CloudRequest>,
    additional: Option<Ir>,
    format: Option<risunest_providers::common::reformat::MessageFormat>,
}

impl Attempt {
    fn openai_mut(&mut self) -> Option<&mut openai_transport::OpenAiConfig> {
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
    /// A target renders the stored schema with the conversation only when it is sent.
    pub(super) fn defers_schema(&self) -> bool { self.targets.iter().any(|target| target.deferred_schema) }

    /// Whether the request reads the conversation it is made in, which [`Self::capture_conversation`] takes.
    pub(super) fn reads_conversation(&self) -> bool { self.defers_schema() || matches!(self.rules, RequestRules::Pending) }

    /// Renders a deferred schema and takes the request triggers with the conversation of `snapshot`, whose history is
    /// complete, as `view` changes it.
    pub(super) fn capture_conversation(&mut self, snapshot: &PreparationSnapshot, draws: &Draws, view: RequestView, budget: &Budget)
        -> Result<(), PreparationError> {
        if self.defers_schema() { self.schema = Some(aux_context::schema(snapshot, draws, &view, budget)?); }
        self.capture_rules(snapshot, view, budget)
    }

    /// Takes the request triggers for the next request alone.
    pub(super) fn capture_rules(&mut self, snapshot: &PreparationSnapshot, view: RequestView, budget: &Budget) -> Result<(), PreparationError> {
        if matches!(self.rules, RequestRules::None) { return Ok(()); }
        self.rules = request_triggers::Rules::capture(snapshot, view, budget).map_err(aux_context::refusal)?
            .map_or(RequestRules::None, RequestRules::Captured);
        Ok(())
    }

    /// Takes the texts of a deferred schema as a script's own context rendered them, each after its stored form.
    pub(super) fn set_rendered(&mut self, texts: Vec<(Text, Text)>, snapshot: &PreparationSnapshot, budget: &Budget) -> Result<(), PreparationError> {
        if self.defers_schema() { self.schema = Some(aux_context::rendered(texts, snapshot, budget)?); }
        Ok(())
    }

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
        self.before_request || self.after_request || self.body_intercepters || !matches!(self.tools, AuxTools::None)
            || self.targets.iter().any(|target| match &target.attempt {
                Attempt::Compatible(CompatibleProvider::Plugin(_)) => true,
                // The page stores the images of the reply.
                Attempt::Compatible(CompatibleProvider::Gemini(config)) => config.answers_with_images() && self.images.is_none(),
                _ => false,
            })
    }

    /// Keeps the images of the reply for a caller without a port, which passes them on with its result.
    pub(super) fn keep_images(mut self) -> Self {
        self.images = Some(Arc::default());
        self
    }

    pub(super) fn take_images(&self) -> Vec<ReplyImage> {
        self.images.as_ref().map(|images| std::mem::take(&mut *images.lock().unwrap_or_else(PoisonError::into_inner))).unwrap_or_default()
    }

    /// Whether the request calls the page if it can. A Gemini model can answer with an image that no setting announces.
    pub(super) fn uses_plugin_port(&self) -> bool {
        self.needs_plugin_port() || self.targets.iter().any(|target|
            matches!(&target.attempt, Attempt::Compatible(CompatibleProvider::Gemini(config)) if !config.is_streaming()))
    }

    /// The heap the plan holds outside any budget.
    pub(super) fn retained_bytes(&self) -> usize {
        self.http_error_prefix.len() + self.banned.retained_bytes() + self.banned_text.retained_bytes() + self.tools.retained_bytes() + self.targets.iter().map(|target| {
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
                Attempt::BlockedPlugin(_) | Attempt::Compatible(CompatibleProvider::BlockedPlugin(_) | CompatibleProvider::Unbuilt(_)) => 0,
                Attempt::Thrown(message) => message.len() * size_of::<u16>(),
            };
            size_of::<Target>() + target.explicit.as_ref().map_or(0, String::len) + bytes
        }).sum::<usize>()
    }

    #[cfg(test)]
    pub(super) fn ollama(host: &str, model: &str, user_agent: &str) -> Self {
        let attempt = Attempt::Ollama(OllamaTarget { host: host.into(), model: model.into(), streaming: false, think: None,
            user_agent: user_agent.into(), retries: 0, cloud: None, additional: None, format: None });
        Self { guard: None, progress: None, tools: AuxTools::None, mode: "memory", direct: false, http_error_prefix: DEFAULT_HTTP_ERROR_PREFIX.into(), targets: vec![Target::new(attempt, false)], schema: None,
            blank_fallback: false, banned: Arc::default(), banned_text: BannedText::default(), before_request: false, after_request: false, body_intercepters: false,
            rules: RequestRules::None, images: None }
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

#[cfg(test)]
#[path = "aux_request_tests.rs"]
pub(super) mod tests;
