use super::{inputs::{text, LocalEmbedding, OllamaIntent, PreparationError, PreparationSnapshot, PreparedHypaV3Window, SendMode}, operation::{Owner, Phase, Start, Status, Ticket}, prepare::PreparedSend, preparation_effects::PreparedVariablePlan};
use super::operation::{GenerationLease, NormalizationWitness, NormalizationResolution, NormalizationProjectionResult, OwnerStatus, DispatchState, OutputState, ActiveGeneration};
use super::{ollama_transport::{CloudRequest, Think, ThinkLevel}, owner::{self, CompatibleProvider, Lifecycle, OwnerHost, ReadyConfig, ReadyOllama, ReadyOllamaConfig}};
use super::profile::{CapturedProvider, Profile, SendTarget};
use crate::persistent_store::{generation::{CancelReason, StreamClosing, TerminalDecision}, PersistentStore, StoreError, StoreResult};
use risunest_memory::hypa_v3::{HistoryWindowMemos, HistoryWindowPlan};
use serde_json::Value;
use std::sync::{atomic::{AtomicBool, Ordering}, Arc};
#[cfg(test)]
use super::prepare::{prepare_ollama_owned, PreparedOllamaTurn};
#[cfg(test)]
use std::{collections::BTreeMap, sync::{Mutex, OnceLock, TryLockError, Weak}};

#[derive(Debug)]
pub(crate) enum GenerationError {
    Store(StoreError),
    Preparation(PreparationError),
}

impl From<StoreError> for GenerationError {
    fn from(value: StoreError) -> Self { Self::Store(value) }
}

impl From<PreparationError> for GenerationError {
    fn from(value: PreparationError) -> Self { Self::Preparation(value) }
}

// Execution-absent preparation-only results, kept for the store's legacy preparation tests.
#[cfg(test)]
#[derive(Debug)]
pub(crate) enum PreparedGeneration {
    Ready { owner: Owner, prepared: PreparedOllamaTurn, read_revision: i64, status: Status },
    Existing(Status),
    Failed { error: PreparationError, status: Status },
}

#[derive(Debug)]
pub(crate) enum ReadyPreparation {
    Ready(ReadyOllama),
    Existing(Status),
    Failed { error: PreparationError, status: Status },
}

#[cfg(test)]
enum Outcome<T> {
    Ready(T),
    Existing(Status),
    Failed { error: PreparationError, status: Status },
}

#[derive(Debug)]
pub(crate) struct PreparationServiceError {
    pub(crate) source: StoreError,
    pub(crate) diagnostic: Option<PreparationError>,
}

pub(crate) type PreparationServiceResult<T> = Result<T, PreparationServiceError>;

impl From<StoreError> for PreparationServiceError {
    fn from(source: StoreError) -> Self { Self { source, diagnostic: None } }
}

struct PreparationDiagnostic {
    known: bool,
    discovered: Option<PreparationError>,
}
impl PreparationDiagnostic {
    fn record(&mut self, error: &PreparationError) {
        if !self.known && self.discovered.is_none() { self.discovered = Some(error.clone()); }
    }
}

// Known diagnostics remain in the awaiting owner even if the whole blocking task panics.
// A diagnostic first discovered inside is handed back independently of the store acknowledgement.
async fn preparing_segment<T: Send + 'static>(access: &Arc<dyn owner::OwnerStore>, receive: &Arc<owner::ReceiveWait>, known: Option<PreparationError>,
    work: impl FnOnce(&mut PersistentStore, &mut PreparationDiagnostic) -> StoreResult<T> + Send + 'static)
    -> PreparationServiceResult<T> { let _span = risunest_ir::wait_span!("svc.preparing_segment");
    let (access, receive) = (access.clone(), receive.clone());
    let already_known = known.is_some();
    let queued = std::time::Instant::now();
    let handle = tokio::task::spawn_blocking(move || {
        drop(risunest_ir::spans::Wait::since("queue", queued));
        let mut diagnostic = PreparationDiagnostic { known: already_known, discovered: None };
        let result = receive.run(&*access, |store, _| work(store, &mut diagnostic));
        (result, diagnostic.discovered)
    });
    let (result, discovered) = match handle.await {
        Ok(result) => result,
        Err(_) => (Err(StoreError::Validation { message: "native-generation:segment-failed".into() }), None),
    };
    result.map_err(|source| PreparationServiceError { source, diagnostic: known.or(discovered) })
}

enum CapturedSettings {
    Ollama(CapturedOllama),
    Compatible(CapturedProvider),
}

impl CapturedSettings {
    #[cfg(test)]
    fn capture(snapshot: &PreparationSnapshot) -> Result<Self, PreparationError> {
        let target = super::profile::send_targets(snapshot)?.into_iter().next().expect("send target");
        Self::for_target(snapshot, target, &mut None)
    }

    fn for_target(snapshot: &PreparationSnapshot, target: SendTarget<'_>,
        records: &mut Option<super::tool_records::ToolRecords>) -> Result<Self, PreparationError> {
        match target.capture_provider(snapshot, records)? {
            Some(captured) => Ok(Self::Compatible(captured)),
            None => capture_ollama(&snapshot.root, target.streaming, target.profile).map(Self::Ollama),
        }
    }

    fn ready(self, prepared: &mut super::prepare::PreparedOllamaTurn, snapshot: &PreparationSnapshot, host: &OwnerHost,
        renamed: Option<&str>, single: bool) -> ReadyConfig {
        match self {
            Self::Ollama(config) => ReadyConfig::Ollama(config.ready(host)),
            Self::Compatible(CapturedProvider { mut provider, base_label, first_system }) => {
                // applyChatTemplate reads the current character's name, even when CBS uses a nickname.
                let char_name = || renamed.map(str::to_owned)
                    .or_else(|| (!snapshot.history.character["name"].is_null()).then(|| prepared.character_name.clone()));
                match &mut provider {
                    CompatibleProvider::OpenAiCompatible(config) => {
                        if single && !config.is_responses() { config.set_chat_bias(std::mem::take(&mut prepared.chat_bias)); }
                        if let Some(template) = &mut config.instruct_template {
                            template.set_names(char_name(), prepared.user_name.clone());
                        }
                    }
                    CompatibleProvider::Gemini(config) => config.capture_images(snapshot, host.inlay_encoder.as_ref()),
                    CompatibleProvider::TextTemplate(config) => {
                        config.set_names(char_name(), prepared.user_name.clone());
                        if single { config.set_stop_strings(prepared.stop_strings.take()); }
                    }
                    CompatibleProvider::NovelList(config) if single => config.set_bias(std::mem::take(&mut prepared.bias)),
                    CompatibleProvider::NovelAi(config) if single => {
                        config.set_bias(std::mem::take(&mut prepared.bias), std::mem::take(&mut prepared.bias_tokens));
                    }
                    _ => {}
                }
                let messages = if single { prepared.buffered_messages.take().expect("profile prepared a provider prompt") }
                    else { Vec::new() };
                let before_request = snapshot.host.as_ref().is_some_and(super::cbs::HostCapture::has_before_request);
                ReadyConfig::Compatible { provider, messages, before_request, base_label, first_system }
            }
        }
    }
}

struct CapturedPlan {
    first: CapturedSettings,
    remaining: Vec<(CapturedSettings, Option<risunest_providers::common::reformat::MessageFormat>)>,
    base_label: String,
}

impl CapturedPlan {
    fn capture(snapshot: &PreparationSnapshot) -> Result<Self, PreparationError> { let _span = risunest_ir::span!("svc.capture");
        let mut targets = super::profile::send_targets(snapshot)?.into_iter();
        let mut records = None;
        let first = CapturedSettings::for_target(snapshot, targets.next().expect("send target"), &mut records)?;
        let mut remaining = Vec::with_capacity(targets.len());
        for target in targets {
            remaining.push(Self::capture_fallback(snapshot, target, &mut records)?);
        }
        Ok(Self { first, remaining, base_label: super::profile::base_label(snapshot)? })
    }

    fn capture_fallback(snapshot: &PreparationSnapshot, target: SendTarget<'_>, records: &mut Option<super::tool_records::ToolRecords>)
        -> Result<(CapturedSettings, Option<risunest_providers::common::reformat::MessageFormat>), PreparationError> {
        let settings = CapturedSettings::for_target(snapshot, target, records)?;
        let format = if matches!(settings, CapturedSettings::Ollama(_)) {
            let budget = risunest_ir::Budget::new(super::prepare::PREPARATION_LIMITS, Arc::default())
                .map_err(super::inputs::budget_error)?;
            super::ollama_transport::message_format(snapshot, target.profile == Profile::OllamaCloud, &budget)?
        } else { None };
        Ok((settings, format))
    }

    fn ready(self, prepared: &mut super::prepare::PreparedOllamaTurn, snapshot: &PreparationSnapshot, host: &OwnerHost, renamed: Option<&str>)
        -> (ReadyConfig, owner::Fallbacks) {
        let first = self.first.ready(prepared, snapshot, host, renamed, self.remaining.is_empty());
        let remaining = self.remaining.into_iter().map(|(settings, format)| {
            let config = settings.ready(prepared, snapshot, host, renamed, false);
            owner::FallbackTarget { config, format }
        }).collect();
        let fallbacks = owner::Fallbacks::new(remaining, self.base_label, prepared, snapshot);
        (first, fallbacks)
    }
}

// A preview captures each later provider only if the preceding body was blank or its model rejected the tools.
pub(super) fn preview_config<'a>(prepared: &mut super::prepare::PreparedOllamaTurn, snapshot: &'a PreparationSnapshot,
    host: &OwnerHost, renamed: Option<&str>)
    -> Result<(ReadyConfig, std::vec::IntoIter<SendTarget<'a>>), PreparationError> {
    let mut targets = super::profile::send_targets(snapshot)?;
    let rejects_tools = !prepared.tools.entries.is_empty() && targets.iter().any(|target| target.multi_gen);
    if !rejects_tools && !super::inputs::fallback_when_blank(&snapshot.preset, &snapshot.root) { targets.truncate(1); }
    let mut targets = targets.into_iter();
    let first = CapturedSettings::for_target(snapshot, targets.next().expect("send target"), &mut None)?;
    let single = targets.len() == 0;
    let config = first.ready(prepared, snapshot, host, renamed, single);
    if single && matches!(config, ReadyConfig::Ollama(_)) && prepared.ollama_format.is_none() { prepared.buffered_messages = None; }
    Ok((config, targets))
}

pub(super) fn preview_fallback(prepared: &mut super::prepare::PreparedOllamaTurn, snapshot: &PreparationSnapshot,
    host: &OwnerHost, renamed: Option<&str>, target: SendTarget<'_>) -> Result<owner::FallbackTarget, PreparationError> {
    let (settings, format) = CapturedPlan::capture_fallback(snapshot, target, &mut None)?;
    Ok(owner::FallbackTarget { config: settings.ready(prepared, snapshot, host, renamed, false), format })
}

pub(super) struct CapturedOllama {
    pub(super) host: String,
    pub(super) cloud: Option<CloudRequest>,
    pub(super) model: String,
    streaming: bool,
    pub(super) think: Option<Think>,
    model_label: String,
    pub(super) additional: Option<risunest_ir::Value>,
}

impl CapturedOllama {
    fn ready(self, host: &OwnerHost) -> ReadyOllamaConfig {
        ReadyOllamaConfig::new(self.host, self.cloud, self.model, self.streaming, self.think, self.model_label, self.additional, host)
    }
}

pub(super) fn capture_ollama(settings: &Value, streaming: bool, profile: Profile) -> Result<CapturedOllama, PreparationError> { let _span = risunest_ir::span!("service.capture_ollama");
    let (host, cloud, model, label_field) = if profile == Profile::OllamaCloud {
        let cloud = CloudRequest::new(text(settings, "ollamaApiKey", "")?);
        (String::new(), Some(cloud), text(settings, "ollamaCloudModel", "")?, "ollamaCloudModelName")
    } else {
        (text(settings, "ollamaURL", "")?.to_owned(), None, text(settings, "ollamaModel", "")?, "ollamaModelName")
    };
    let think = match settings["ollamaThinkingMode"].as_str() {
        Some("off") => Some(Think::Boolean(false)),
        Some("on") => Some(Think::Boolean(true)),
        Some("low") => Some(Think::Level(ThinkLevel::Low)),
        Some("medium") => Some(Think::Level(ThinkLevel::Medium)),
        Some("high") => Some(Think::Level(ThinkLevel::High)),
        _ => None,
    };
    let model_label = match settings[label_field].as_str() { Some(name) if !name.is_empty() => name.to_owned(), _ => model.to_owned() };
    let additional = super::ollama_transport::additional(settings)?;
    Ok(CapturedOllama { host, cloud, model: model.to_owned(), streaming, think, model_label, additional })
}

#[cfg(test)]
pub(crate) fn reserve_ollama(store: &mut PersistentStore, intent: &OllamaIntent) -> Result<Ticket, GenerationError> {
    reserve_ollama_with_route(store, intent, None).map(|(ticket, ..)| ticket)
}

#[derive(Debug)]
pub(crate) struct ReservedInference {
    pub local_embedding: Option<LocalEmbedding>,
    pub local_summary: bool,
}

pub(super) fn reserve_ollama_with_route(store: &mut PersistentStore, intent: &OllamaIntent,
    parent_ticket: Option<&Ticket>) -> Result<(Ticket, bool, ReservedInference, bool, bool, bool, Vec<String>), GenerationError> { let _span = risunest_ir::span!("service.reserve_ollama_with_route");
    owner::reconcile(store)?;
    store.generation_reserve_ollama(intent, parent_ticket)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct HypaV3WindowSettings {
    pub max_context: f64,
    pub query_chat_count: f64,
    pub preserve_orphaned_memory: bool,
}

impl HypaV3WindowSettings {
    fn from_snapshot(snapshot: &PreparationSnapshot, db: &Value) -> Option<Self> {
        let max_context = db["maxContext"].as_f64().filter(|max| *max > 0.0)?;
        super::memory::hypa_v3_window_parameters(snapshot, db)
            .map(|(query_chat_count, preserve_orphaned_memory)| Self { max_context, query_chat_count, preserve_orphaned_memory })
    }
}

/// Whether a send with the settings of `snapshot` can read its history in pages.
pub(crate) fn pages_history(snapshot: &PreparationSnapshot) -> Result<bool, PreparationError> { let _span = risunest_ir::span!("service.pages_history");
    Ok(super::memory::pages(snapshot, &super::inputs::effective_settings(snapshot)?))
}

pub(crate) fn hypa_v3_window_settings(snapshot: &PreparationSnapshot) -> Result<Option<HypaV3WindowSettings>, PreparationError> {
    Ok(HypaV3WindowSettings::from_snapshot(snapshot, &super::inputs::effective_settings(snapshot)?))
}

pub(crate) fn hypa_v3_boundary_settings(snapshot: &PreparationSnapshot) -> Result<Option<HypaV3WindowSettings>, PreparationError> {
    use super::inputs::{array, effective_settings, truth};
    use super::profile::{local_stop_strings, send_targets};
    let Some(host) = snapshot.host.as_ref().filter(|host| host.summary_aware_total.is_some()) else { return Ok(None) };
    let chat = &snapshot.history.conversation;
    if !snapshot.mode.is_ordinary() || !chat["rerollRecovery"].is_null()
        || array(&chat["hypaV3Data"]["summaries"]).is_empty() { return Ok(None); }
    let db = effective_settings(snapshot)?;
    if truth(&db["googleClaudeTokenizing"]) || db["aiModel"] == "custom"
        && host.provider().and_then(|provider| provider.tokenizer.as_deref()) == Some("custom")
        || super::memory::experimental_hypa_v3(&db)
        || db["hypaModel"].as_str().is_some_and(super::memory::voyage_model)
        || !boundary_consumers_allowed(snapshot, &db, true) {
        return Ok(None);
    }
    // The request model can differ from the prompt model. Only Ooba and Mancer parse these strings with CBS.
    let Ok(targets) = send_targets(snapshot) else { return Ok(None) };
    if uses_schema_cbs(snapshot, &db, &targets) { return Ok(None); }
    if super::prepare::uses_local_stop_strings(&targets) {
        let Ok(budget) = risunest_ir::Budget::new(super::prepare::PREPARATION_LIMITS, Arc::new(AtomicBool::new(false))) else { return Ok(None) };
        let Ok(stops) = local_stop_strings(snapshot, &budget) else { return Ok(None) };
        if stops.iter().flatten().any(|stop| risunest_cbs_experimental::cbs::parser::has_cbs_syntax(&stop.units().collect::<Vec<_>>())) {
            return Ok(None);
        }
    }
    // Imported zero asks similarity search to include the entire prompt history.
    Ok(HypaV3WindowSettings::from_snapshot(snapshot, &db)
        .filter(|settings| settings.query_chat_count > 0.0 && settings.query_chat_count.fract() == 0.0))
}

// RequestSchema reads these unprotected fields from the bound preset, including for fallback models.
// Recheck the active transports on reopen. After preparation the owner uses the captured schema.
fn uses_schema_cbs(snapshot: &PreparationSnapshot, db: &Value, targets: &[SendTarget<'_>]) -> bool {
    use risunest_cbs_experimental::cbs::parser::has_cbs_syntax;
    let dynamic = |text: &str| has_cbs_syntax(&text.encode_utf16().collect::<Vec<_>>());
    let Some(sources) = SchemaSources::select(&snapshot.preset, dynamic) else { return false };
    sources.reach(snapshot, targets) || super::memory::hypa_v3_summary_needs_history(snapshot, db)
}

/// The stored schema texts a request can render, by what renders them.
struct SchemaSources { extract: bool, interface: bool }

impl SchemaSources {
    /// The sources whose text `matches`, or none when no request can render one.
    fn select(preset: &Value, matches: impl Fn(&str) -> bool) -> Option<Self> {
        use super::inputs::truth;
        use risunest_ir::{Budget, Text};
        if !truth(&preset["jsonSchemaEnabled"]) { return None; }
        let extract = preset["extractJson"].as_str().is_some_and(&matches);
        let schema = preset["jsonSchema"].as_str().filter(|text| matches(text));
        let interface = schema.is_some_and(|text| {
            let Ok(budget) = Budget::new(super::prepare::PREPARATION_LIMITS, Arc::default()) else { return true };
            let Ok(input) = Text::from_str(text, &budget) else { return true };
            risunest_prompt::templates::json_schema::is_interface(&input)
        });
        (extract || interface).then_some(Self { extract, interface })
    }

    fn reach(&self, snapshot: &PreparationSnapshot, targets: &[SendTarget<'_>]) -> bool {
        let mut records = None;
        targets.iter().any(|target| match target.profile.transport(&snapshot.root) {
            Profile::Gemini => self.extract || self.interface,
            Profile::OpenAiCompatible => self.extract || self.interface && !matches!(target.capture_provider(snapshot, &mut records),
                Ok(Some(CapturedProvider { provider: CompatibleProvider::OpenAiCompatible(config), .. })) if !config.sends_schema()),
            Profile::Anthropic => !target.streaming && !target.batch && self.extract,
            _ => false,
        })
    }
}

// A live response may see newly enabled scripts. Recheck only those consumers, independently
// of this send's own summary, variables and appended messages.
pub(crate) fn hypa_v3_boundary_response_allowed(snapshot: &PreparationSnapshot) -> Result<bool, PreparationError> {
    Ok(boundary_consumers_allowed(snapshot, &super::inputs::effective_settings(snapshot)?, false))
}

fn boundary_consumers_allowed(snapshot: &PreparationSnapshot, db: &Value, preparing: bool) -> bool {
    use super::inputs::{array, selected_persona, truth};
    use risunest_ir::{stage::StageError, Budget, Value as Ir};
    use risunest_records::modules::{ModuleSources, select_conversation_modules};

    let character = &snapshot.history.character;
    let chat = &snapshot.history.conversation;
    // IGP parses the current prompt again after the reply has been committed.
    if db["igpPrompt"].as_str().is_some_and(|prompt|
        risunest_cbs_experimental::cbs::parser::has_cbs_syntax(&prompt.encode_utf16().collect::<Vec<_>>())) {
        return false;
    }
    if snapshot.host.as_ref().and_then(|host| host.plugins.as_ref()).is_some_and(|plugins| {
        !plugins.settled || plugins.edit_output != 0 || plugins.chat_output != 0 || preparing && plugins.edit_process != 0
    }) || !array(&character["triggerscript"]).is_empty() || truth(&character["inlayViewScreen"])
        || preparing && (!array(&character["globalLore"]).is_empty() || !array(&chat["localLore"]).is_empty()
            || snapshot.has_additional_text()) {
        return false;
    }
    let uses_history = |mode: &str| mode == "editoutput" || preparing && mode == "editprocess";
    if array(&db["presetRegex"]).iter().chain(array(&character["customscript"]))
        .any(|script| script["type"].as_str().is_some_and(uses_history)) { return false; }
    if array(&db["modules"]).is_empty() && !selected_persona(db, chat).1.is_some_and(|persona| persona["embeddedModule"].is_object()) {
        return true;
    }
    let check = || -> Result<bool, StageError> {
        let budget = Budget::new(super::prepare::PREPARATION_LIMITS, Arc::new(AtomicBool::new(false)))?;
        let root = super::prepare::ir_value(db, 0, &budget)?;
        let character = super::prepare::ir_value(character, 0, &budget)?;
        let chat = super::prepare::ir_value(chat, 0, &budget)?;
        let sources = ModuleSources::for_conversation(&root, &character, &chat, &budget)?;
        for module in select_conversation_modules(&sources, &budget)? {
            let list = |key: &[u8]| module.get(key, &budget).map(|value| value.map_or(&[][..], Ir::stored_list));
            if !list(b"trigger")?.is_empty() || preparing && !list(b"lorebook")?.is_empty() { return Ok(false); }
            for script in list(b"regex")? {
                if let Some(Ir::Text(mode)) = script.get(b"type", &budget)? {
                    if mode.equals_ascii(b"editoutput") || preparing && mode.equals_ascii(b"editprocess") { return Ok(false); }
                }
            }
        }
        Ok(true)
    };
    check().unwrap_or(false)
}

// The page proves the selected parser sources at reservation. The ordinary target fence
// covers message rows and existence, so bind the proof to those sources across the reopen.
pub(crate) fn hypa_v3_boundary_sources(snapshot: &PreparationSnapshot) -> Result<String, PreparationError> {
    let db = super::inputs::effective_settings(snapshot)?;
    let chat = &snapshot.history.conversation;
    let (_, bound) = super::inputs::selected_persona(&db, chat);
    let settings = ["mainPrompt", "additionalPrompt", "globalNote", "jailbreak", "promptTemplate", "messageNameTemplate",
        "promptSettings", "personaPrompt", "globalChatVariables", "authorNotePresets", "promptPreprocess", "descriptionPrefix",
        "bias", "igpPrompt", "aiModel", "hypaV3PresetId", "hypaV3Presets", "hypaV3Settings", "supaMemoryPrompt"]
        .map(|name| &db[name]);
    let character = ["systemPrompt", "desc", "personality", "scenario", "replaceGlobalNote", "exampleMessage",
        "postHistoryInstructions", "firstMessage", "alternateGreetings", "depth_prompt", "bias"].map(|name| &snapshot.history.character[name]);
    let provider = super::cbs::PluginProvider::current_name(&snapshot.preset);
    let sources = (settings, provider, character, chat, bound.map(|persona| &persona["personaPrompt"]));
    let bytes = serde_json::to_vec(&sources).map_err(|_| PreparationError::Invalid("history-window-hypa".into()))?;
    Ok(risunest_sync_wire::hash(&bytes))
}

pub(crate) fn plan_hypa_v3_boundary(
    snapshot: &PreparationSnapshot, memos: HistoryWindowMemos, settings: HypaV3WindowSettings,
) -> Result<Option<(usize, PreparedHypaV3Window)>, PreparationError> {
    let budget = risunest_ir::Budget::new(super::prepare::PREPARATION_LIMITS, Arc::new(AtomicBool::new(false)))
        .map_err(|_| PreparationError::Invalid("history-window-budget".into()))?;
    let Ok(data) = super::prepare::ir_value(&snapshot.history.conversation["hypaV3Data"], 0, &budget) else { return Ok(None) };
    let Ok(Some((start, memo))) = memos.summary_boundary(&data, settings.preserve_orphaned_memory, settings.query_chat_count, &budget)
        else { return Ok(None) };
    let boundary_memo = Some(memo.to_owned());
    Ok(Some((start, PreparedHypaV3Window { boundary_memo, greeting: true, effective_memos: memos.into_effective_memos() })))
}

pub(crate) fn history_window_selector(
    snapshot: &PreparationSnapshot, total: usize, multiplier: f64,
) -> Result<Option<(risunest_records::history_window::Selector, crate::native_tokenizer::GenerationCounter, Option<HypaV3WindowSettings>)>, PreparationError> {
    use risunest_records::history_window::{admit_history_window, token_budget, HistoryMode, Selector, WindowAdmission};
    use risunest_tokenizer::tiktoken::Encoding;
    let db = super::inputs::effective_settings(snapshot)?;
    let truth = super::inputs::truth;
    let max_context = db["maxContext"].as_f64().unwrap_or_default();
    let hypa_v3 = match admit_history_window(&WindowAdmission {
        requested: true, enabled: true, max_context, supa_memory: truth(&snapshot.history.character["supaMemory"]),
        supa_model_none: db["supaModelType"] == "none", hanurai_enable: truth(&db["hanuraiEnable"]),
        hypav2: truth(&db["hypav2"]), hypa_v3: truth(&db["hypaV3"]),
    }) {
        HistoryMode::Complete => return Ok(None),
        HistoryMode::HypaV3 => match HypaV3WindowSettings::from_snapshot(snapshot, &db) {
            Some(settings) => Some(settings),
            // Without its preset the run ends with an error.
            None => return Ok(None),
        },
        HistoryMode::Window => None,
    };
    let budget = risunest_ir::Budget::new(super::prepare::PREPARATION_LIMITS, Arc::new(AtomicBool::new(false)))
        .map_err(|_| PreparationError::Invalid("history-window-budget".into()))?;
    // Like hasObservableHistoryTokenizer, count older rows locally even when the callback is absent. The store is locked
    // here, so a tokenizer that runs in the page does not count them either.
    let plugin_tokenizer = db["aiModel"] == "custom" && snapshot.host.as_ref().and_then(|host| host.provider())
        .and_then(|provider| provider.tokenizer.as_deref()) == Some("custom");
    let page_tokenizer = super::inputs::base_model(&snapshot.preset).starts_with("hf:::");
    let counter = if truth(&db["googleClaudeTokenizing"]) || plugin_tokenizer || page_tokenizer {
        crate::native_tokenizer::GenerationCounter::Tiktoken(Encoding::O200kBase)
    } else {
        super::profile::snapshot_counter(snapshot, &budget)?
    };
    let minimum_messages = hypa_v3.map_or(1.0, |settings| settings.query_chat_count.max(1.0));
    Ok(Some((Selector::new(total, token_budget(max_context, multiplier), minimum_messages), counter, hypa_v3)))
}

pub(crate) fn plan_hypa_v3_window(
    snapshot: &PreparationSnapshot, memos: HistoryWindowMemos, preserve_orphaned_memory: bool,
) -> Result<HistoryWindowPlan, PreparationError> {
    let budget = risunest_ir::Budget::new(super::prepare::PREPARATION_LIMITS, Arc::new(AtomicBool::new(false)))
        .map_err(|_| PreparationError::Invalid("history-window-budget".into()))?;
    let stored = snapshot.history.conversation.get("hypaV3Data")
        .map(|data| super::prepare::ir_value(data, 0, &budget)).transpose()
        .map_err(|_| PreparationError::Invalid("history-window-hypa".into()))?;
    memos.plan(stored.as_ref(), preserve_orphaned_memory, &budget)
        .map_err(|_| PreparationError::Invalid("history-window-hypa".into()))
}

pub(crate) fn history_window_row(
    row: &Value, selector: &mut risunest_records::history_window::Selector, counter: &crate::native_tokenizer::GenerationCounter,
) -> Result<(), PreparationError> {
    use crate::native_tokenizer::GenerationCountError;
    use risunest_ir::{stage::StageError, Text};
    let budget = risunest_ir::Budget::new(super::prepare::PREPARATION_LIMITS, Arc::new(AtomicBool::new(false)))
        .map_err(|_| PreparationError::Invalid("history-window-budget".into()))?;
    let row = super::prepare::ir_value(row, 0, &budget).map_err(|_| PreparationError::Invalid("history-window-row".into()))?;
    let (disabled, text) = risunest_records::history_window::walk_row(&row, &budget)
        .map_err(|_| PreparationError::Invalid("history-window-row".into()))?;
    selector.push(disabled, || {
        let empty;
        let text = if let Some(text) = text { text } else {
            empty = Text::from_str("", &budget).map_err(|_| PreparationError::Invalid("history-window-budget".into()))?;
            &empty
        };
        counter.evaluate(text, &budget).map(u64::from).map_err(|error| match error {
            GenerationCountError::Tokenizer(code) => PreparationError::Tokenizer(code),
            GenerationCountError::Stage(StageError::Unsupported(name)) => PreparationError::Unsupported(name.into_owned()),
            GenerationCountError::Stage(_) => PreparationError::Invalid("history-window-tokenizer".into()),
        })
    })?;
    Ok(())
}

pub(crate) fn precheck_provider(root: &Value, preset: &Value, mode: SendMode, host: Option<&super::cbs::HostCapture>) -> Result<(), GenerationError> { let _span = risunest_ir::span!("service.precheck_provider");
    // Check delivery at admission, after reading the character's `escapeOutput`.
    for target in super::profile::targets_for(preset, root, host, mode, false)? {
        if target.profile.is_ollama() { capture_ollama(root, target.streaming, target.profile)?; }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn cancel_generation(store: &mut PersistentStore, ticket: &Ticket) -> StoreResult<Status> {
    cancel_generation_for(store, ticket, CancelReason::User)
}

// The live owner hears the signal first; without one, the recorded decision settles through recovery.
pub(crate) fn cancel_generation_for(store: &mut PersistentStore, ticket: &Ticket, reason: CancelReason) -> StoreResult<Status> {
    let scope = owner::scope(store)?;
    let (presence, closing) = owner::signal_with_output(&scope, ticket, reason);
    finish_cancel(store, &scope, ticket, reason, presence, closing)
}

pub(super) fn cancel_before_reply(store: &mut PersistentStore, ticket: &Ticket) -> StoreResult<Option<Status>> {
    let scope = owner::scope(store)?;
    let Some((presence, closing)) = owner::signal_before_reply(&scope, ticket) else { return Ok(None) };
    finish_cancel(store, &scope, ticket, CancelReason::User, presence, closing).map(Some)
}

/// Cancels a send whose request has not left. The decision comes first, because the signal would stop a request that has.
pub(super) fn cancel_before_dispatch(store: &mut PersistentStore, ticket: &Ticket, reason: CancelReason) -> StoreResult<Option<Status>> {
    if !store.generation_cancel_unsent(ticket, reason)? { return Ok(None); }
    cancel_generation_for(store, ticket, reason).map(Some)
}

fn finish_cancel(store: &mut PersistentStore, scope: &str, ticket: &Ticket, reason: CancelReason,
    presence: owner::Presence, closing: Option<(Owner, StreamClosing)>) -> StoreResult<Status> {
    let status = store.generation_cancel_with_output(ticket, reason, closing.as_ref())?;
    if reason == CancelReason::User && presence == owner::Presence::Live {
        owner::signal_preparing_user_stop(scope, ticket);
    }
    match presence {
        owner::Presence::Live => Ok(status),
        owner::Presence::Abandoned => owner::resolve_owner(store, ticket),
        owner::Presence::Absent if !status.phase.terminal() && store.generation_execution(ticket)?.is_some() => store.generation_recover(ticket),
        owner::Presence::Absent => Ok(status),
    }
}

pub(crate) fn resolve_owner(store: &mut PersistentStore, ticket: &Ticket) -> StoreResult<Status> {
    owner::resolve_owner(store, ticket)
}

pub(crate) fn active_generations(store: &PersistentStore) -> StoreResult<Vec<ActiveGeneration>> {
    store.generation_active()
}

// Read-only evidence for status reporting; it never settles or resolves anything.
pub(crate) fn owner_status(store: &PersistentStore, ticket: &Ticket) -> StoreResult<OwnerStatus> { let _span = risunest_ir::span!("service.owner_status");
    let status = store.generation_status(ticket)?;
    let Some(execution) = store.generation_execution(ticket)? else {
        let preparing = store.generation_preparing(ticket)?;
        let output = if preparing.is_some() && status.pending_commit { OutputState::Unavailable } else { OutputState::None };
        return Ok(OwnerStatus { status, owned: preparing.is_some(), dispatch: DispatchState::None, output,
            cancel_decision: preparing.and_then(|preparing| preparing.cancel), failure: None });
    };
    let dispatch = match (&execution.dispatch_id, &status.phase) {
        (None, _) => DispatchState::None,
        (Some(_), Phase::Interrupted) => DispatchState::Uncertain,
        (Some(_), _) => DispatchState::Issued,
    };
    let output = match &execution.output_receipt {
        Some(receipt) if !status.pending_commit && receipt.empty_choices() => OutputState::EmptyChoices,
        Some(receipt) if !status.pending_commit => OutputState::Committed(receipt.clone()),
        _ if status.checkpoint.0 == 0 && !status.pending_commit => OutputState::None,
        _ => OutputState::Unavailable,
    };
    let failure = match execution.terminal { Some(TerminalDecision::Failed { failure }) => Some(failure), _ => None };
    Ok(OwnerStatus { status, owned: true, dispatch, output, cancel_decision: execution.cancel, failure })
}

pub(crate) fn capture_normalization_witness(store: &PersistentStore, ticket: &Ticket, original: &GenerationLease, indices: &[usize]) -> StoreResult<NormalizationWitness> {
    store.generation_capture_normalization_witness(ticket, original, indices)
}

pub(crate) fn resolve_normalization(store: &mut PersistentStore, ticket: &Ticket) -> StoreResult<NormalizationResolution> {
    store.generation_resolve_normalization(ticket)
}

pub(crate) fn project_normalization(store: &PersistentStore, ticket: &Ticket, witness: &NormalizationWitness, original: &GenerationLease, current: &GenerationLease) -> StoreResult<NormalizationProjectionResult> {
    store.generation_project_normalization(ticket, witness, original, current)
}

#[cfg(test)]
fn failed<T>(store: &mut PersistentStore, owner: &Owner, error: PreparationError) -> StoreResult<Outcome<T>> {
    let status = store.generation_fail_preparation(owner, error.recorded())?;
    Ok(if status.phase == Phase::Failed { Outcome::Failed { error, status } } else { Outcome::Existing(status) })
}

#[cfg(test)]
fn failed_with_variables<T>(store: &mut PersistentStore, owner: &Owner, error: PreparationError, variables: &PreparedVariablePlan) -> StoreResult<Outcome<T>> {
    let status = store.generation_fail_preparation_with_variables(owner, error.recorded(), variables)?;
    Ok(if status.phase == Phase::Failed { Outcome::Failed { error, status } } else { Outcome::Existing(status) })
}

// The start trigger stopped the send: its writes are stored as a failed preparation stores them, and the send ends
// Cancelled with no request and no error.
#[cfg(test)]
fn stopped_with_variables<T>(store: &mut PersistentStore, owner: &Owner, variables: &PreparedVariablePlan) -> StoreResult<Outcome<T>> {
    Ok(Outcome::Existing(store.generation_stop_preparation_with_variables(owner, variables)?))
}

// This gate owns preparation execution, while the independent store gate admits cancellable segments.
#[cfg(test)]
fn preparation_gate(ticket: &Ticket) -> StoreResult<Arc<Mutex<()>>> {
    static GATES: OnceLock<Mutex<BTreeMap<String, Weak<Mutex<()>>>>> = OnceLock::new();
    let mut gates = GATES.get_or_init(|| Mutex::new(BTreeMap::new())).lock()
        .map_err(|_| StoreError::Validation { message: "native-generation:preparation-poisoned".into() })?;
    gates.retain(|_, gate| gate.strong_count() > 0);
    let key = format!("{}:{}", ticket.epoch, ticket.sequence.0);
    if let Some(gate) = gates.get(&key).and_then(Weak::upgrade) { return Ok(gate); }
    let gate = Arc::new(Mutex::new(()));
    gates.insert(key, Arc::downgrade(&gate));
    Ok(gate)
}

// The request body the owner sends for `prepared`, configured from `snapshot` as `prepare_ready_ollama` configures it.
#[cfg(test)]
pub(crate) fn wire_body(snapshot: &PreparationSnapshot, prepared: &PreparedOllamaTurn) -> Vec<u8> {
    let Ok(CapturedSettings::Ollama(captured)) = CapturedSettings::capture(snapshot) else { panic!("settings") };
    let config = captured.ready(&OwnerHost::new("synthetic").unwrap());
    let limits = owner::OwnerLimits::production();
    super::ollama_transport::request_bytes(prepared, &config.captured(), limits.transport, limits.compat)
}

// Runs the request triggers a prepared send waits for, as the owner does before the request.
#[cfg(test)]
pub(crate) fn run_request_triggers(snapshot: PreparationSnapshot, prepared: &mut PreparedOllamaTurn) -> PreparationSnapshot {
    let Some(mut messages) = prepared.before_request.take() else { return snapshot };
    let context = super::ollama_transport::TransportContext::new(super::prepare::PREPARATION_LIMITS, super::ollama_decode::Cancellation::new()).unwrap();
    let mut previous = None;
    let edited = futures::executor::block_on(async {
        let edit = owner::begin_request_edit(&mut messages, &mut previous, None, &context, true, "model", false).await.ok()?;
        let rules = super::request_triggers::Rules::capture(&snapshot, Default::default(), &context.budget).ok()?;
        edit.finish(rules, false).await.ok()
    });
    let Some((messages, _)) = edited else { panic!("the request triggers failed") };
    super::ollama_transport::format_messages(prepared, Some(messages), &context.budget).unwrap();
    snapshot
}

// Runs preparation under its gate; `ready` publishes the result while the gate is still held. Its send-effect and
// history-ID commits wait briefly for device admission a renderer command holds instead of failing the prepare.
#[cfg(test)]
fn with_preparation<T>(store: &mut PersistentStore, ticket: &Ticket,
    ready: impl FnOnce(&mut PersistentStore, Owner, PreparedOllamaTurn, PreparationSnapshot, PreparedVariablePlan) -> StoreResult<Outcome<T>>) -> StoreResult<Outcome<T>> {
    store.waiting_for_admission(|store| prepare_under_gate(store, ticket, ready))
}

#[cfg(test)]
fn prepare_under_gate<T>(store: &mut PersistentStore, ticket: &Ticket,
    ready: impl FnOnce(&mut PersistentStore, Owner, PreparedOllamaTurn, PreparationSnapshot, PreparedVariablePlan) -> StoreResult<Outcome<T>>) -> StoreResult<Outcome<T>> {
    let gate = preparation_gate(ticket)?;
    let _execution = match gate.try_lock() {
        Ok(execution) => execution,
        Err(TryLockError::WouldBlock) => return Ok(Outcome::Existing(owner::resolve_owner(store, ticket)?)),
        Err(TryLockError::Poisoned(_)) => return Err(StoreError::Validation { message: "native-generation:preparation-poisoned".into() }),
    };
    let owner = match store.generation_resume_preparation(ticket)? {
        Start::Started { owner, .. } => owner,
        Start::Existing(status) => return Ok(Outcome::Existing(status)),
    };
    let status = match store.generation_ensure_history_ids(&owner) {
        Ok(status) => status,
        Err(GenerationError::Preparation(error)) => return failed(store, &owner, error),
        Err(GenerationError::Store(error)) => return Err(error),
    };
    if status.phase != Phase::Running { return Ok(Outcome::Existing(status)); }
    let Some(snapshot) = store.generation_owned_preparation_snapshot(&owner)? else {
        return Ok(Outcome::Existing(store.generation_status(ticket)?));
    };
    // Token work holds no segment gate. Cancellation can settle independently.
    #[cfg(test)]
    BEFORE_PREPARATION.with(|hook| hook.borrow_mut().take()).map(|hook| hook());
    let attempt = prepare_ollama_owned(&snapshot);
    let prepared = match attempt.result {
        Ok(PreparedSend::Turn(prepared)) => prepared,
        Ok(PreparedSend::Stopped) => return stopped_with_variables(store, &owner, &attempt.variables),
        Err(error) => return failed_with_variables(store, &owner, error, &attempt.variables),
    };
    ready(store, owner, prepared, snapshot, attempt.variables)
}


struct PreparingSession {
    owner: Owner,
    lifecycle: Lifecycle,
    operation: super::memory_http::Operation,
}

struct PreparationAbandonment {
    deny: super::ollama_decode::Cancellation,
    work: super::ollama_decode::Cancellation,
    armed: bool,
}
impl Drop for PreparationAbandonment {
    fn drop(&mut self) {
        if self.armed {
            self.deny.cancel_as(super::ollama_decode::CancelOrigin::Owner);
            self.work.cancel_as(super::ollama_decode::CancelOrigin::Owner);
        }
    }
}

enum PreparingBegin { Started(PreparingSession), Existing(Status), Held }
enum CapturedPreparation { Snapshot { session: PreparingSession, snapshot: PreparationSnapshot }, Finished(ReadyPreparation) }
enum CompletedPreparation {
    Promote { session: PreparingSession, payload: PreparationPayload, captured: CapturedPlan },
    Finished(ReadyPreparation),
}

// Payload data always precedes the admitted wrapper and its operation in destruction order.
struct PreparationPayload {
    value: super::preparation_owner::CompletionValue,
    retention: super::preparation_owner::PreparationRetention,
}

pub(super) fn owner_error(error: &super::preparation_owner::OwnerError) -> PreparationError {
    use super::preparation_owner::OwnerError;
    use risunest_ir::stage::StageError;
    use risunest_providers::embeddings::Failure;
    match error {
        OwnerError::Http(Failure::Unsupported(name)) => PreparationError::Unsupported((*name).into()),
        OwnerError::Http(Failure::Invalid(name)) => PreparationError::Invalid((*name).into()),
        OwnerError::Http(Failure::Limit(name)) => PreparationError::Invalid(format!("limit:{name}")),
        OwnerError::Http(Failure::Cancelled) | OwnerError::Stage(StageError::Cancelled) => PreparationError::Invalid("cancelled".into()),
        OwnerError::Stage(StageError::Unsupported(name)) => PreparationError::Unsupported(name.to_string()),
        OwnerError::Stage(StageError::Invalid(name) | StageError::History(name)) => PreparationError::Invalid(name.to_string()),
        OwnerError::Stage(StageError::Limit(name)) => PreparationError::Invalid(format!("limit:{name}")),
        OwnerError::Join => PreparationError::Invalid("preparation-worker-join".into()),
        _ => PreparationError::Invalid("preparation-owner".into()),
    }
}

fn retained_attempt(value: &super::preparation_owner::CompletionValue) -> Option<(&PreparationSnapshot, &super::prepare::PreparationAttempt)> {
    use super::preparation_owner::{CompletionValue, FailureState, TaskValue};
    match value {
        CompletionValue::Prepared { snapshot, attempt }
        | CompletionValue::Failed { state: FailureState::Prepared { snapshot, attempt }, .. } => Some((snapshot, attempt)),
        CompletionValue::Failed { state: FailureState::Task(output), .. } => match &output.value {
            TaskValue::Finalized { snapshot, attempt } => Some((snapshot, attempt)),
            _ => None,
        },
        _ => None,
    }
}

fn retained_error(value: &super::preparation_owner::CompletionValue) -> PreparationError {
    use super::preparation_owner::{CompletionValue, FailureState, TaskValue, Work, HttpResume};
    use super::prepare::CoreYield;
    if let Some((_, attempt)) = retained_attempt(value) {
        if let Err(error) = &attempt.result { return error.clone(); }
    }
    if let CompletionValue::Raw(raw) = value {
        return raw.diagnostic().unwrap_or_else(|| PreparationError::Invalid("preparation-finalization-context".into()));
    }
    let CompletionValue::Failed { error, state } = value else { return PreparationError::Invalid("preparation-terminal".into()) };
    let raw = match state {
        FailureState::Raw(raw) | FailureState::Progress(CoreYield::Done(raw)) | FailureState::Work(Work::Finalize { raw, .. }) => Some(raw),
        FailureState::Task(output) => match &output.value {
            TaskValue::Built { start: Err(error), .. } => return error.clone(),
            TaskValue::Built { start: Ok(start), .. } => match &start.progress { CoreYield::Done(raw) => Some(raw), _ => None },
            TaskValue::Core(CoreYield::Done(raw)) | TaskValue::Http { result: HttpResume::Resumed { progress: CoreYield::Done(raw), .. }, .. }
                | TaskValue::Rejected { work: Work::Finalize { raw, .. }, .. } => Some(raw),
            _ => None,
        },
        _ => None,
    };
    raw.and_then(super::prepare::RawMachineCompletion::diagnostic).unwrap_or_else(|| owner_error(error))
}

pub(super) fn completion_diagnostic(value: &super::preparation_owner::CompletionValue) -> Option<PreparationError> {
    use super::preparation_owner::CompletionValue;
    match value {
        CompletionValue::Prepared { attempt, .. } => attempt.result.as_ref().err().cloned(),
        CompletionValue::Raw(_) | CompletionValue::Failed { .. } => Some(retained_error(value)),
    }
}

fn initialization_failure(value: &super::preparation_owner::CompletionValue) -> bool {
    use super::preparation_owner::{CompletionValue, FailureState, TaskValue, Work, OwnerError};
    use risunest_providers::embeddings::Failure;
    match value {
        CompletionValue::Failed { error: OwnerError::Http(Failure::Limit(_) | Failure::Invalid(_) | Failure::Unsupported(_)), state: FailureState::Work(Work::Build(..)) } => true,
        CompletionValue::Failed { state: FailureState::Task(output), .. } => matches!(&output.value,
            TaskValue::Built { start: Err(_), .. }
                | TaskValue::Rejected { work: Work::Build(..), error: Failure::Limit(_) | Failure::Invalid(_) | Failure::Unsupported(_) }),
        _ => false,
    }
}

fn joined_preparing_control(store: &mut PersistentStore, session: &PreparingSession)
    -> StoreResult<Option<crate::persistent_store::generation::PreparingOwnership>> {
    // Only callbacks with no outstanding machine/IO enter here. Generic abandonment never records a joined decision.
    session.lifecycle.retain_joined_preparing_hard();
    let result = session.lifecycle.flush_preparing(store);
    if result.is_err() { session.lifecycle.retain_joined_preparing_hard(); }
    result
}

// Summaries the run paid for are stored even where the settlement discards its other effects.
fn keep_paid_memory(store: &mut PersistentStore, session: &PreparingSession, ending: bool) -> StoreResult<()> {
    super::paid_memory::store_paid(store, &session.owner, session.lifecycle.id(), session.operation.paid_memory(), ending)
}

fn settle_preparing_hard(store: &mut PersistentStore, session: PreparingSession) -> StoreResult<Status> {
    let result = keep_paid_memory(store, &session, true)
        .and_then(|()| store.generation_settle_preparing_hard(&session.owner, session.lifecycle.id()));
    match &result {
        Ok(status) if status.phase.terminal() && !status.pending_commit => session.lifecycle.release(),
        _ => session.lifecycle.defer_preparing_hard(),
    }
    result
}

fn settle_preparing_lost(store: &mut PersistentStore, session: PreparingSession) -> StoreResult<Status> {
    keep_paid_memory(store, &session, true)?;
    let status = store.generation_settle_preparing_lost(&session.owner, session.lifecycle.id())?;
    if status.phase.terminal() && !status.pending_commit { session.lifecycle.release(); }
    Ok(status)
}

fn admission_rejected(error: &StoreError) -> bool {
    matches!(error, StoreError::Validation { message } if message == "native-generation:preparing-cancel-pending")
}

fn rejected_preparing_admission(store: &mut PersistentStore, session: PreparingSession) -> StoreResult<ReadyPreparation> {
    let preparing = joined_preparing_control(store, &session)?;
    let status = if preparing.is_some_and(|preparing| preparing.hard_cancel) {
        settle_preparing_hard(store, session)?
    } else { settle_preparing_lost(store, session)? };
    Ok(ReadyPreparation::Existing(status))
}

fn finish_initial_failure(store: &mut PersistentStore, session: PreparingSession, error: PreparationError, diagnostic: &mut PreparationDiagnostic) -> StoreResult<ReadyPreparation> {
    diagnostic.record(&error);
    let preparing = joined_preparing_control(store, &session)?;
    if preparing.is_some_and(|preparing| preparing.hard_cancel) {
        let status = settle_preparing_hard(store, session)?;
        return Ok(ReadyPreparation::Existing(status));
    }
    let guard = session.lifecycle.preparing_guard();
    let status = match store.generation_complete_preparing_guarded(&session.owner, session.lifecycle.id(),
        crate::persistent_store::generation::PreparingOutcome::Failed(&error.recorded()), &PreparedVariablePlan::default(), &guard) {
        Ok(status) => status,
        Err(error) if admission_rejected(&error) => return rejected_preparing_admission(store, session),
        Err(error) => return Err(error),
    };
    if status.phase.terminal() && !status.pending_commit { session.lifecycle.release(); }
    Ok(ReadyPreparation::Failed { error: status.preparation_error.clone().unwrap_or(error), status })
}

fn finish_completion(store: &mut PersistentStore, session: PreparingSession, payload: PreparationPayload, diagnostic: &mut PreparationDiagnostic) -> StoreResult<CompletedPreparation> { let _span = risunest_ir::span!("service.finish_completion");
    use crate::persistent_store::generation::PreparingOutcome;
    use super::preparation_owner::CompletionValue;
    // External requests are durable before any new prefix. Internal driver cleanup is not such a request.
    if joined_preparing_control(store, &session)?.is_some_and(|preparing| preparing.hard_cancel) {
        let status = settle_preparing_hard(store, session)?;
        return Ok(CompletedPreparation::Finished(ReadyPreparation::Existing(status)));
    }
    let Some((snapshot, attempt)) = retained_attempt(&payload.value) else {
        let error = retained_error(&payload.value);
        if initialization_failure(&payload.value) { return finish_initial_failure(store, session, error, diagnostic).map(CompletedPreparation::Finished); }
        // A raw or suspended carrier has no admitted conversion left. Retain it through exact recovery.
        let status = settle_preparing_lost(store, session)?;
        return Ok(CompletedPreparation::Finished(ReadyPreparation::Failed { error: status.preparation_error.clone().unwrap_or(error), status }));
    };
    let outer_failed = matches!(&payload.value, CompletionValue::Failed { .. });
    let captured = if !outer_failed && matches!(&attempt.result, Ok(PreparedSend::Turn(_))) {
        Some(CapturedPlan::capture(snapshot))
    } else { None };
    let stoppable_memory_failure = matches!(&attempt.result, Err(PreparationError::Memory(_)))
        && (attempt.stoppable_embedding_failure || super::memory::hypa_v2_active(snapshot) || super::memory::hypa_v3_active(snapshot, &snapshot.root))
        // Page calls or media reads that Stop ended settle as that Stop.
        || matches!(&attempt.result, Err(PreparationError::Invalid(name)) if name == "inlay-stopped")
        || matches!(&attempt.result, Err(PreparationError::Plugin { cause, .. }) if cause == super::preparation_owner::PLUGIN_STOPPED);
    let error = match (&attempt.result, outer_failed, &captured) {
        (Err(error), _, _) => Some(error.clone()),
        (Ok(PreparedSend::Stopped), _, _) => None,
        (_, true, _) => Some(retained_error(&payload.value)),
        (_, _, Some(Err(error))) => Some(error.clone()),
        _ => None,
    };
    if let Some(error) = &error { diagnostic.record(error); }
    let recorded = error.as_ref().map(PreparationError::recorded);
    let outcome = match &recorded {
        Some(error) if stoppable_memory_failure => PreparingOutcome::StoppableMemoryFailure(error),
        Some(error) => PreparingOutcome::Failed(error),
        None if matches!(&attempt.result, Ok(PreparedSend::Stopped)) => PreparingOutcome::Stopped,
        None => PreparingOutcome::Ready,
    };
    keep_paid_memory(store, &session, false)?;
    let guard = session.lifecycle.preparing_guard();
    let status = match store.generation_complete_preparing_guarded(&session.owner, session.lifecycle.id(), outcome, &attempt.variables, &guard) {
        Ok(status) => status,
        Err(error) if admission_rejected(&error) => return rejected_preparing_admission(store, session).map(CompletedPreparation::Finished),
        Err(error) => return Err(error),
    };
    if let Some(error) = error.filter(|_| !stoppable_memory_failure || status.phase == Phase::Failed) {
        if status.phase.terminal() && !status.pending_commit { session.lifecycle.release(); }
        let error = match (&status.preparation_error, &error) {
            (Some(stored), PreparationError::Trigger { .. }) if *stored == error.recorded() => error,
            (Some(PreparationError::MemoryFailed), PreparationError::Memory(_))
                | (Some(PreparationError::PluginFailed(_)), PreparationError::Plugin { .. }) => error,
            (Some(PreparationError::Invalid(field)), PreparationError::Inlay(_)) if field == "inlay-read" => error,
            (Some(stored), _) => stored.clone(),
            _ => error,
        };
        return Ok(CompletedPreparation::Finished(ReadyPreparation::Failed { error, status }));
    }
    if status.phase.terminal() || status.pending_commit {
        if status.phase.terminal() && !status.pending_commit { session.lifecycle.release(); }
        return Ok(CompletedPreparation::Finished(ReadyPreparation::Existing(status)));
    }
    let Some(Ok(captured)) = captured else { unreachable!("only a real configured turn can be promoted") };
    session.operation.paid_memory().clear();
    Ok(CompletedPreparation::Promote { session, payload, captured })
}

fn promote_completion(store: &mut PersistentStore, session: PreparingSession, payload: PreparationPayload, captured: CapturedPlan, host: &OwnerHost) -> StoreResult<ReadyPreparation> { let _span = risunest_ir::span!("service.promote_completion");
    // Recheck pending external hard requests after the prefix segment and before same-ID promotion.
    let preparing = joined_preparing_control(store, &session)?;
    if preparing.is_some_and(|preparing| preparing.hard_cancel) {
        let status = settle_preparing_hard(store, session)?;
        return Ok(ReadyPreparation::Existing(status));
    }
    let guard = session.lifecycle.preparing_guard();
    let status = match store.generation_promote_preparing_guarded(&session.owner, session.lifecycle.id(), &guard) {
        Ok(status) => status,
        Err(error) if admission_rejected(&error) => return rejected_preparing_admission(store, session),
        Err(error) => return Err(error),
    };
    #[cfg(test)]
    if promotion_fails(&session.owner.ticket) { return Err(StoreError::Validation { message: "native-generation:synthetic-promotion-failure".into() }); }
    if status.phase != Phase::Running || !status.preparation_ready || !session.lifecycle.observe_execution(store)? {
        if status.phase.terminal() && !status.pending_commit { session.lifecycle.release(); }
        return Ok(ReadyPreparation::Existing(status));
    }
    #[cfg(test)]
    super::owner_tests::ready_handoff_observed();
    joined_preparing_control(store, &session)?;
    if let Some(reason) = store.generation_execution(&session.owner.ticket)?.and_then(|execution| execution.cancel) {
        let decision = TerminalDecision::Cancelled { reason };
        return match store.generation_settle_owned(&session.owner, decision.clone()) {
            Ok(status) => { session.lifecycle.release(); Ok(ReadyPreparation::Existing(status)) }
            Err(error) => { session.lifecycle.defer_decision(decision); Err(error) }
        };
    }
    let PreparationPayload { value, retention } = payload;
    let super::preparation_owner::CompletionValue::Prepared { snapshot, attempt } = value else { unreachable!("failed carriers never promote") };
    let Ok(PreparedSend::Turn(mut prepared)) = attempt.result else { unreachable!("only an actual turn promotes") };
    let config = captured.ready(&mut prepared, &snapshot, host, attempt.variables.character_name_write());
    let mut ready = ReadyOllama::new(session.owner, session.lifecycle, prepared, config, status, snapshot, attempt.variables);
    ready.set_output_notice(host);
    ready.retain_preparation(retention);
    Ok(ReadyPreparation::Ready(ready))
}

// The command supervisor's entry. `detached` is set by an execute caller that left before its lifecycle signal could
// reach a registered lifecycle; begin then starts nothing.
pub(crate) async fn prepare_ready_ollama_async(ticket: Ticket, host: OwnerHost, access: Arc<dyn owner::OwnerStore>,
    detached: Arc<AtomicBool>, embedding: Option<Arc<super::host_port::HostPort>>, plugins: Option<Arc<super::host_port::HostPort>>) -> PreparationServiceResult<ReadyPreparation> {
    prepare_ready_ollama_async_limited(ticket, host, access, detached, owner::RegistryLimits::PRODUCTION, embedding, plugins).await
}

pub(super) async fn prepare_ready_ollama_async_limited(ticket: Ticket, host: OwnerHost, access: Arc<dyn owner::OwnerStore>, detached: Arc<AtomicBool>, limits: owner::RegistryLimits, embedding: Option<Arc<super::host_port::HostPort>>, plugins: Option<Arc<super::host_port::HostPort>>) -> PreparationServiceResult<ReadyPreparation> { let _span = risunest_ir::wait_span!("service.prepare_ready_ollama_async_limited");
    let receive_wait = owner::RECEIVE_WAIT;
    #[cfg(test)]
    let receive_wait = host.receive_wait.unwrap_or(receive_wait);
    let started = std::time::Instant::now();
    let session = loop {
        let waits = started.elapsed() < receive_wait;
        match begin_preparing(&access, ticket.clone(), detached.clone(), limits, waits).await.map_err(StoreError::or_busy)? {
            PreparingBegin::Started(session) => break session,
            PreparingBegin::Existing(status) => return Ok(ReadyPreparation::Existing(status)),
            PreparingBegin::Held => tokio::time::sleep(owner::WRITER_PAUSE).await,
        }
    };
    let mut abandonment = PreparationAbandonment { deny: session.lifecycle.preparing_cancel(), work: session.operation.cancel().clone(), armed: true };
    let result = Box::pin(prepare_started_ollama(session, host, access, embedding, plugins, receive_wait)).await;
    if result.is_ok() { abandonment.armed = false; }
    result
}

// `waits` answers `Held` instead of beginning while another connection writes to the store of the journal.
async fn begin_preparing(access: &Arc<dyn owner::OwnerStore>, ticket: Ticket, detached: Arc<AtomicBool>, limits: owner::RegistryLimits, waits: bool)
    -> StoreResult<PreparingBegin> { let _span = risunest_ir::wait_span!("service.begin_preparing");
    owner::joined(owner::segment(access, move |store| {
        if waits && !detached.load(Ordering::SeqCst) && store.generation_device_held(owner::WRITER_LOOK)? { return Ok(PreparingBegin::Held); }
        owner::reconcile_limited(store, limits.pass, &mut owner::resolve_owner)?;
        if owner::registered(&owner::scope(store)?, &ticket) { return Ok(PreparingBegin::Existing(owner::resolve_owner(store, &ticket)?)); }
        if store.generation_status(&ticket)?.phase != Phase::Reserved { return Ok(PreparingBegin::Existing(owner::resolve_owner(store, &ticket)?)); }
        let slot = owner::admit(store, limits.capacity)?;
        let owner = Owner { ticket: ticket.clone(), session: super::operation::runtime_session_id().into(), token: uuid::Uuid::new_v4().to_string() };
        let live = Arc::new(());
        let operation = super::preparation_owner::admit(live.clone())
            .map_err(|_| StoreError::Validation { message: "native-generation:preparation-owner-admission".into() })?;
        let lifecycle = Lifecycle::register_preparing(slot, &owner, live, operation.cancel().clone())?;
        lifecycle.retain_paid_memory(operation.paid_memory().clone());
        // Read after registration: a caller that left earlier set the flag before signalling.
        if detached.load(Ordering::SeqCst) { lifecycle.release(); return Ok(PreparingBegin::Existing(store.generation_status(&ticket)?)); }
        match store.generation_begin_preparing(&owner, lifecycle.id())? {
            Start::Started { .. } => Ok(PreparingBegin::Started(PreparingSession { owner, lifecycle, operation })),
            Start::Existing(status) => { lifecycle.release(); Ok(PreparingBegin::Existing(status)) }
        }
    })).await
}

/// How long a start trigger tries to store its variables while other commits hold it up, beside the wait for a receive.
const START_STORE_LIMIT: std::time::Duration = std::time::Duration::from_secs(5);

fn start_store(access: &Arc<dyn owner::OwnerStore>, receive: &Arc<owner::ReceiveWait>, session: &PreparingSession,
    page: Option<owner::HypaProgressSink>) -> super::preparation_owner::StartStore {
    let (owner, stop) = (session.owner.clone(), session.lifecycle.preparing_cancel());
    let keep = {
        let (access, receive, owner) = (access.clone(), receive.clone(), owner.clone());
        move |variables: &[_], records: &[_]| {
            let started = std::time::Instant::now();
            loop {
                match receive.run(&*access, |store, _| store.generation_keep_waiting_writes(&owner, variables, records)) {
                    Ok(Some(kept)) => {
                        // The page can then show the button that ends the wait.
                        if let Some(page) = &page { page(Some(owner::HypaProgress::Stored(kept.after))); }
                        return Some(kept);
                    }
                    Err(error) if super::interaction::passes(&error) => {}
                    Ok(None) => {}
                    Err(_) => return None,
                }
                if stop.is_cancelled() || started.elapsed() >= START_STORE_LIMIT { return None; }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
    };
    let access = access.clone();
    let read = move |seen: i64, messages: Option<&_>, fences: &[_]| owner::run_segment(&*access, |store|
        store.generation_waited(&owner, seen, messages, fences));
    super::preparation_owner::StartStore { keep: Arc::new(keep), read: Arc::new(read) }
}

async fn prepare_started_ollama(session: PreparingSession, host: OwnerHost, access: Arc<dyn owner::OwnerStore>,
    embedding: Option<Arc<super::host_port::HostPort>>, plugins: Option<Arc<super::host_port::HostPort>>, receive_wait: std::time::Duration)
    -> PreparationServiceResult<ReadyPreparation> { let _span = risunest_ir::wait_span!("service.prepare_started_ollama");
    // Later segments carry paid summaries and script effects, so each waits for a receive to end.
    let stops = std::iter::once(session.lifecycle.preparing_cancel()).chain(session.lifecycle.preparing_user_stop()).collect();
    let receive = owner::ReceiveWait::new(stops, receive_wait);
    let captured = preparing_segment(&access, &receive, None, move |store, diagnostic| {
        store.waiting_for_admission(|store| {
            let preparing = joined_preparing_control(store, &session)?;
            if preparing.is_some_and(|preparing| preparing.hard_cancel) {
                let status = settle_preparing_hard(store, session)?;
                return Ok(CapturedPreparation::Finished(ReadyPreparation::Existing(status)));
            }
            let guard = session.lifecycle.preparing_guard();
            match store.generation_ensure_history_ids_guarded(&session.owner, &guard) {
                Ok(status) if status.phase != Phase::Running => { if !status.pending_commit { session.lifecycle.release(); } return Ok(CapturedPreparation::Finished(ReadyPreparation::Existing(status))); }
                Ok(_) => {}
                Err(GenerationError::Preparation(error)) => return finish_initial_failure(store, session, error, diagnostic).map(CapturedPreparation::Finished),
                Err(GenerationError::Store(error)) if admission_rejected(&error) => return rejected_preparing_admission(store, session).map(CapturedPreparation::Finished),
                Err(GenerationError::Store(error)) => return Err(error),
            }
            let Some(snapshot) = store.generation_owned_preparation_snapshot(&session.owner)? else {
                let status = store.generation_status(&session.owner.ticket)?; if status.phase.terminal() && !status.pending_commit { session.lifecycle.release(); }
                return Ok(CapturedPreparation::Finished(ReadyPreparation::Existing(status)));
            };
            Ok(CapturedPreparation::Snapshot { session, snapshot })
        })
    }).await?;
    let (session, snapshot) = match captured { CapturedPreparation::Snapshot { session, snapshot } => (session, snapshot), CapturedPreparation::Finished(result) => return Ok(result) };
    // The cache is also shared with Lua in an embedded persona module.
    let (_, bound) = super::inputs::selected_persona(&snapshot.root, &snapshot.history.conversation);
    let embedded = bound.and_then(|persona| persona.get("embeddedModule"));
    let card = &snapshot.history.character;
    let card_lua = super::lua_admission::interactions(card, Default::default(), &[]);
    let card_search = card_lua.similarity || card_lua.dynamic_low_level;
    // A module's output batch or triggers can reach the card's scripts too.
    let output_search = card_search
        || super::inputs::array(&snapshot.root["modules"]).iter().chain(embedded).any(|module| {
            let low_level = super::inputs::truth(&module["lowLevelAccess"]);
            low_level && super::inputs::array(&module["trigger"]).iter()
                .flat_map(|trigger| super::inputs::array(&trigger["effect"])).any(|effect| effect["type"] == "triggerlua"
                    && effect["code"].as_str().is_some_and(super::lua_admission::may_search))
        });
    let trigger_search = super::trigger_similarity::may_search(&snapshot, embedded);
    let cache = if super::memory::hanurai_active(&snapshot) || super::memory::hypa_v2_active(&snapshot)
        || super::memory::hypa_v3_similarity_active(&snapshot) || super::memory::legacy_hypa_active(&snapshot, &snapshot.root)
        || snapshot.has_additional_text() || output_search || trigger_search {
        Some(access.memory_cache()?)
    } else { None };
    let resources = match super::preparation_owner::Resources::for_snapshot(session.operation.clone(), owner::OwnerLimits::production().transport,
        &host, session.lifecycle.preparing_user_stop(), cache.clone()) {
        Ok(resources) => resources,
        Err(error) => {
            let error = owner_error(&super::preparation_owner::OwnerError::Http(error));
            return preparing_segment(&access, &receive, Some(error.clone()), move |store, diagnostic| finish_initial_failure(store, session, error, diagnostic)).await;
        }
    };
    // A document change loses the page's dialog; the send then ends as when the page gives up its authority.
    let page_lost = Arc::new(session.lifecycle.hard_stopper(CancelReason::Authority));
    let resources = resources.with_embedding_port(embedding.clone()).with_plugin_port(plugins).with_page_loss(page_lost)
        .with_start_store(start_store(&access, &receive, &session, host.hypa_progress_sink()));
    let (value, retention) = super::preparation_owner::prepare(snapshot, resources).await.into_parts();
    let payload = PreparationPayload { value, retention };
    let diagnostic = completion_diagnostic(&payload.value);
    let completed = preparing_segment(&access, &receive, diagnostic, move |store, diagnostic| store.waiting_for_admission(|store| finish_completion(store, session, payload, diagnostic))).await?;
    match completed {
        CompletedPreparation::Finished(result) => Ok(result),
        CompletedPreparation::Promote { session, payload, captured } => {
            // Preparation already selected the effective scripts. Keep the embedding port for output when either stage
            // also runs a similarity search. A script enabled during the request can still bring one, so the reply
            // always has the cache, which opens nothing before a search.
            let output_search = output_search || trigger_search || retained_attempt(&payload.value).is_some_and(|(_, attempt)| attempt.dynamic_assets);
            let cache = match cache { Some(cache) => cache, None => access.memory_cache()? };
            let mut result = preparing_segment(&access, &receive, completion_diagnostic(&payload.value), move |store, _|
                store.waiting_for_admission(|store| promote_completion(store, session, payload, captured, &host))).await?;
            if let ReadyPreparation::Ready(ready) = &mut result { ready.attach_lua_search(Some(cache), embedding.filter(|_| output_search)); }
            Ok(result)
        }
    }
}

// Configuration comes from the same snapshot as the prompt; later root or preset edits cannot reach this wire.
// A full lifecycle registry returns `native-generation:lifecycle-limit` and leaves the ticket Reserved.
// The unowned compatibility entry, kept for its preparation and owner tests; commands prepare through the async entry.
#[cfg(test)]
pub(crate) fn prepare_ready_ollama(store: &mut PersistentStore, ticket: &Ticket, host: &OwnerHost) -> StoreResult<ReadyPreparation> {
    prepare_ready_ollama_limited(store, ticket, host, owner::RegistryLimits::PRODUCTION)
}

#[cfg(test)]
pub(super) fn prepare_ready_ollama_limited(store: &mut PersistentStore, ticket: &Ticket, host: &OwnerHost, limits: owner::RegistryLimits) -> StoreResult<ReadyPreparation> {
    owner::reconcile_limited(store, limits.pass, &mut owner::resolve_owner)?;
    // A ticket that already has a lifecycle answers through it and takes no new capacity.
    if owner::registered(&owner::scope(store)?, ticket) { return Ok(ReadyPreparation::Existing(owner::resolve_owner(store, ticket)?)); }
    let slot = owner::admit(store, limits.capacity)?;
    let outcome = with_preparation(store, ticket, |store, owner, mut prepared, snapshot, variables| {
        let captured = match CapturedPlan::capture(&snapshot) {
            Ok(captured) => captured,
            Err(error) => return failed_with_variables(store, &owner, error, &variables),
        };
        let config = captured.ready(&mut prepared, &snapshot, host, variables.character_name_write());
        let Ok(lifecycle) = Lifecycle::register(slot, &owner) else {
            return failed_with_variables(store, &owner, PreparationError::Invalid("lifecycle".into()), &variables);
        };
        // A failed acknowledgement drops the lifecycle, which leaves an abandoned entry for recovery.
        let status = store.generation_mark_ready_owned(&owner, lifecycle.id())?;
        if status.phase != Phase::Running || !status.preparation_ready {
            lifecycle.release();
            return Ok(Outcome::Existing(status));
        }
        let mut ready = ReadyOllama::new(owner, lifecycle, prepared, config, status, snapshot, variables);
        ready.set_output_notice(host);
        Ok(Outcome::Ready(ready))
    })?;
    Ok(match outcome {
        Outcome::Ready(ready) => ReadyPreparation::Ready(ready),
        Outcome::Existing(status) => ReadyPreparation::Existing(status),
        Outcome::Failed { error, status } => ReadyPreparation::Failed { error, status },
    })
}

#[cfg(test)]
pub(crate) fn prepare_reserved_ollama(store: &mut PersistentStore, ticket: &Ticket) -> StoreResult<PreparedGeneration> {
    let outcome = with_preparation(store, ticket, |store, owner, prepared, snapshot, variables| {
        assert!(variables.assignments.is_empty(), "preparation-only test entry cannot own variable effects");
        let status = store.generation_mark_prepared(&owner)?;
        if status.phase != Phase::Running || !status.preparation_ready { return Ok(Outcome::Existing(status)); }
        Ok(Outcome::Ready(PreparedGeneration::Ready { owner, prepared, read_revision: snapshot.history.revision, status }))
    })?;
    Ok(match outcome {
        Outcome::Ready(ready) => ready,
        Outcome::Existing(status) => PreparedGeneration::Existing(status),
        Outcome::Failed { error, status } => PreparedGeneration::Failed { error, status },
    })
}

#[cfg(test)]
type PromotionFault = (Ticket, tokio::sync::oneshot::Sender<()>, std::sync::mpsc::Receiver<()>);

#[cfg(test)]
fn promotion_faults() -> &'static Mutex<Vec<PromotionFault>> {
    static FAULTS: OnceLock<Mutex<Vec<PromotionFault>>> = OnceLock::new();
    FAULTS.get_or_init(Mutex::default)
}

// Fails the promotion of `ticket` once, after its commit and before its lifecycle observes it, when the returned sender
// fires.
#[cfg(test)]
pub(super) fn fail_promotion_after_commit(ticket: &Ticket) -> (tokio::sync::oneshot::Receiver<()>, std::sync::mpsc::Sender<()>) {
    let (reached, entered) = tokio::sync::oneshot::channel();
    let (release, resume) = std::sync::mpsc::channel();
    promotion_faults().lock().unwrap().push((ticket.clone(), reached, resume));
    (entered, release)
}

#[cfg(test)]
fn promotion_fails(ticket: &Ticket) -> bool {
    let fault = {
        let mut faults = promotion_faults().lock().unwrap();
        faults.iter().position(|(entry, ..)| entry == ticket).map(|index| faults.remove(index))
    };
    let Some((_, reached, resume)) = fault else { return false };
    let _ = reached.send(());
    let _ = resume.recv();
    true
}

#[cfg(test)]
std::thread_local! {
    pub(crate) static BEFORE_PREPARATION: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}
