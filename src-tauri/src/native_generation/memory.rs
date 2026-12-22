use super::{
    aux_request,
    cbs::HostCapture,
    inputs::{array, text, truth, LocalEmbedding, PreparationError, PreparationSnapshot},
    memory_http::Operation,
    memory_retrieval::{self, PolicyRetrieval},
    ollama_transport::{CapturedOllamaConfig, Think, ThinkLevel},
    prepare::{ir_value, names, stored_scalar},
    provider_http::DiagnosticSecrets,
    rng::{Dependency, DependencyCut, SharedRng},
    scripts::SharedText,
};
use risunest_ir::{
    stage::{HostReply, HostRequest, MemoryInput, MemoryOutput, MemoryStage, StageError, Step, TokenCounter},
    Budget, OwnedVec, Text, Value as Ir,
};
use risunest_memory::{
    hanurai::{Hanurai, HanuraiConfig, Retrieval, RetrievalOutput},
    hypa_v1::EmbeddingTarget,
    hypa_v2::{HypaV2, HypaV2Config, SummaryOutput, SummaryService},
    hypa_v3::{HypaV3, HypaV3Config, HypaV3PreparedHistory},
    summary::Summary,
    supa::{SupaMemory, SupaMemoryConfig, LEGACY_QUERY_MEMO},
};
use crate::persistent_store::commands::hypa::native_cache::NativeCache;
use risunest_providers::embeddings::CapturedConfig;
use serde_json::Value;
use std::borrow::Cow;

pub(super) fn active(snapshot: &PreparationSnapshot, db: &Value) -> bool {
    truth(&snapshot.history.character["supaMemory"]) && ((!db["supaModelType"].is_null() && db["supaModelType"] != "none")
        || truth(&db["hanuraiEnable"]) || truth(&db["hypav2"]) || truth(&db["hypaV3"]))
}

/// Even a streaming send may run a buffered summary's after-request hook before the commit.
pub(super) fn summary_page_calls(snapshot: &PreparationSnapshot) -> bool {
    let db = &snapshot.root;
    snapshot.host.as_ref().is_some_and(HostCapture::needs_aux_exchange)
        && active(snapshot, db) && !hanurai_active(snapshot)
        && (hypa_v3_active(snapshot, db) || db["supaModelType"] == "subModel")
}

pub(super) fn voyage_model(model: &str) -> bool {
    matches!(model, "voyageContext3" | "voyageContext4")
}

pub(super) fn remote_embedding(db: &Value) -> Option<&str> {
    db["hypaModel"].as_str().filter(|model| voyage_model(model) || matches!(*model, "ada" | "openai3small" | "openai3large" | "custom"))
}

// Keep these keys in sync with the page's localModels. The device suffix is part of the cache identity.
pub(super) fn is_local_model(model: &str) -> bool {
    matches!(model, "MiniLM" | "MiniLMGPU" | "nomic" | "nomicGPU" | "bgeSmallEn" | "bgeSmallEnGPU"
        | "bgem3" | "bgem3GPU" | "multiMiniLM" | "multiMiniLMGPU" | "bgeM3Ko" | "bgeM3KoGPU")
}

pub(super) fn local_model(db: &Value) -> Option<&str> {
    let model = &db["hypaModel"];
    if !truth(model) { return Some("MiniLM"); }
    model.as_str().filter(|name| is_local_model(name))
}

pub(super) fn hanurai_active(snapshot: &PreparationSnapshot) -> bool {
    truth(&snapshot.history.character["supaMemory"]) && truth(&snapshot.root["hanuraiEnable"])
}

/// TS selects Hanurai, HypaV2 and HypaV3 before considering the SupaMemory mode.
pub(super) fn hypa_v2_active(snapshot: &PreparationSnapshot) -> bool {
    truth(&snapshot.history.character["supaMemory"]) && !hanurai_active(snapshot) && truth(&snapshot.root["hypav2"])
}

pub(super) fn hypa_v3_active(snapshot: &PreparationSnapshot, db: &Value) -> bool {
    active(snapshot, db) && !truth(&db["hanuraiEnable"]) && !truth(&db["hypav2"]) && truth(&db["hypaV3"])
}

fn legacy_hypa_active(snapshot: &PreparationSnapshot, db: &Value) -> bool {
    active(snapshot, db) && !truth(&db["hanuraiEnable"]) && !truth(&db["hypav2"]) && !truth(&db["hypaV3"])
        && truth(&db["hypaMemory"])
}

pub(super) fn legacy_hypa_retrieval_active(snapshot: &PreparationSnapshot) -> bool {
    let db = &snapshot.root;
    legacy_hypa_active(snapshot, db) && (remote_embedding(db).is_some() || full_history_local_embedding(snapshot, db))
}

pub(super) fn legacy_hypa_preview_missing_embedding(snapshot: &PreparationSnapshot) -> bool {
    let db = &snapshot.root;
    // Only a stored Hypa record can supply chunks for local ranking.
    legacy_hypa_active(snapshot, db) && local_model(db).is_some() && !full_history_local_embedding(snapshot, db)
        && snapshot.history.conversation["supaMemoryData"].as_str().is_some_and(|data| data.starts_with("hypa:"))
}

struct V3Preset<'a> { settings: &'a Value, legacy_prompt: Option<&'a str> }

impl<'a> V3Preset<'a> {
    fn selected(db: &'a Value) -> Option<Self> {
        let index = match &db["hypaV3PresetId"] {
            Value::Null => 0,
            Value::Number(number) => number.as_u64().or_else(|| {
                number.as_f64().filter(|n| *n >= 0.0 && n.fract() == 0.0).map(|n| n as u64)
            })?.try_into().ok()?,
            Value::String(key) => {
                let index: usize = key.parse().ok()?;
                if index.to_string() != *key { return None; }
                index
            }
            _ => return None,
        };
        if db["hypaV3Presets"].is_null() {
            // Database normalization creates the first preset from the legacy settings.
            return (index == 0).then(|| Self { settings: &db["hypaV3Settings"], legacy_prompt: db["supaMemoryPrompt"].as_str() });
        }
        let preset = array(&db["hypaV3Presets"]).get(index).filter(|value| truth(value))?;
        Some(Self { settings: &preset["settings"], legacy_prompt: None })
    }
    fn number(&self, field: &str, default: f64) -> f64 { self.settings[field].as_f64().unwrap_or(default) }
    fn similarity_ratio(&self) -> f64 { self.number("similarMemoryRatio", 0.4) }
    fn requests_per_minute(&self) -> f64 { self.number("summarizationRequestsPerMinute", 20.0) }
    fn query_chat_count(&self) -> f64 { self.number("queryChatCount", 3.0) }
    fn preserve_orphaned_memory(&self) -> bool { self.boolean("preserveOrphanedMemory") }
    fn boolean(&self, field: &str) -> bool { self.settings[field].as_bool().unwrap_or(false) }
    fn text(&self, field: &str, default: &'a str) -> &'a str { self.settings[field].as_str().unwrap_or(default) }
    fn prompt(&self) -> &'a str {
        match self.settings.get("summarizationPrompt") {
            Some(value) => value.as_str().unwrap_or(""),
            None => self.legacy_prompt.unwrap_or(""),
        }
    }
}

pub(super) fn hypa_v3_similarity_active(snapshot: &PreparationSnapshot) -> bool {
    hypa_v3_active(snapshot, &snapshot.root) && V3Preset::selected(&snapshot.root).is_some_and(|preset| preset.similarity_ratio() > 0.0)
}

fn local_embedding_ready(snapshot: &PreparationSnapshot, db: &Value, policy: LocalEmbedding) -> bool {
    // Reservation reduces the renderer capability to the selected lane; an already reserved send cannot
    // change which side observes its Stop if memory settings change while the ticket waits.
    let finish_on_stop = policy == LocalEmbedding::FinishOnStop;
    snapshot.host.as_ref().is_some_and(|host| host.local_mini_lm
        && (snapshot.streaming.is_none() || host.finish_local_embedding_on_stop == finish_on_stop))
        && local_model(db).is_some()
}

fn full_history_local_embedding(snapshot: &PreparationSnapshot, db: &Value) -> bool {
    snapshot.history.window.is_none() && local_embedding_ready(snapshot, db, LocalEmbedding::FinishOnStop)
}

fn supports_memory_mode(snapshot: &PreparationSnapshot) -> bool {
    snapshot.mode.is_ordinary() || snapshot.history.window.is_none()
        || snapshot.hypa_v3_window.as_ref().is_some_and(|window| window.boundary_memo.is_none())
}

pub(super) fn local_embedding(snapshot: &PreparationSnapshot, db: &Value) -> Option<LocalEmbedding> {
    if !supports_memory_mode(snapshot) { return None; }
    if (hanurai_active(snapshot) || hypa_v2_active(snapshot) || legacy_hypa_active(snapshot, db))
        && full_history_local_embedding(snapshot, db) {
        return Some(LocalEmbedding::FinishOnStop);
    }
    if hypa_v3_active(snapshot, db) && local_embedding_ready(snapshot, db, LocalEmbedding::InterruptOnStop)
        && V3Preset::selected(db).is_some_and(|preset| preset.similarity_ratio() > 0.0) {
        return Some(LocalEmbedding::InterruptOnStop);
    }
    None
}

pub(super) fn experimental_summary_rate(snapshot: &PreparationSnapshot, db: &Value) -> Option<usize> {
    if !hypa_v3_active(snapshot, db) { return None; }
    let preset = V3Preset::selected(db)?;
    // The queue starts another task while the integer count is below the configured rate.
    preset.boolean("useExperimentalImpl").then(|| preset.requests_per_minute().ceil() as usize)
}

fn qualified_v3_preset<'a>(snapshot: &PreparationSnapshot, db: &'a Value, windowed: bool) -> Result<V3Preset<'a>, PreparationError> {
    let unsupported = super::inputs::unsupported;
    let preset = V3Preset::selected(db).ok_or_else(|| unsupported("memory"))?;
    let remote = remote_embedding(db);
    if preset.boolean("useExperimentalImpl") {
        if preset.number("summarizationMaxConcurrent", 1.0) != 1.0 || preset.requests_per_minute() < 1.0 {
            return Err(unsupported("memory"));
        }
        // The page validates the limiter even for sequential local batches.
        if preset.similarity_ratio() > 0.0 && (remote.is_some()
            || preset.number("embeddingMaxConcurrent", 1.0) > preset.number("embeddingRequestsPerMinute", 100.0)) {
            return Err(unsupported("memory"));
        }
    }
    let remote = remote.filter(|model| !windowed || !voyage_model(model));
    if preset.similarity_ratio() > 0.0 && remote.is_none() && !local_embedding_ready(snapshot, db, LocalEmbedding::InterruptOnStop) {
        return Err(unsupported("memory-local-embedding"));
    }
    Ok(preset)
}

pub(super) fn experimental_hypa_v3(db: &Value) -> bool {
    V3Preset::selected(db).is_some_and(|preset| preset.boolean("useExperimentalImpl"))
}

pub(super) fn hypa_v3_window_parameters(snapshot: &PreparationSnapshot, db: &Value) -> Result<Option<(f64, bool)>, PreparationError> {
    if !hypa_v3_active(snapshot, db) { return Ok(None); }
    // The selector runs before the snapshot has a history window.
    let preset = qualified_v3_preset(snapshot, db, true)?;
    Ok(Some((preset.query_chat_count(), preset.preserve_orphaned_memory())))
}

pub(super) fn eligibility(snapshot: &PreparationSnapshot, db: &Value) -> Result<(), PreparationError> {
    if snapshot.hypa_v3_window.is_some() && !hypa_v3_active(snapshot, db) {
        return Err(super::inputs::unsupported("memory"));
    }
    if !active(snapshot, db) { return Ok(()); }
    let reason = if !supports_memory_mode(snapshot) { "memory" }
    else if truth(&db["hanuraiEnable"]) || truth(&db["hypav2"]) {
        if snapshot.history.window.is_some() { "memory" }
        else if remote_embedding(db).is_none() && !full_history_local_embedding(snapshot, db) {
            "memory-local-embedding"
        }
        else { return Ok(()); }
    }
    else if truth(&db["hypaV3"]) {
        if snapshot.history.window.is_some() != snapshot.hypa_v3_window.is_some() { "memory" }
        else { return qualified_v3_preset(snapshot, db, snapshot.history.window.is_some()).map(|_| ()); }
    }
    else if snapshot.history.window.is_some() { "memory" }
    // Only a stored Hypa record can supply chunks for ranking before the first local summary.
    else if local_distil_bart(snapshot, db) && truth(&db["hypaMemory"]) && !legacy_hypa_retrieval_active(snapshot)
        && snapshot.history.conversation["supaMemoryData"].as_str().is_some_and(|data| data.starts_with("hypa:")) {
        "memory-local-embedding"
    }
    else { return Ok(()); };
    Err(super::inputs::unsupported(reason))
}

fn decline(reason: &'static str) -> StageError { StageError::Unsupported(Cow::Borrowed(reason)) }
fn invalid(reason: &'static str) -> StageError { StageError::Invalid(Cow::Borrowed(reason)) }

fn ollama_thinking(settings: &Value) -> Option<Think> {
    match settings["ollamaThinkingMode"].as_str() {
        Some("off") => Some(Think::Boolean(false)),
        Some("on") => Some(Think::Boolean(true)),
        Some("low") => Some(Think::Level(ThinkLevel::Low)),
        Some("medium") => Some(Think::Level(ThinkLevel::Medium)),
        Some("high") => Some(Think::Level(ThinkLevel::High)),
        _ => None,
    }
}

pub(super) fn ollama_config<'a>(root: &'a Value, user_agent: &'a str) -> Result<CapturedOllamaConfig<'a>, PreparationError> {
    Ok(CapturedOllamaConfig { host: text(root, "ollamaURL", "")?, model: text(root, "ollamaModel", "")?,
        streaming: false, think: ollama_thinking(root), additional: None, browser_user_agent: user_agent })
}

pub(super) fn local_distil_bart(snapshot: &PreparationSnapshot, db: &Value) -> bool {
    active(snapshot, db) && !hanurai_active(snapshot) && !hypa_v3_active(snapshot, db)
        && db["supaModelType"] == "distilbart" && snapshot.host.as_ref().is_some_and(|host| host.local_distil_bart)
}

fn qualify(snapshot: &PreparationSnapshot, db: &Value, model_type: &Text) -> Result<(), StageError> {
    if model_type.equals_ascii(b"distilbart") {
        return local_distil_bart(snapshot, db).then_some(()).ok_or_else(|| decline("memory-local-summary"));
    }
    if !model_type.equals_ascii(b"subModel") {
        // Legacy completions uses globalFetch without any requestChatData hooks.
        return Ok(());
    }
    aux_request::resolve_summary(snapshot, db, "")
        .map(drop).map_err(|error| match error {
            PreparationError::Unsupported(name) => StageError::Unsupported(Cow::Owned(name)),
            PreparationError::Invalid(field) => StageError::Invalid(Cow::Owned(field)),
            _ => invalid("memory-config"),
        })
}

// The model HypaV3 summarizes with; only the sub-model runs natively.
fn hypa_v3_summary_model(preset: &V3Preset<'_>, budget: &Budget) -> Result<Text, StageError> {
    let model = Text::from_str(preset.text("summarizationModel", "subModel"), budget)?;
    if !model.equals_ascii(b"subModel") { return Err(decline("memory-local-summary")); }
    Ok(model)
}

pub(super) fn hypa_v3_summary_needs_history(snapshot: &PreparationSnapshot, db: &Value) -> bool {
    hypa_v3_active(snapshot, db)
        && V3Preset::selected(db).is_some_and(|preset| preset.text("summarizationModel", "subModel") == "subModel")
        && aux_request::summary_uses_schema_cbs(snapshot, db)
}

fn scalar_text(value: &Value, budget: &Budget) -> Result<Text, StageError> {
    let value = stored_scalar(value, budget)?;
    Ok(value.stored_text(budget)?.unwrap_or(Text::from_str("", budget)?))
}

/// The summary policy of an active memory other than HanuraiMemory, from the stored settings, whether or not the send
/// reaches its summary threshold.
pub(super) fn admit_summary(snapshot: &PreparationSnapshot, db: &Value, request_triggers: bool, budget: &Budget) -> Result<(), StageError> {
    if !active(snapshot, db) || hanurai_active(snapshot) { return Ok(()); }
    let model = if hypa_v3_active(snapshot, db) {
        hypa_v3_summary_model(&V3Preset::selected(db).ok_or_else(|| decline("memory"))?, budget)?
    } else { scalar_text(&db["supaModelType"], budget)? };
    // Only the sub-model uses requestChatData. Summary requests do not run the main request's triggers.
    if request_triggers && model.equals_ascii(b"subModel") { return Err(decline("triggers")); }
    qualify(snapshot, db, &model)
}

/// Preparation of an unused summary adapter is allowed to fail without declining a send.
struct QualifiedSummary(Result<(Summary<SharedText>, Option<Text>), StageError>);

const SUMMARY_FAILURE_MESSAGE: &str = "Memory summary request failed.";
impl QualifiedSummary {
    fn ready(&mut self) -> Result<&mut (Summary<SharedText>, Option<Text>), StageError> {
        self.0.as_mut().map_err(|error| error.clone())
    }
}
impl SummaryService for QualifiedSummary {
    fn summarize(&mut self, text: Text, budget: &Budget) -> Result<Step<SummaryOutput>, StageError> {
        self.ready()?.0.summarize(text, budget)
    }
    fn resume(&mut self, reply: HostReply, budget: &Budget) -> Result<Step<SummaryOutput>, StageError> {
        let (summary, key) = self.ready()?;
        let key = key.as_ref().and_then(Text::as_unicode);
        // Keep provider diagnostics bounded before the preparation or its recovery can retain them.
        let redact = || DiagnosticSecrets::for_credential(key, budget);
        match summary.resume(reply, budget) {
            Ok(Step::Done(SummaryOutput::Success(text))) => {
                // The memory policy can both store this text and forward it to a different provider.
                let text = if let Some(key) = key {
                    DiagnosticSecrets::for_output_credential(key, budget).and_then(|secrets| secrets.output(text, budget))
                        .map_err(|_| invalid("memory-summary-output"))?
                } else { text };
                Ok(Step::Done(SummaryOutput::Success(text)))
            }
            Ok(Step::Done(SummaryOutput::Failed(message))) => {
                let shown = redact().and_then(|secrets| secrets.shown(&message, budget));
                let message = match shown {
                    Ok(units) => Text::from_units(&units, budget)?,
                    Err(_) => Text::from_str(SUMMARY_FAILURE_MESSAGE, budget)?,
                };
                Ok(Step::Done(SummaryOutput::Failed(message)))
            }
            Err(StageError::Host(message)) => {
                let shown = redact().and_then(|secrets| secrets.shown_units(&message, budget));
                Err(StageError::Host(shown.unwrap_or_else(|_| SUMMARY_FAILURE_MESSAGE.encode_utf16().collect())))
            }
            result => result,
        }
    }
}

struct SupaStage<T, R> {
    policy: SupaMemory<T, R, QualifiedSummary>,
    cut: DependencyCut,
}
impl<T: TokenCounter + Send, R: Retrieval + Send> SupaStage<T, R> {
    fn step(&self, step: Result<Step<MemoryOutput>, StageError>) -> Result<Step<MemoryOutput>, StageError> {
        let step = step.map_err(policy_error)?;
        if matches!(&step, Step::NeedsHost(HostRequest::Llm(_) | HostRequest::Http(_) | HostRequest::LocalSummary { .. }))
            && !self.cut.pending(Dependency::Embedding) {
            self.cut.wait(Dependency::Summary);
        }
        Ok(step)
    }
}
impl<T: TokenCounter + Send, R: Retrieval + Send> MemoryStage for SupaStage<T, R> {
    fn run(&mut self, input: MemoryInput, budget: &Budget) -> Result<Step<MemoryOutput>, StageError> {
        self.run_with_memos(input, OwnedVec::new(budget)?, budget)
    }

    fn run_with_memos(&mut self, input: MemoryInput, raw_memos: OwnedVec<(usize, Ir)>, budget: &Budget)
        -> Result<Step<MemoryOutput>, StageError> {
        let step = self.policy.run_with_memos(input, raw_memos, budget);
        self.step(step)
    }
    fn resume(&mut self, reply: HostReply, budget: &Budget) -> Result<Step<MemoryOutput>, StageError> {
        self.cut.resumed();
        let step = self.policy.resume(reply, budget);
        self.step(step)
    }
}

/// The chat's saved memory does not have the shape its mode stores.
const UNREADABLE_RECORD: &str = "memory-record";
/// The shapes TypeScript throws on too. It gets past some of the others, so those stay unsupported.
const UNREADABLE_SHAPES: [&str; 5] = ["supaMemoryData.json", "hypaV2Data", "hypaV3Data", "hypaV3Data.summaries",
    "hypaV3Data.summaries.chatMemos"];

/// What the user reads when the memory policy itself cannot continue.
pub(super) fn diagnostic(name: &str) -> Option<&'static str> {
    Some(match name {
        LEGACY_QUERY_MEMO => "Legacy Hypa could not form the embedding query because a chat ID was not text.",
        UNREADABLE_RECORD => "The saved memory of this chat could not be read.",
        "supa-memory-no-progress" => "SupaMemory cannot summarize a system message that is larger than its chunk size.",
        _ => return None,
    })
}

fn policy_error(error: StageError) -> StageError {
    match error {
        StageError::Unsupported(name) if UNREADABLE_SHAPES.contains(&&*name) => invalid(UNREADABLE_RECORD),
        StageError::Unsupported(name) if name.starts_with("supaMemoryData") || name.starts_with("hypaV2Data") || name.starts_with("hypaV3Data")
            || name.starts_with("hypa-v3-") => decline("memory"),
        error => error,
    }
}

struct V3Stage<T, R> {
    policy: HypaV3<T, R, QualifiedSummary, SharedRng>,
    cut: DependencyCut,
}

impl<T: TokenCounter + Send, R: Retrieval + Send> V3Stage<T, R> {
    fn step(&self, step: Result<Step<MemoryOutput>, StageError>) -> Result<Step<MemoryOutput>, StageError> {
        match &step {
            Ok(Step::NeedsHost(HostRequest::Llm(_))) => self.cut.wait_for_v3_summary(self.policy.queued_summaries()),
            Ok(Step::NeedsHost(HostRequest::Embed(_))) => {
                if let Some(queued) = self.policy.queued_embeddings() { self.cut.wait_for_v3_embedding(queued); }
            }
            Ok(Step::NeedsHost(_)) => {}
            _ => self.cut.finish_v3(),
        }
        step.map_err(policy_error)
    }
}

impl<T: TokenCounter + Send, R: Retrieval + Send> MemoryStage for V3Stage<T, R> {
    fn summary_boundary(&self) -> Option<usize> { self.policy.summary_boundary() }

    fn run_with_history(&mut self, input: MemoryInput, raw_memos: OwnedVec<(usize, Ir)>, history_start_index: usize, budget: &Budget)
        -> Result<Step<MemoryOutput>, StageError> {
        let step = self.policy.run_with_history(input, raw_memos, history_start_index, budget);
        self.step(step)
    }

    fn run(&mut self, input: MemoryInput, budget: &Budget) -> Result<Step<MemoryOutput>, StageError> {
        self.run_with_memos(input, OwnedVec::new(budget)?, budget)
    }

    fn run_with_memos(&mut self, input: MemoryInput, raw_memos: OwnedVec<(usize, Ir)>, budget: &Budget)
        -> Result<Step<MemoryOutput>, StageError> {
        let step = self.policy.run_with_memos(input, raw_memos, budget);
        self.step(step)
    }

    fn resume(&mut self, reply: HostReply, budget: &Budget) -> Result<Step<MemoryOutput>, StageError> {
        self.cut.resumed();
        let step = self.policy.resume(reply, budget);
        self.step(step)
    }
}

/// A failed embedding request's message without the key it may repeat.
pub(super) fn shown_failure(credential: Option<&Text>, message: &[u16], budget: &Budget) -> StageError {
    let shown = DiagnosticSecrets::for_credential(credential.and_then(Text::as_unicode), budget)
        .and_then(|secrets| secrets.shown_units(message, budget));
    StageError::Host(shown.unwrap_or_else(|_| "Memory embedding request failed.".encode_utf16().collect()))
}

struct RouteRetrieval<R> {
    /// `None` where the policy never searches: HypaV3 without a similarity share, and SupaMemory without legacy Hypa
    /// or without an available embedding model, where `LegacyRetrieval` refuses before it searches.
    inner: Option<R>,
    cut: DependencyCut,
    dependency: Dependency,
    credential: Option<Text>,
}

impl<R: Retrieval> RouteRetrieval<R> {
    fn accept(&self, step: Result<Step<RetrievalOutput>, StageError>, budget: &Budget) -> Result<Step<RetrievalOutput>, StageError> {
        match step {
            Ok(step @ Step::NeedsHost(HostRequest::Http(_) | HostRequest::Embed(_))) => {
                self.cut.wait(self.dependency);
                Ok(step)
            }
            Err(StageError::Host(message)) => {
                if matches!(self.dependency, Dependency::LocalEmbedding) {
                    self.cut.wait(Dependency::StoppableEmbeddingFailure);
                }
                Err(shown_failure(self.credential.as_ref(), &message, budget))
            }
            result => result,
        }
    }
}

impl<R: Retrieval> Retrieval for RouteRetrieval<R> {
    fn is_contextual_summary(&self) -> bool {
        self.inner.as_ref().is_some_and(Retrieval::is_contextual_summary)
    }

    fn document_order(&self) -> Option<&[usize]> { self.inner.as_ref().and_then(Retrieval::document_order) }
    fn queued_embeddings(&self) -> Option<usize> { self.inner.as_ref().and_then(Retrieval::queued_embeddings) }

    fn prepare_queries(&mut self, queries: Vec<Text>, budget: &Budget) -> Result<Step<RetrievalOutput>, StageError> {
        if !queries.is_empty() { self.cut.start(); }
        let inner = self.inner.as_mut().ok_or_else(|| invalid("memory-retrieval"))?;
        let step = inner.prepare_queries(queries, budget);
        self.accept(step, budget)
    }

    fn prepare_groups(&mut self, documents: Vec<Text>, group_lengths: &[usize], budget: &Budget)
        -> Result<Step<RetrievalOutput>, StageError>
    {
        if !documents.is_empty() { self.cut.start(); }
        let inner = self.inner.as_mut().ok_or_else(|| invalid("memory-retrieval"))?;
        let step = inner.prepare_groups(documents, group_lengths, budget);
        self.accept(step, budget)
    }

    fn prepare(&mut self, documents: Vec<Text>, budget: &Budget) -> Result<Step<RetrievalOutput>, StageError> {
        if !documents.is_empty() { self.cut.start(); }
        let Some(inner) = &mut self.inner else { return Ok(Step::Done(RetrievalOutput::Prepared)); };
        let step = inner.prepare(documents, budget);
        self.accept(step, budget)
    }

    fn query(&mut self, query: Text, budget: &Budget) -> Result<Step<RetrievalOutput>, StageError> {
        self.cut.start();
        let Some(inner) = &mut self.inner else { return Ok(Step::Done(RetrievalOutput::Scored(Vec::new()))); };
        let step = inner.query(query, budget);
        self.accept(step, budget)
    }

    fn resume(&mut self, reply: HostReply, budget: &Budget) -> Result<Step<RetrievalOutput>, StageError> {
        self.cut.resumed();
        let inner = self.inner.as_mut().ok_or_else(|| invalid("resume"))?;
        let step = inner.resume(reply, budget);
        self.accept(step, budget)
    }
}

struct LegacyRetrieval<R> {
    inner: R,
    cut: DependencyCut,
    supported: bool,
}

impl<R> LegacyRetrieval<R> {
    fn step(&self, result: Result<Step<RetrievalOutput>, StageError>) -> Result<Step<RetrievalOutput>, StageError> {
        if matches!(&result, Err(StageError::Host(_))) { self.cut.wait(Dependency::StoppableEmbeddingFailure); }
        result
    }
}

impl<R: Retrieval> Retrieval for LegacyRetrieval<R> {
    fn prepare(&mut self, documents: Vec<Text>, budget: &Budget) -> Result<Step<RetrievalOutput>, StageError> {
        if !self.supported { return Err(decline("memory-local-embedding")); }
        let result = self.inner.prepare(documents, budget);
        self.step(result)
    }
    fn query(&mut self, query: Text, budget: &Budget) -> Result<Step<RetrievalOutput>, StageError> {
        let result = self.inner.query(query, budget);
        self.step(result)
    }
    fn resume(&mut self, reply: HostReply, budget: &Budget) -> Result<Step<RetrievalOutput>, StageError> {
        let result = self.inner.resume(reply, budget);
        self.step(result)
    }
}

fn hanurai_stage<T: TokenCounter + Send + 'static>(snapshot: &PreparationSnapshot, db: &Value, tokens: T, cut: DependencyCut,
    cache: Option<(&Operation, NativeCache)>, budget: &Budget) -> Result<Stage, StageError>
{
    let context_limit_error = snapshot.host.as_ref().and_then(HostCapture::hanurai_context_limit_error)
        .unwrap_or("Error: The minimum required token is greater than the Max Context Size.");
    let config = HanuraiConfig {
        split: truth(&db["hanuraiSplit"]),
        reserve_tokens: if db["hanuraiTokens"].is_null() { 1000.0 } else {
            stored_scalar(&db["hanuraiTokens"], budget)?.stored_number(budget)?.unwrap_or(f64::NAN)
        },
        context_limit_error: Text::from_str(context_limit_error, budget)?,
    };
    let local = full_history_local_embedding(snapshot, db);
    let dependency = if local { Dependency::LocalEmbedding } else { Dependency::Embedding };
    let retrieval = route_retrieval(db, local, cut, dependency, cache, false, budget)?;
    Ok(Box::new(Hanurai::new(config, tokens, retrieval)))
}

fn local_embedding_model(db: &Value) -> Option<&str> {
    local_model(db).or_else(|| match &db["hypaModel"] {
        Value::Array(_) | Value::Object(_) => Some("MiniLM"),
        _ => None,
    })
}

pub(super) fn graphmem_supported(db: &Value, has_port: bool) -> bool {
    remote_embedding(db).is_some() || (has_port && local_embedding_model(db).is_some())
}

pub(super) fn embedding_config(db: &Value, local: bool, budget: &Budget)
    -> Result<(EmbeddingTarget, impl Fn(&Budget) -> Result<CapturedConfig, risunest_providers::embeddings::Failure> + Send + 'static, Option<Text>), StageError> {
    let model = if local { local_embedding_model(db) } else { remote_embedding(db) }.ok_or_else(|| decline("memory-local-embedding"))?;
    let custom = model == "custom";
    let voyage = voyage_model(model);
    let custom_settings = &db["hypaCustomSettings"];
    let scalar = |value: &Value| stored_scalar(value, budget)?.stored_text(budget);
    let model_name = if custom { scalar(&custom_settings["model"])? } else { None };
    let endpoint = if custom { scalar(&custom_settings["url"])? } else { None };
    let key = if local { &Value::Null }
        else if voyage { &db["voyageApiKey"] }
        else if custom { &custom_settings["key"] }
        else { &db["supaMemoryKey"] };
    // Voyage trims and checks the key only at dispatch and never forwards server diagnostics.
    let (request_key, credential) = if voyage { (scalar(key)?, None) } else {
        let credential = scalar(key)?.map(|text| text.trim(budget)).transpose()?;
        (credential.as_ref().map(|text| text.copy(budget)).transpose()?, credential)
    };
    let empty = Text::from_str("", budget)?;
    let target = EmbeddingTarget::capture(&Text::from_str(model, budget)?, None,
        endpoint.as_ref().unwrap_or(&empty), model_name.as_ref().unwrap_or(&empty), budget)?;
    let capture = move |budget: &Budget| {
        let key = request_key.as_ref();
        if voyage { return CapturedConfig::voyage(key, budget); }
        CapturedConfig::capture(model_name.as_ref(), if custom { key } else { None }, None, if custom { None } else { key }, budget)
    };
    Ok((target, capture, credential))
}

fn route_retrieval(db: &Value, local: bool, cut: DependencyCut, dependency: Dependency, cache: Option<(&Operation, NativeCache)>,
    unsearched: bool, budget: &Budget) -> Result<impl Retrieval + Send + 'static, StageError>
{
    if unsearched { return Ok(RouteRetrieval { inner: None, cut, dependency, credential: None }); }
    let (operation, cache) = cache.ok_or_else(|| invalid("memory-cache"))?;
    let (target, capture, credential) = embedding_config(db, local, budget)?;
    let target = if matches!(dependency, Dependency::HypaV3Embedding) {
        if V3Preset::selected(db).is_some_and(|preset| preset.boolean("useExperimentalImpl")) { target.for_experimental_summary() }
        else { target.for_summary_chunks() }
    } else { target };
    // Use short cache segments for document batches on both desktop and mobile.
    const CACHE_BATCH: usize = 64;
    let inner = PolicyRetrieval::new(target, cache, capture, CACHE_BATCH, operation, local).map_err(policy_error)?;
    Ok(RouteRetrieval { inner: Some(inner), cut, dependency, credential })
}

/// The retrieval of one trigger similarity search, built as Hanurai builds its `new HypaProcesser()`.
pub(super) fn search_retrieval(db: &Value, local: bool, cut: DependencyCut, dependency: Dependency,
    cache: Option<(&Operation, NativeCache)>, budget: &Budget) -> Result<impl Retrieval + Send + 'static, StageError> {
    route_retrieval(db, local, cut, dependency, cache, false, budget)
}

struct V2Stage<T, R> {
    policy: HypaV2<T, R, QualifiedSummary>,
    cut: DependencyCut,
}

impl<T: TokenCounter + Send, R: Retrieval + Send> V2Stage<T, R> {
    fn accept(&self, step: Result<Step<MemoryOutput>, StageError>) -> Result<Step<MemoryOutput>, StageError> {
        let step = step.map_err(policy_error)?;
        let summary = match &step {
            Step::NeedsHost(HostRequest::Llm(_) | HostRequest::LocalSummary { .. }) => true,
            Step::NeedsHost(HostRequest::Http(_)) => !self.cut.pending(Dependency::Embedding),
            _ => false,
        };
        if summary { self.cut.wait(Dependency::Summary); }
        Ok(step)
    }
}

impl<T: TokenCounter + Send, R: Retrieval + Send> MemoryStage for V2Stage<T, R> {
    fn run(&mut self, input: MemoryInput, budget: &Budget) -> Result<Step<MemoryOutput>, StageError> {
        self.run_with_memos(input, OwnedVec::new(budget)?, budget)
    }

    fn run_with_memos(&mut self, input: MemoryInput, raw_memos: OwnedVec<(usize, Ir)>, budget: &Budget)
        -> Result<Step<MemoryOutput>, StageError> {
        let step = self.policy.run_with_memos(input, raw_memos, budget);
        self.accept(step)
    }

    fn resume(&mut self, reply: HostReply, budget: &Budget) -> Result<Step<MemoryOutput>, StageError> {
        if self.cut.pending(Dependency::Summary) { self.cut.resumed(); }
        let step = self.policy.resume(reply, budget);
        self.accept(step)
    }
}

struct NoMemory;
impl MemoryStage for NoMemory {
    fn run(&mut self, _: MemoryInput, _: &Budget) -> Result<Step<MemoryOutput>, StageError> { Err(decline("memory")) }
    fn resume(&mut self, _: HostReply, _: &Budget) -> Result<Step<MemoryOutput>, StageError> { Err(invalid("resume")) }
}

type Stage = Box<dyn MemoryStage + Send>;

pub(super) fn stage<T: TokenCounter + Send + 'static>(snapshot: &PreparationSnapshot, db: &Value,
    tokens: T, processor: SharedText, runtime: (DependencyCut, SharedRng), cache: Option<(&Operation, NativeCache)>, budget: &Budget)
    -> Result<Stage, StageError>
{
    if !active(snapshot, db) { return Ok(Box::new(NoMemory)); }
    let (cut, rng) = runtime;
    if hanurai_active(snapshot) {
        return hanurai_stage(snapshot, db, tokens, cut, cache, budget);
    }
    if hypa_v3_active(snapshot, db) {
        let preset = V3Preset::selected(db).ok_or_else(|| decline("memory"))?;
        let summary = (|| {
            let model = hypa_v3_summary_model(&preset, budget)?;
            qualify(snapshot, db, &model)?;
            let prompt = Text::from_str(preset.prompt(), budget)?;
            Ok((Summary::hypa_v3(&model, &prompt, processor, budget)?, None))
        })();
        let similar_memory_ratio = preset.similarity_ratio();
        let retrieval = route_retrieval(db, local_embedding_ready(snapshot, db, LocalEmbedding::InterruptOnStop), cut.clone(),
            Dependency::HypaV3Embedding, cache, similar_memory_ratio <= 0.0, budget)?;
        let use_experimental_impl = preset.boolean("useExperimentalImpl");
        // Both loops compare whole message counts with these settings, so a fraction completes the message it reaches in
        // a batch and drops out of the minimum. A batch needs at least one message to make progress.
        let max_chats_per_summary = preset.number("maxChatsPerSummary", 6.0).ceil().max(1.0);
        let query_chat_count = preset.query_chat_count().floor().max(0.0);
        let config = HypaV3Config {
            max_response: stored_scalar(&db["maxResponse"], budget)?.stored_number(budget)?
                .filter(|value| value.is_finite()).unwrap_or(500.0),
            memory_tokens_ratio: preset.number("memoryTokensRatio", 0.2),
            extra_summarization_ratio: preset.number("extraSummarizationRatio", 0.0),
            max_chats_per_summary,
            recent_memory_ratio: preset.number("recentMemoryRatio", 0.4),
            similar_memory_ratio,
            enable_similarity_correction: preset.boolean("enableSimilarityCorrection"),
            preserve_orphaned_memory: preset.preserve_orphaned_memory(),
            do_not_summarize_user_message: preset.boolean("doNotSummarizeUserMessage"),
            summary_chunk_separator: Text::from_str(preset.text("summaryChunkSeparator", r"\n\n"), budget)?,
            query_chat_count,
            use_experimental_impl,
            contextual_embedding: retrieval.is_contextual_summary(),
            prepared: snapshot.hypa_v3_window.as_ref().map(|window| {
                let effective_memos = window.effective_memos.iter().map(|memo| Text::from_str(memo, budget))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok::<_, StageError>(match &window.boundary_memo {
                    // Prompt assembly supplies the actual index after the greeting via run_with_history.
                    Some(memo) => HypaV3PreparedHistory::Boundary {
                        boundary_memo: Text::from_str(memo, budget)?, effective_memos, history_start_index: 0,
                    },
                    None => HypaV3PreparedHistory::Window { effective_memos },
                })
            }).transpose()?,
        };
        let stored = snapshot.history.conversation.get("hypaV3Data").map(|value| ir_value(value, 0, budget)).transpose()?;
        let policy = HypaV3::new(config, stored, tokens, retrieval, QualifiedSummary(summary), rng);
        return Ok(Box::new(V3Stage { policy, cut }));
    }
    let hypa_v2 = hypa_v2_active(snapshot);
    let model = scalar_text(&db["supaModelType"], budget)?;
    let summary = (|| {
        qualify(snapshot, db, &model)?;
        let (prompt, key) = if model.equals_ascii(b"distilbart") {
            (Text::from_str("", budget)?, None)
        } else {
            (scalar_text(&db["supaMemoryPrompt"], budget)?, Some(scalar_text(&db["supaMemoryKey"], budget)?))
        };
        let summary = if hypa_v2 { Summary::hypa_v2(&model, &prompt, key.as_ref(), processor, budget) }
            else { Summary::supa(&model, &prompt, key.as_ref(), processor, budget) };
        let summary = summary.map_err(|error| match error {
            StageError::Unsupported(_) => decline("memory"),
            error => error,
        })?;
        let credential = key.filter(|_| !model.equals_ascii(b"subModel"));
        Ok((summary, credential))
    })();
    if hypa_v2 {
        let setting = |name: &str, default| -> Result<f64, StageError> {
            Ok(if db[name].is_null() { default } else {
                stored_scalar(&db[name], budget)?.stored_number(budget)?.unwrap_or(f64::NAN)
            })
        };
        let config = HypaV2Config {
            max_response: stored_scalar(&db["maxResponse"], budget)?.stored_number(budget)?
                .filter(|value| value.is_finite()).unwrap_or(500.0),
            allocated_tokens: setting("hypaAllocatedTokens", 3000.0)?,
            chunk_size: setting("hypaChunkSize", 3000.0)?,
        };
        let stored = snapshot.history.conversation.get("hypaV2Data").map(|value| ir_value(value, 0, budget)).transpose()?;
        let local = full_history_local_embedding(snapshot, db);
        let dependency = if local { Dependency::LocalEmbedding } else { Dependency::Embedding };
        let retrieval = route_retrieval(db, local, cut.clone(), dependency, cache, false, budget)?;
        let policy = HypaV2::new(config, stored, tokens, retrieval, QualifiedSummary(summary));
        return Ok(Box::new(V2Stage { policy, cut }));
    }
    let names = names(snapshot, db, budget).map_err(|_| invalid("response-marker"))?;
    let limit = if db["maxSupaChunkSize"].is_null() { 1200.0 } else {
        super::prepare::stored_scalar(&db["maxSupaChunkSize"], budget)?.stored_number(budget)?.unwrap_or(f64::NAN)
    };
    let as_hyper = truth(&db["hypaMemory"]);
    let config = SupaMemoryConfig { as_hyper, remove_punctuation: db["removePunctuationHypa"].is_null() || truth(&db["removePunctuationHypa"]),
        max_chunk_size: limit, char_name: Text::from_str(&names.character_name, budget)?,
        user_name: Text::from_str(&names.user_name, budget)? };
    let stored = stored_scalar(&snapshot.history.conversation["supaMemoryData"], budget)?
        .stored_text(budget)?.map(Ir::Text);
    let local = as_hyper && full_history_local_embedding(snapshot, db);
    let supported = local || (as_hyper && remote_embedding(db).is_some());
    let dependency = if local { Dependency::LocalEmbedding } else { Dependency::Embedding };
    let inner = route_retrieval(db, local, cut.clone(), dependency, cache, !supported, budget)?;
    let retrieval = LegacyRetrieval { inner, cut: cut.clone(), supported };
    Ok(Box::new(SupaStage { policy: SupaMemory::new(config, stored, tokens, retrieval, QualifiedSummary(summary)), cut }))
}
