//! The route's CBS stage: the native CBS processor over the stored records `risuChatParser` reads during a send.

use risunest_cbs_experimental::cbs::processor::{Calculator, LocalTime, Processor, Snapshot, Source, TimeZone};
#[cfg(test)]
use risunest_cbs_experimental::cbs::processor::MetadataScope;
use risunest_ir::clock::Clock;
use risunest_ir::rng::Rng;
use risunest_ir::stage::{Effect, ScopedTextProcessor, StageError, TextContext, TextOutput, TextProcessor, TextScope};
use risunest_ir::{json::parse_json, Budget, Charge, Text, Value};
use risunest_prompt::machine::PromptInput;
use risunest_records::modules::{module_lorebooks, SelectedModules};
use risunest_records::root::copy;
use risunest_records::settings::Settings;
use risunest_triggers::input::TriggerList;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::mem::size_of;
use std::sync::Arc;

// Only literal registrations are known before evaluating a stored prompt.
pub(super) fn uses_unavailable_registration(prompt: &str, host: Option<&HostCapture>) -> bool {
    let declined = crate::cbs_records::send_declines(host.and_then(|host| host.cbs.as_ref()));
    prompt.split("{{").skip(1).any(|body| {
        let Some((name, _)) = body.split_once([':', '}']) else { return false; };
        risunest_cbs_experimental::cbs::parser::registered_function_id(&name.encode_utf16().collect::<Vec<_>>())
            .is_some_and(|id| declined.contains(&id))
    })
}

#[path = "output_admission.rs"]
mod output_admission;

pub(super) fn admit_output_source(input: &PromptInput, host: Option<&HostCapture>, source: &[u16], budget: &Budget)
    -> Result<(), StageError> {
    let snapshot = snapshot(input, budget, host)?;
    output_admission::admit_source(&snapshot, source, output_admission::Scope::Strict, budget)
}

pub(super) fn admit_output_replacement(input: &PromptInput, host: Option<&HostCapture>, replacement: &[u16], budget: &Budget)
    -> Result<(), StageError> {
    let snapshot = snapshot(input, budget, host)?;
    output_admission::admit(&snapshot, replacement, budget)
}

pub(super) fn admit_trigger_sources(input: &PromptInput, host: Option<&HostCapture>, lists: &[TriggerList], mode: &str, budget: &Budget)
    -> Result<Snapshot, StageError> {
    use output_admission::Scope;
    fn visit(snapshot: &Snapshot, value: &Value, scope: Scope, budget: &Budget) -> Result<(), StageError> {
        match value {
            Value::Text(text) => {
                budget.work(text.len_units())?;
                let _charge = budget.reserve_owned(text.len_units().saturating_mul(2))?;
                let units = text.units().collect::<Vec<_>>();
                if risunest_cbs_experimental::cbs::parser::has_cbs_syntax(&units) {
                    output_admission::admit_source(snapshot, &units, scope, budget)?;
                }
            }
            Value::Array(values) => for value in values.as_slice() { visit(snapshot, value, scope, budget)?; },
            Value::Object(entries) => for (_, value) in entries.as_slice() { visit(snapshot, value, scope, budget)?; },
            _ => {}
        }
        Ok(())
    }
    let snapshot = snapshot(input, budget, host)?;
    let scope = if mode == "request" { Scope::RequestTrigger } else { Scope::OutputTrigger };
    for trigger in lists.iter().flat_map(|list| list.triggers.array().unwrap_or_default()) {
        // A Lua-led trigger also evaluates its conditions outside its declared phase.
        let effects = trigger.get(b"effect", budget)?.and_then(Value::array).unwrap_or_default();
        if !risunest_records::root::is_text(trigger.get(b"type", budget)?, mode) {
            let Some(first) = effects.first() else { continue };
            if !risunest_records::root::is_text(first.get(b"type", budget)?, "triggerlua") { continue; }
        }
        if let Some(conditions) = trigger.get(b"conditions", budget)? { visit(&snapshot, conditions, scope, budget)?; }
        for effect in effects {
            let kind = effect.get(b"type", budget)?;
            if mode == "request" && !matches!(kind, Some(Value::Text(name)) if risunest_triggers::runner::request_effect(name)) {
                continue;
            }
            if !risunest_records::root::is_text(kind, "triggerlua") {
                visit(&snapshot, effect, scope, budget)?;
            }
        }
    }
    Ok(snapshot)
}

/// Ollama entries of `getModelInfo` in the property order used by `JSON.stringify`.
pub(crate) const OLLAMA_HOSTED: &str = r#"{"id":"ollama-hosted","name":"Local","fullName":"Ollama Local","provider":16,"format":15,"flags":[6,8],"parameters":["temperature","top_p","frequency_penalty","presence_penalty"],"tokenizer":0,"recommended":true,"shortName":"Local","internalID":"ollama-hosted"}"#;
pub(crate) const OLLAMA_CLOUD: &str = r#"{"id":"ollama-cloud","name":"Cloud","fullName":"Ollama Cloud","provider":16,"format":15,"flags":[6,8],"parameters":["temperature","top_p","frequency_penalty","presence_penalty"],"tokenizer":0,"recommended":true,"shortName":"Cloud","internalID":"ollama-cloud"}"#;

/// The WebView state sampled at reservation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct HostCapture {
    time_zone: Zone,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cbs: Option<crate::cbs_records::CbsHost>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) month_names: Option<Box<super::chat_template::MonthLabels>>,
    /// A recovery start keeps regex off, so a script run takes only the character's scripts.
    regex_excluded: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) display_recovery: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) plugins: Option<PluginCapture>,
    /// Total rows in the selected, persisted window when the page can use summary-aware history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) summary_aware_total: Option<usize>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) block_plugins: bool,
    #[serde(default, rename = "localMiniLM", skip_serializing_if = "std::ops::Not::not")]
    pub(crate) local_mini_lm: bool,
    /// Post-output inference uses a separate port after the preparation host has closed.
    #[serde(default, rename = "emotionMiniLM", skip_serializing_if = "std::ops::Not::not")]
    pub(super) emotion_mini_lm: bool,
    /// The initiating page can generate an image from a completed reply's prompt.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) image_view: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) local_distil_bart: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) finish_local_embedding_on_stop: bool,
    #[serde(default, deserialize_with = "context_limit_error", skip_serializing_if = "Option::is_none")]
    hanurai_context_limit_error: Option<String>,
    #[serde(default, deserialize_with = "context_limit_error", skip_serializing_if = "Option::is_none")]
    http_error_prefix: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) low_spec: bool,
    /// The page serves callbacks reached during preparation.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) page_calls: bool,
}

fn context_limit_error<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    Ok(Option::<String>::deserialize(deserializer)?.filter(|text| {
        text.len() <= 512 && !text.trim().is_empty() && !text.chars().any(char::is_control)
    }))
}

impl HostCapture {
    pub(super) fn hanurai_context_limit_error(&self) -> Option<&str> { self.hanurai_context_limit_error.as_deref() }
    pub(super) fn http_error_prefix(&self) -> Option<&str> { self.http_error_prefix.as_deref() }

    pub(super) fn provider(&self) -> Option<&PluginProvider> {
        self.plugins.as_ref()?.provider.as_ref()
    }

    pub(super) fn provider_for(&self, id: &str, preset: &serde_json::Value, root: &serde_json::Value) -> Option<&PluginProvider> {
        let plugins = self.plugins.as_ref()?;
        plugins.request_provider.iter().chain(&plugins.provider).chain(&plugins.fallback_providers)
            .filter(|provider| provider.matches_model(id, preset, root))
            // A V3 model and the legacy custom target can share a registered name.
            .min_by_key(|provider| provider.model.is_some())
    }

    pub(super) fn has_request_provider(&self) -> bool {
        self.plugins.as_ref().is_some_and(|plugins| plugins.request_provider.is_some()
            || plugins.provider.is_some() || !plugins.fallback_providers.is_empty())
    }

    pub(super) fn has_before_request(&self) -> bool {
        self.plugins.as_ref().is_some_and(|report| report.settled && report.replacer_before_request != 0)
    }

    pub(super) fn has_after_request(&self, streaming: bool) -> bool {
        (!streaming || self.has_request_provider())
            && self.plugins.as_ref().is_some_and(|report| report.settled && report.replacer_after_request != 0)
    }

    pub(super) fn needs_aux_exchange(&self) -> bool {
        self.has_before_request() || self.has_after_request(false) || self.has_body_intercepters()
            || self.plugins.as_ref().is_some_and(|report| report.settled && !report.aux_providers.is_empty())
    }

    pub(super) fn has_edit_process(&self) -> bool {
        self.plugins.as_ref().is_some_and(|report| report.settled && report.edit_process != 0)
    }

    pub(super) fn needs_exchange(&self, streaming: bool) -> bool {
        self.has_before_request() || self.has_after_request(streaming) || self.has_edit_process() || self.has_edit_output()
            || self.has_body_intercepters() || self.has_request_provider()
    }

    /// `editoutput` handlers the reply runs: once on a buffered reply, and on a stream for each processed snapshot.
    pub(super) fn has_edit_output(&self) -> bool {
        self.plugins.as_ref().is_some_and(|report| report.settled && report.edit_output != 0)
    }

    pub(super) fn has_body_intercepters(&self) -> bool {
        self.plugins.as_ref().is_some_and(|report| report.settled && report.body_intercepters != 0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(Default))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PluginCapture {
    /// All plugins have finished starting.
    pub(crate) settled: bool,
    pub(crate) edit_process: u32,
    pub(crate) edit_output: u32,
    #[serde(default)]
    pub(crate) edit_display: u32,
    pub(crate) replacer_before_request: u32,
    pub(crate) replacer_after_request: u32,
    pub(crate) chat_output: u32,
    pub(crate) body_intercepters: u32,
    /// The `plugin:` MCP ids registered in the page, in the form the store keeps text.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) mcp_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) provider: Option<PluginProvider>,
    /// The separate main request target. Prompt metadata and tokenization still use `provider`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) request_provider: Option<PluginProvider>,
    /// Distinct explicit main targets not already captured above.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) fallback_providers: Vec<PluginProvider>,
    /// Only providers the reserved sub-request can select, including fallback targets.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) aux_providers: Vec<PluginProvider>,
    /// Start triggers can choose model or submodel independently of the memory request.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) script_providers: Vec<PluginProvider>,
}

/// A legacy `custom` model has no V3 descriptor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PluginProvider {
    pub name: String,
    pub registered: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokenizer: Option<String>,
    #[serde(default)]
    pub tokenizer_function: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<serde_json::Value>,
}

impl PluginProvider {
    // setPreset keeps the current provider when the preset omits it.
    pub(super) fn current_name<'a>(preset: &'a serde_json::Value, root: &'a serde_json::Value) -> &'a str {
        preset["currentPluginProvider"].as_str().or_else(|| root["currentPluginProvider"].as_str()).unwrap_or_default()
    }

    pub(super) fn matches_model(&self, id: &str, preset: &serde_json::Value, root: &serde_json::Value) -> bool {
        if id == "custom" {
            Self::current_name(preset, root) == self.name
        } else {
            self.model_for(id).is_some()
        }
    }

    pub(super) fn model_for(&self, id: &str) -> Option<&serde_json::Value> {
        self.model.as_ref().filter(|model| self.registered && id.strip_prefix("pluginmodel:::") == Some(self.name.as_str())
            && model["id"] == id)
    }

    pub(super) fn flags(model: &serde_json::Value) -> Vec<risunest_ir::provider::LlmFlag> {
        super::inputs::array(&model["flags"]).iter().filter_map(|flag| flag.as_f64().and_then(risunest_providers::catalog::flag_of)).collect()
    }
}

/// The offsets `Date`'s local getters add: each `[start, offset]` holds from its start until the next one, in
/// milliseconds, up to `end`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Zone { transitions: Vec<(i64, i64)>, end: i64 }

impl HostCapture {
    #[cfg(test)]
    pub(crate) fn new(transitions: Vec<(i64, i64)>, end: i64) -> Self {
        Self { time_zone: Zone { transitions, end }, cbs: None, month_names: None, regex_excluded: false,
            display_recovery: false, plugins: None, summary_aware_total: None, block_plugins: false,
            local_mini_lm: false, emotion_mini_lm: false, local_distil_bart: false, finish_local_embedding_on_stop: false,
            hanurai_context_limit_error: None, http_error_prefix: None,
            image_view: false, page_calls: false, low_spec: false }
    }

    #[cfg(test)]
    pub(crate) fn with_regex_excluded(self, regex_excluded: bool) -> Self { Self { regex_excluded, ..self } }

    pub(crate) fn regex_excluded(&self) -> bool { self.regex_excluded }

    pub(super) fn time_zone(&self) -> Option<TimeZone> {
        crate::cbs_records::local_time_zone(&self.time_zone.transitions, self.time_zone.end)
    }
}

/// The stored records and host state consumed by the send's CBS calls.
pub(super) fn snapshot(input: &PromptInput, budget: &Budget, host: Option<&HostCapture>) -> Result<Snapshot, StageError> {
    let crate::cbs_records::Records { user, mut database } =
        crate::cbs_records::read(input, false, budget, |settings, model| send_model_info(settings, model, host, budget))?;
    database.local_time = host.and_then(HostCapture::time_zone).map(|zone| LocalTime { zone, ..LocalTime::default() });
    Ok(crate::cbs_records::send_snapshot(user, database, host.and_then(|host| host.cbs.as_ref())))
}

/// `getModelInfo(db.aiModel)` for the models whose record the route builds, from the stored `aiModel`.
fn send_model_info(settings: &Settings<'_>, model_value: Option<&Value>, host: Option<&HostCapture>, budget: &Budget)
    -> Result<Option<Value>, StageError> {
    Ok(match model_value {
        Some(Value::Text(id)) if id.as_unicode().is_some_and(|id| id.starts_with("pluginmodel:::")) =>
            host.and_then(HostCapture::provider).and_then(|provider| provider.model_for(id.as_unicode()?))
                .map(|model| super::prepare::ir_value(model, 0, budget)).transpose()?,
        Some(Value::Text(id)) if id.equals_ascii(b"custom") || id.equals_ascii(b"reverse_proxy") || id.equals_ascii(b"openrouter") || id.equals_ascii(b"nanogpt")
            || ((id.equals_ascii(b"ollama-hosted") || id.equals_ascii(b"ollama-cloud")) && settings.truthy("enableCustomFlags", budget)?)
            || id.as_unicode().is_some_and(|id| id.starts_with("xcustom:::") || risunest_providers::catalog::is_direct_anthropic(id)
                || risunest_providers::catalog::is_bedrock_claude(id)
                || risunest_providers::catalog::is_direct_openai_chat(id)
                || risunest_providers::catalog::is_direct_openai_responses(id)
                || risunest_providers::catalog::is_direct_deepseek(id)
                || risunest_providers::catalog::is_direct_deepinfra(id)
                || risunest_providers::catalog::is_direct_gemini(id)
                || risunest_providers::catalog::is_direct_mistral(id)
                || risunest_providers::catalog::is_horde(id)
                || risunest_providers::catalog::is_text_template(id)
                || risunest_providers::catalog::is_direct_novelai(id)
                || risunest_providers::catalog::is_direct_novellist(id)
                || risunest_providers::catalog::is_direct_legacy_instruct(id)
                || risunest_providers::catalog::is_echo(id)
                || risunest_providers::catalog::is_direct_cohere(id)) => {
            let source = super::profile::ProviderSource::new(settings, &["enableCustomFlags", "customFlags", "customModels"], budget)?;
            use risunest_providers::openai_compatible::BuildError;
            Some(risunest_providers::catalog::model_record(id, &source, budget).map_err(|error| match error {
                BuildError::Budget(error) => StageError::from(error),
                _ => StageError::Unsupported(std::borrow::Cow::Borrowed("model")),
            })?)
        }
        Some(Value::Text(id)) if id.equals_ascii(b"ollama-hosted") && !settings.truthy("enableCustomFlags", budget)? =>
            Some(parse_json(OLLAMA_HOSTED, budget)?),
        Some(Value::Text(id)) if id.equals_ascii(b"ollama-cloud") && !settings.truthy("enableCustomFlags", budget)? =>
            Some(parse_json(OLLAMA_CLOUD, budget)?),
        _ => None,
    })
}

// A host-dependent form keeps its route refusal name.
fn refusal(error: StageError) -> StageError {
    let reason = match &error {
        StageError::Unsupported(reason) => &**reason,
        _ => return error,
    };
    match reason {
        "declined:screenwidth" => StageError::Unsupported(Cow::Borrowed("cbs.screenwidth")),
        "declined:screenheight" => StageError::Unsupported(Cow::Borrowed("cbs.screenheight")),
        "declined:metadata" => StageError::Unsupported(Cow::Borrowed("cbs.metadata")),
        "local-time" | "time-zone-range" => StageError::Unsupported(Cow::Borrowed("cbs.local-time")),
        _ => StageError::Unsupported(Cow::Borrowed("cbs")),
    }
}

#[derive(Clone)]
pub(super) struct RouteText { text: Box<Processor<super::rng::SharedRng>> }

impl RouteText {
    pub(super) fn new(input: &PromptInput, budget: &Budget, rng: super::rng::SharedRng,
        clock: Arc<dyn Clock + Send + Sync>, host: Option<&HostCapture>) -> Result<Self, StageError> {
        let snapshot = snapshot(input, budget, host)?;
        Ok(Self { text: Box::new(Processor::with_clock(snapshot, rng, clock)) })
    }
}

impl TextProcessor for RouteText {
    fn process(&mut self, input: &Text, context: &TextContext, budget: &Budget) -> Result<TextOutput, StageError> {
        self.text.process(input, context, budget).map_err(refusal)
    }
    fn apply(&mut self, effect: &Effect, budget: &Budget) -> Result<(), StageError> {
        self.text.apply(effect, budget).map_err(refusal)
    }
}

/// A fixed `Date.now()` and `Math.random()` tape, as the TS oracles stub them: without a reading the run reads the
/// system clock, without a tape it draws from the operating system, and a run past its tape fails.
#[cfg(test)]
#[derive(Debug, Clone, Default)]
pub(crate) struct Entropy { pub(crate) now: Option<f64>, pub(crate) draws: Option<Vec<f64>> }

#[cfg(test)]
impl Entropy {
    pub(crate) fn pinned(now: f64, draws: &[f64]) -> Self { Self { now: Some(now), draws: Some(draws.to_vec()) } }
}

/// Where a CBS run reads `Date.now()` and draws `Math.random()`.
pub(crate) enum Draws {
    /// The system clock at each reading and operating-system draws.
    Fresh,
    #[cfg(test)]
    Pinned(Entropy),
}

/// The CBS stage over [`snapshot`] with the reservation's host capture, reading `Date.now()` and drawing `Math.random()`
/// as `draws` says.
pub(super) fn processor(input: &PromptInput, budget: &Budget, draws: &Draws, host: Option<&HostCapture>)
    -> Result<Box<dyn TextProcessor + Send>, StageError> {
    let runtime = super::rng::RunEntropy::new(draws);
    processor_with_runtime(input, budget, runtime.rng, runtime.clock, host)
}

pub(super) fn processor_with_runtime(input: &PromptInput, budget: &Budget, rng: super::rng::SharedRng,
    clock: Arc<dyn Clock + Send + Sync>, host: Option<&HostCapture>) -> Result<Box<dyn TextProcessor + Send>, StageError> {
    Ok(Box::new(RouteText::new(input, budget, rng, clock, host)?))
}

trait LuaProcessor: Send + Sync {
    fn processor(&self) -> Box<dyn ScopedTextProcessor + Send>;
    fn with_history(&self, messages: Value, edits: &[&Effect], budget: &Budget) -> Result<Arc<dyn LuaProcessor>, StageError>;
}

impl<R: Rng + Send + Sync + Clone + 'static> LuaProcessor for Processor<R> {
    fn processor(&self) -> Box<dyn ScopedTextProcessor + Send> { Box::new(self.clone()) }

    fn with_history(&self, messages: Value, edits: &[&Effect], budget: &Budget) -> Result<Arc<dyn LuaProcessor>, StageError> {
        let mut next = self.clone();
        next.apply(&Effect::Message(risunest_ir::stage::MessageEdit::Replace { messages }), budget)?;
        for edit in edits { next.apply(edit, budget)?; }
        Ok(Arc::new(next))
    }
}

/// The stage's unedited CBS view. Each Lua job gets its own overlay on the shared host records
/// and continues drawing from the stage's clock and random source.
#[derive(Clone)]
pub(crate) struct LuaSeed {
    pub(crate) module_lore: Arc<[Value]>,
    pub(crate) lore_rng: super::lua_lore::LoreRng,
    pub(crate) max_context: f64,
    pub(crate) template_default_variables: Arc<str>,
    pub(crate) username: Arc<str>,
    pub(crate) persona_prompt: Arc<str>,
    factory: Arc<dyn LuaProcessor>,
    _charge: Arc<Charge>,
}

impl LuaSeed {
    pub(super) fn capture(input: &PromptInput, modules: &SelectedModules, rng: super::rng::SharedRng,
        clock: Arc<dyn Clock + Send + Sync>, host: Option<&HostCapture>, budget: &Budget) -> Result<Self, StageError> {
        Self::new(snapshot(input, budget, host)?, input, modules, rng, clock, budget)
    }

    pub(crate) fn new<R: Rng + Send + Sync + Clone + 'static>(mut snapshot: Snapshot, input: &PromptInput,
        modules: &SelectedModules, rng: R, clock: Arc<dyn Clock + Send + Sync>, budget: &Budget) -> Result<Self, StageError> {
        let Source::Database(database) = &mut snapshot.source else { return Err(StageError::Invalid("lua-database".into())) };
        let card = database.character.as_mut().ok_or_else(|| StageError::Invalid("lua-character".into()))?;
        card.global_lore = crate::cbs_records::values(input.character.get(b"globalLore", budget)?, budget)?.unwrap_or_default();
        card.chat.local_lore = crate::cbs_records::values(input.conversation.get(b"localLore", budget)?, budget)?.unwrap_or_default();
        let records = modules.records().iter().collect::<Vec<_>>();
        let entries = module_lorebooks(&records, budget)?;
        let units = snapshot.user.len().saturating_add(database.persona_prompt.len()).saturating_add(database.template_default_variables.len());
        budget.work(units)?;
        let charge = budget.reserve_owned(units.saturating_mul(3).saturating_add(entries.len().saturating_mul(size_of::<Value>())))?;
        // The CBS host converts entries to its JSON representation. Lua's exact comment lookup needs the original fields.
        database.module_lorebooks = entries.iter().map(|entry| copy(entry, budget)).collect::<Result<_, _>>()?;
        let username = String::from_utf16_lossy(&snapshot.user).into();
        let persona_prompt = String::from_utf16_lossy(&database.persona_prompt).into();
        let template_default_variables = String::from_utf16_lossy(&database.template_default_variables).into();
        let max_context = database.max_context;
        let lore_rng = super::lua_lore::LoreRng::new(rng.clone());
        // Lua's TextScope supplies no manual trigger ID.
        snapshot.declined.retain(|name| !matches!(*name, "lorebook" | "trigger_id"));
        let processor = Processor::with_clock(snapshot, rng, clock);
        let module_lore = entries.into_iter().map(|entry| copy(entry, budget)).collect::<Result<Vec<_>, _>>()?;
        Ok(Self { module_lore: module_lore.into(), lore_rng, max_context, template_default_variables, username, persona_prompt,
            factory: Arc::new(processor), _charge: Arc::new(charge) })
    }

    pub(crate) fn processor(&self) -> Box<dyn ScopedTextProcessor + Send> { self.factory.processor() }

    /// A later listener sees the current rows and earlier character and local lore edits together.
    pub(super) fn set_history(&mut self, messages: Value, edits: &[&Effect], budget: &Budget) -> Result<(), StageError> {
        self.factory = self.factory.with_history(messages, edits, budget)?;
        Ok(())
    }
}

/// The CBS a start trigger evaluates against its own variables (`risuChatParser` inside `runTrigger`): the prompt's
/// snapshot with its declines, drawing from the prompt's `Math.random()` and reading its clock.
pub(super) struct ScopedText { text: Processor<super::rng::SharedRng> }

impl ScopedText {
    pub(super) fn from_snapshot(snapshot: Snapshot, rng: super::rng::SharedRng, clock: Arc<dyn Clock + Send + Sync>) -> Self {
        Self { text: Processor::with_clock(snapshot, rng, clock) }
    }
}

impl TextProcessor for ScopedText {
    fn process(&mut self, input: &Text, context: &TextContext, budget: &Budget) -> Result<TextOutput, StageError> {
        self.text.process(input, context, budget).map_err(refusal)
    }
    fn apply(&mut self, effect: &Effect, budget: &Budget) -> Result<(), StageError> {
        self.text.apply(effect, budget).map_err(refusal)
    }
}

impl Calculator for ScopedText {
    fn calc_string(&self, expression: &[u16], budget: &Budget) -> Result<Option<Text>, StageError> {
        self.text.calc_string(expression, budget).map_err(refusal)
    }
}

impl ScopedTextProcessor for ScopedText {
    fn process_scoped(&mut self, input: &Text, context: &TextContext, scope: TextScope<'_>, budget: &Budget) -> Result<Text, StageError> {
        self.text.process_scoped(input, context, scope, budget).map_err(|error| match error {
            // A truthy value other than a string, such as a number or object a trigger wrote, reads as a `{text, var}`
            // result: TS throws a TypeError reading its missing `var`, or reads the `var` it holds. The route leaves such
            // a send to TS.
            StageError::Invalid(name) if name == "matcher-result" => StageError::Unsupported(Cow::Borrowed("triggers")),
            StageError::Unsupported(name) if name == "matcher-result-var" => StageError::Unsupported(Cow::Borrowed("triggers")),
            error => refusal(error),
        })
    }
}

pub(super) fn scoped_processor(input: &PromptInput, budget: &Budget, rng: super::rng::SharedRng, clock: Arc<dyn Clock + Send + Sync>,
    host: Option<&HostCapture>) -> Result<ScopedText, StageError> {
    Ok(ScopedText::from_snapshot(snapshot(input, budget, host)?, rng, clock))
}

#[cfg(test)]
mod tests {
    use super::*;
    use risunest_cbs_experimental::cbs::processor::{Character as Card, Chat, Database};
    use risunest_cbs_experimental::cbs::Units;
    use std::collections::HashMap;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn global_variables_keep_nullish_defaults_and_stored_empty_text() {
        let budget = Budget::new(risunest_ir::Limits {
            max_owned_bytes: 1 << 24, max_json_bytes: 1 << 20, max_text_units: 1 << 20, max_values: 1 << 16,
            max_depth: 64, max_work: 1 << 20,
        }, Arc::new(AtomicBool::new(false))).unwrap();
        let parse = |json| parse_json(json, &budget).unwrap();
        let input = PromptInput {
            root: parse(r#"{"globalChatVariables":{
                "rootNull":null,"rootEmpty":"","localNull":"root","localEmpty":"root","override":"root"
            }}"#),
            preset: None,
            character: parse(r#"{"chaId":"synthetic","name":"Card"}"#),
            conversation: parse(r#"{"id":"synthetic-chat","message":[],
                "GLGlobalVariables":{"localNull":null,"localEmpty":"","override":"local"}
            }"#),
            history_start: None,
            history_ended_at_all_before: false,
            continue_instruction: false,
        };
        let mut processor = processor(&input, &budget, &Draws::Fresh, None).unwrap();
        let source = Text::from_str(concat!("{{getglobalvar::rootNull}}|{{getglobalvar::rootEmpty}}|",
            "{{getglobalvar::localNull}}|{{getglobalvar::localEmpty}}|{{getglobalvar::override}}"), &budget).unwrap();
        let output = processor.process(&source, &TextContext::default(), &budget).unwrap();
        assert_eq!(output.text.as_unicode(), Some("null||root|root|local"));
    }

    // The send snapshot field by field: maps sorted, values as `JSON.stringify` writes them, and the author note link by
    // what it resolves the stored note to.
    fn describe(snapshot: Snapshot, input: &PromptInput, budget: &Budget) -> String {
        use std::collections::BTreeMap;
        use std::fmt::Write as _;
        let text = |units: &[u16]| String::from_utf16_lossy(units);
        let opt = |units: &Option<Units>| units.as_deref().map_or("<undefined>".to_owned(), |units| format!("{:?}", text(units)));
        let json = |value: &Value| risunest_ir::json::stringify(value, budget).unwrap()
            .map_or("<undefined>".to_owned(), |text| String::from_utf16_lossy(&text.units().collect::<Vec<_>>()));
        let list = |values: &[Value]| format!("[{}]", values.iter().map(json).collect::<Vec<_>>().join(","));
        let entries = |values: &Option<Vec<Value>>| values.as_deref().map_or("<undefined>".to_owned(), list);
        let map = |values: &HashMap<Units, Units>| {
            format!("{:?}", values.iter().map(|(key, value)| (text(key), text(value))).collect::<BTreeMap<_, _>>())
        };
        let Snapshot { user, source, consistant_char, tokenize_accurate, arg, declined } = snapshot;
        let Source::Database(database) = source else { panic!("a send snapshot without a database") };
        let Database { character, persona_prompt, main_prompt, jailbreak, global_note, author_notes, template_default_variables,
            global_variables, model, sub_model, jailbreak_toggle, max_context, trigger_id, viewport, modules, module_lorebooks,
            model_info, metadata_scope, language, platform, local_time } = *database;
        let model_metadata_only = metadata_scope == MetadataScope::ModelOnly;
        let mut out = String::new();
        writeln!(out, "user={:?} consistant_char={consistant_char} tokenize_accurate={tokenize_accurate} arg={arg:?}", text(&user)).unwrap();
        writeln!(out, "declined={declined:?}").unwrap();
        writeln!(out, "persona_prompt={:?} main_prompt={} jailbreak={} global_note={}", text(&persona_prompt), opt(&main_prompt),
            opt(&jailbreak), opt(&global_note)).unwrap();
        writeln!(out, "author_notes={:?} template_default_variables={:?}", author_notes.iter().map(|note| text(note)).collect::<Vec<_>>(),
            text(&template_default_variables)).unwrap();
        writeln!(out, "global_variables={}", map(&global_variables)).unwrap();
        writeln!(out, "model={} sub_model={} jailbreak_toggle={jailbreak_toggle} max_context={max_context} trigger_id={}", opt(&model),
            opt(&sub_model), opt(&trigger_id)).unwrap();
        writeln!(out, "viewport={viewport:?} language={} platform={platform:?} local_time={local_time:?}", opt(&language)).unwrap();
        let modules = modules.iter().map(|module| format!("{}:{}", json(&module.namespace), entries(&module.assets))).collect::<Vec<_>>();
        writeln!(out, "modules={modules:?} module_lorebooks={}", list(&module_lorebooks)).unwrap();
        writeln!(out, "model_info={} model_metadata_only={model_metadata_only}", model_info.as_ref().map_or("<none>".to_owned(), json)).unwrap();
        let Some(Card { id, name, nickname, personality, description, scenario, example_message, first_message, alternate_greetings,
            default_variables, global_lore, emotion_images, additional_assets, prebuilt_asset_command, prebuilt_asset_exclude, chat }) = character
        else {
            writeln!(out, "character=<none>").unwrap();
            return out;
        };
        writeln!(out, "character id={:?} name={:?} nickname={:?} personality={} description={} scenario={} example_message={}",
            text(&id), text(&name), text(&nickname), opt(&personality), opt(&description), opt(&scenario), opt(&example_message)).unwrap();
        writeln!(out, "first_message={} alternate_greetings={:?} default_variables={:?}", opt(&first_message),
            alternate_greetings.iter().map(|greeting| text(greeting)).collect::<Vec<_>>(), text(&default_variables)).unwrap();
        writeln!(out, "global_lore={} emotion_images={} additional_assets={} prebuilt_asset_command={prebuilt_asset_command} \
            prebuilt_asset_exclude={}", list(&global_lore), entries(&emotion_images), entries(&additional_assets),
            entries(&prebuilt_asset_exclude)).unwrap();
        let Chat { id, first_message_index, note, author_note_binding, variables, unreadable_variables, local_variables, messages,
            local_lore, window_start } = chat;
        let stored_note = input.conversation.get(b"note", budget).unwrap();
        let linked = risunest_records::author_note::resolve(author_note_binding.as_ref(), stored_note, budget).unwrap();
        writeln!(out, "chat id={} first_message_index={first_message_index} note={} binding={} resolves={}", opt(&id),
            note.as_ref().map_or("<undefined>".to_owned(), json), author_note_binding.is_some(),
            linked.map_or("<undefined>".to_owned(), json)).unwrap();
        writeln!(out, "variables={} unreadable_variables={:?} local_variables={}", map(&variables),
            unreadable_variables.iter().map(|key| text(key)).collect::<std::collections::BTreeSet<_>>(), map(&local_variables)).unwrap();
        writeln!(out, "messages={} local_lore={} window_start={window_start:?}", list(&messages), list(&local_lore)).unwrap();
        out
    }

    // The snapshots the send's CBS reads for a battery of stored records, compared with the committed rendering; with
    // `RUST_CORE_SEND_SNAPSHOT_WRITE=1` the rendering is written instead.
    #[test]
    fn send_snapshot_reads_the_stored_records_as_pinned() {
        let budget = Budget::new(risunest_ir::Limits {
            max_owned_bytes: 1 << 24, max_json_bytes: 1 << 20, max_text_units: 1 << 20, max_values: 1 << 16,
            max_depth: 64, max_work: 1 << 28,
        }, Arc::new(AtomicBool::new(false))).unwrap();
        let parse = |json: &str| parse_json(json, &budget).unwrap();
        let input = |root: &str, preset: Option<&str>, character: &str, conversation: &str, history_start| PromptInput {
            root: parse(root), preset: preset.map(parse), character: parse(character), conversation: parse(conversation), history_start,
            history_ended_at_all_before: false, continue_instruction: false,
        };
        let rich = input(
            r#"{"username":"Root User","personaPrompt":"root persona","personas":[{"id":"p-1","name":"Bound Name",
                "personaPrompt":"bound prompt {{char}}","note":"","icon":""}],"selectedPersona":"p-1",
                "authorNotePresets":[{"id":"an-1","name":"Preset","text":"preset note text"}],
                "globalChatVariables":{"g1":"root","g2":null,"g3":5,"g4":{"x":1}},"templateDefaultVariables":"t1=template\nt2=two",
                "language":"ko","enabledModules":["m-1"],"modules":[{"id":"m-1","name":"M","namespace":"ns"}]}"#,
            Some(r#"{"name":"P","aiModel":"claude-sonnet-4-6","subModel":"sub","mainPrompt":"main {{user}}","jailbreak":"jb",
                "globalNote":"gn","jailbreakToggle":true,"maxContext":12345,"templateDefaultVariables":"t1=preset",
                "promptTemplate":[{"type":"plain","text":"x","role":"system","type2":"normal"},{"type":"authornote","defaultText":""},
                {"type":"authornote","defaultText":"template note"}]}"#),
            r#"{"chaId":"char-1","name":"Card","nickname":"Nick","personality":"pers","desc":"desc","scenario":"scen",
                "exampleMessage":"ex","firstMessage":"first","alternateGreetings":["alt0",7,null],"defaultVariables":"d1=char\nt1=char",
                "emotionImages":[["happy","asset-1"]],"additionalAssets":[["bg","asset-2","png"]],"prebuiltAssetCommand":true,
                "prebuiltAssetExclude":["x"],"firstMsgIndex":0,"globalLore":[{"key":"k","content":"c"}]}"#,
            r#"{"id":"chat-1","fmIndex":1,"authorNotePreset":{"id":"an-1","fingerprint":"0:811c9dc5"},
                "scriptstate":{"$a":"1","$b":null,"$c":2,"$d":{"o":1},"$e":"","plain":"kept"},
                "GLGlobalVariables":{"g1":"local","g2":"null","g5":""},"bindedPersona":"p-1","localLore":[{"key":"l"}],
                "modules":["m-1"],"message":[{"role":"user","data":"hi","chatId":"m0","time":1000},{"role":"char","data":"yo","chatId":"m1"}]}"#,
            Some(2),
        );
        let plain = input(
            r#"{"username":"Root User","personaPrompt":"root persona"}"#,
            None,
            r#"{"chaId":"char-2","name":"Plain"}"#,
            r#"{"id":"chat-2","note":"raw note","authorNotePreset":{"id":"an-1","fingerprint":"1:00000000"},"message":[]}"#,
            None,
        );
        let host = HostCapture::new(vec![(0, 32_400_000)], 4_000_000_000_000);
        let mut out = String::new();
        out.push_str("## rich\n");
        out.push_str(&describe(snapshot(&rich, &budget, Some(&host)).unwrap(), &rich, &budget));
        out.push_str("## rich without host\n");
        out.push_str(&describe(snapshot(&rich, &budget, None).unwrap(), &rich, &budget));
        out.push_str("## plain\n");
        out.push_str(&describe(snapshot(&plain, &budget, None).unwrap(), &plain, &budget));
        for (model, extra) in [
            (r#""reverse_proxy""#, r#","customAPIFormat":2,"enableCustomFlags":true,"customFlags":[1,99]"#),
            (r#""openrouter""#, ""), (r#""nanogpt""#, ""), (r#""claude-sonnet-4-6""#, ""), (r#""gpt-5.5""#, ""),
            (r#""gpt-5.5-response-api""#, ""), (r#""deepseek-chat""#, ""), (r#""gemini-flash-lite-latest""#, ""),
            (r#""ollama-hosted""#, ""), (r#""ollama-hosted""#, r#","enableCustomFlags":true"#), (r#""ollama-cloud""#, ""),
            (r#""unknown-model""#, ""), ("17", ""),
        ] {
            let preset = format!(r#"{{"name":"P","aiModel":{model}{extra}}}"#);
            let arm = input(r#"{}"#, Some(&preset), r#"{"chaId":"c"}"#, r#"{"message":[]}"#, None);
            let Snapshot { source: Source::Database(database), declined, .. } = snapshot(&arm, &budget, None).unwrap() else {
                panic!("a send snapshot without a database")
            };
            let info = database.model_info.as_ref().map_or("<none>".to_owned(), |value| {
                String::from_utf16_lossy(&risunest_ir::json::stringify(value, &budget).unwrap().unwrap().units().collect::<Vec<_>>())
            });
            out.push_str(&format!("## model {model}{extra}\nmodel_info={info}\ndeclined={declined:?}\n"));
        }
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/fixtures/rust-core/native-generation/send-cbs-snapshot.txt");
        if std::env::var("RUST_CORE_SEND_SNAPSHOT_WRITE").as_deref() == Ok("1") {
            std::fs::write(&path, &out).unwrap();
            return;
        }
        let expected = include_str!("../../../tests/fixtures/rust-core/native-generation/send-cbs-snapshot.txt");
        assert!(!expected.is_empty(), "the pinned rendering is missing");
        for (line, (actual, expected)) in out.lines().zip(expected.lines()).enumerate() {
            assert_eq!(actual, expected, "line {}", line + 1);
        }
        assert_eq!(out.lines().count(), expected.lines().count());
    }
}

#[cfg(test)]
#[test]
fn buffered_cbs_reads_the_catalog_model_from_the_bound_preset() {
    use super::prepare::{prompt_input, PREPARATION_LIMITS};
    use crate::persistent_store::generation::preparation_tests::{database, stored};

    use serde_json::json;

    for (id, expected_name, short_name, format, provider, tokenizer) in [
        ("custom", "Plugin Legacy", "Plugin Legacy", 12, 4, 0),
        ("ollama-hosted", "Local", "Local", 15, 16, 0),
        ("ollama-cloud", "Cloud", "Cloud", 15, 16, 0),
        ("reverse_proxy", "Custom API", "Custom API", 0, 4, 0),
        ("claude-sonnet-4-6", "Claude 4.6 Sonnet", "4.6 Sonnet", 2, 1, 6),
        ("gemini-flash-lite-latest", "Gemini Flash Lite Latest", "Gemini Flash Lite Latest", 5, 2, 10),
        ("gemini-flash-lite-latest-vertex", "Gemini Flash Lite Latest Vertex", "Gemini Flash Lite Latest", 6, 3, 10),
        ("novelai_kayra", "Kayra", "Kayra", 9, 8, 5),
        ("novellist", "SuperTrin", "SuperTrin", 7, 6, 7),
        ("novellist_damsel", "Damsel", "Damsel", 7, 6, 7),
        ("instructgpt35", "InstructGPT-3.5", "InstructGPT-3.5", 1, 0, 1),
        ("echo_model", "Echo", "Echo", 19, 14, 0),
        ("horde:::worker/Model", "worker/Model", "worker/Model", 16, 10, 0),
    ] {
        let card = database(&json!({"root":{"aiModel":"ollama-hosted"},"preset":{"aiModel":id,
            "customAPIFormat":2, "enableCustomFlags":id == "reverse_proxy" || id.starts_with("ollama-"), "customFlags":[4]}}));
        let (_directory, mut store, intent) = stored(&card);
        let captured = store.generation_preparation_snapshot(&intent).unwrap();
        let budget = Budget::new(PREPARATION_LIMITS, std::sync::Arc::default()).unwrap();
        let input = prompt_input(&captured, &budget).unwrap();
        let Source::Database(database) = snapshot(&input, &budget, captured.host.as_ref()).unwrap().source else {
            panic!("CBS database missing");
        };
        let model = database.model_info.unwrap_or_else(|| panic!("{id}: CBS model info missing"));
        let Some(Value::Text(name)) = model.get(b"name", &budget).unwrap() else { panic!("model name missing") };
        assert_eq!(name.as_unicode(), Some(expected_name));
        let mut cbs = processor(&input, &budget, &Draws::Fresh, None).unwrap();
        let metadata = concat!(
            "{{metadata::modelName}} / {{metadata::modelshortname}} / {{metadata::modelinternalid}} / ",
            "{{metadata::modelformat}} / {{metadata::modelprovider}} / {{metadata::modeltokenizer}}");
        let replacement = metadata.encode_utf16().collect::<Vec<_>>();
        admit_output_replacement(&input, None, &replacement, &budget).unwrap();
        let source = Text::from_str(&format!("Prefill={{{{prefill_supported}}}}. {metadata}"), &budget).unwrap();
        let result = cbs.process(&source, &TextContext::default(), &budget).unwrap();
        let internal = match id {
            "instructgpt35" => "gpt-3.5-turbo-instruct",
            "gemini-flash-lite-latest-vertex" => "gemini-flash-lite-latest",
            _ => id.strip_prefix("horde:::").unwrap_or(id),
        };
        let expected = format!("Prefill=0. {expected_name} / {short_name} / {internal} / {format} / {provider} / {tokenizer}");
        assert_eq!(result.text.as_unicode(), Some(expected.as_str()));
        let browser = Text::from_str("{{metadata::browserlanguage}}", &budget).unwrap();
        assert_eq!(cbs.process(&browser, &TextContext::default(), &budget).unwrap_err(),
            StageError::Unsupported(Cow::Borrowed("cbs.metadata")));
    }
}
