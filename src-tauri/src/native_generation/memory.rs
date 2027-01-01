use super::{
    aux_request,
    cbs::HostCapture,
    inputs::{array, text, truth, LocalEmbedding, PreparationError, PreparationSnapshot},
    memory_http::Operation,
    memory_retrieval::PolicyRetrieval,
    ollama_transport::{CapturedOllamaConfig, Think, ThinkLevel},
    paid_memory::{Keeper, PaidMemory},
    preparation_effects::now_ms,
    prepare::{ir_value, names, stored_scalar},
    provider_http::DiagnosticSecrets,
    rng::{Dependency, DependencyCut, SharedRng},
    scripts::SharedText,
    tool_entries::{self, ToolUse},
};
use risunest_ir::{
    stage::{HostReply, HostRequest, MemoryInput, MemoryOutput, MemoryStage, StageError, Step, TokenCounter},
    Budget, OwnedVec, Text, Value as Ir,
};
use risunest_memory::{
    hanurai::{Hanurai, HanuraiConfig, Retrieval, RetrievalOutput},
    hypa_v1::EmbeddingTarget,
    hypa_v2::{HypaV2, HypaV2Config, SummaryOutput, SummaryService},
    hypa_v3::{HypaV3, HypaV3Config, HypaV3PreparedHistory, TaskLimits},
    record::UNREADABLE_RECORD,
    summary::Summary,
    supa::{SupaMemory, SupaMemoryConfig, LEGACY_QUERY_MEMO},
};
use crate::persistent_store::{commands::hypa::native_cache::NativeCache, generation::MemoryTime};
use risunest_providers::embeddings::CapturedConfig;
use serde_json::Value;
use std::{borrow::Cow, sync::{Arc, OnceLock}};

pub(super) fn active(snapshot: &PreparationSnapshot, db: &Value) -> bool {
    truth(&snapshot.history.character["supaMemory"]) && ((!db["supaModelType"].is_null() && db["supaModelType"] != "none")
        || truth(&db["hanuraiEnable"]) || truth(&db["hypav2"]) || truth(&db["hypaV3"]))
}

/// Even a streaming send may run a buffered summary's after-request hook before the commit.
pub(super) fn summary_page_calls(snapshot: &PreparationSnapshot) -> bool {
    let db = &snapshot.root;
    active(snapshot, db) && !hanurai_active(snapshot)
        && (hypa_v3_active(snapshot, db) || db["supaModelType"] == "subModel")
        && (snapshot.host.as_ref().is_some_and(HostCapture::needs_aux_exchange)
            || tool_entries::offered(ToolUse::Memory, snapshot))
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

/// The page's model for `hypaModel || 'MiniLM'`. A stored list or object holds no name.
pub(super) fn local_model(db: &Value) -> Option<&str> {
    match &db["hypaModel"] {
        Value::Array(_) | Value::Object(_) => Some("MiniLM"),
        model if !truth(model) => Some("MiniLM"),
        model => model.as_str().filter(|name| is_local_model(name)),
    }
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

/// Whether the send needs no complete list of its messages: the other memory modes work on one.
pub(super) fn pages(snapshot: &PreparationSnapshot, db: &Value) -> bool { !active(snapshot, db) || hypa_v3_active(snapshot, db) }

pub(super) fn legacy_hypa_active(snapshot: &PreparationSnapshot, db: &Value) -> bool {
    active(snapshot, db) && !truth(&db["hanuraiEnable"]) && !truth(&db["hypav2"]) && !truth(&db["hypaV3"])
        && truth(&db["hypaMemory"])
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
    /// The limits of the experimental mode's summary requests. A model of the page serves them one at a time.
    fn summary_limits(&self) -> Option<TaskLimits> {
        self.sub_model().then(|| TaskLimits { per_minute: self.number("summarizationRequestsPerMinute", 20.0),
            concurrent: self.number("summarizationMaxConcurrent", 1.0) })
    }
    fn embedding_limits(&self) -> TaskLimits {
        TaskLimits { per_minute: self.number("embeddingRequestsPerMinute", 100.0), concurrent: self.number("embeddingMaxConcurrent", 1.0) }
    }
    fn experimental(&self) -> bool { self.boolean("useExperimentalImpl") }
    fn query_chat_count(&self) -> f64 { self.number("queryChatCount", 3.0) }
    fn preserve_orphaned_memory(&self) -> bool { self.boolean("preserveOrphanedMemory") }
    fn boolean(&self, field: &str) -> bool { self.settings[field].as_bool().unwrap_or(false) }
    fn text(&self, field: &str, default: &'a str) -> &'a str { self.settings[field].as_str().unwrap_or(default) }
    /// The auxiliary model, or a chat model that runs in the page.
    fn summary_model(&self) -> &'a str { self.text("summarizationModel", "subModel") }
    fn sub_model(&self) -> bool { self.summary_model() == "subModel" }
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

/// What a user Stop does to the embeddings the page makes for the memory policy, or `None` when the policy asks for none.
pub(super) fn local_embedding(snapshot: &PreparationSnapshot, db: &Value) -> Option<LocalEmbedding> {
    local_model(db)?;
    if hypa_v3_active(snapshot, db) {
        return V3Preset::selected(db).is_some_and(|preset| preset.similarity_ratio() > 0.0).then_some(LocalEmbedding::InterruptOnStop);
    }
    (hanurai_active(snapshot) || hypa_v2_active(snapshot) || legacy_hypa_active(snapshot, db)).then_some(LocalEmbedding::FinishOnStop)
}

fn experimental_preset<'a>(snapshot: &PreparationSnapshot, db: &'a Value) -> Option<V3Preset<'a>> {
    V3Preset::selected(db).filter(|preset| preset.experimental() && hypa_v3_active(snapshot, db))
}

/// The queue starts another task while the integer count is below the configured rate.
fn tasks_per_minute(limits: TaskLimits) -> usize { limits.per_minute.ceil() as usize }

pub(super) fn experimental_summary_rate(snapshot: &PreparationSnapshot, db: &Value) -> Option<usize> {
    experimental_summary_limits(snapshot, db).map(|(per_minute, _)| per_minute)
}

/// How many summaries start in a minute and how many are open at the same time.
pub(super) fn experimental_summary_limits(snapshot: &PreparationSnapshot, db: &Value) -> Option<(usize, usize)> {
    let limits = experimental_preset(snapshot, db)?.summary_limits()?;
    Some((tasks_per_minute(limits), limits.concurrent.ceil() as usize))
}

pub(super) fn experimental_embedding_rate(snapshot: &PreparationSnapshot, db: &Value) -> Option<usize> {
    experimental_preset(snapshot, db).map(|preset| tasks_per_minute(preset.embedding_limits()))
}

pub(super) fn experimental_hypa_v3(db: &Value) -> bool {
    V3Preset::selected(db).is_some_and(|preset| preset.experimental())
}

pub(super) fn hypa_v3_window_parameters(snapshot: &PreparationSnapshot, db: &Value) -> Option<(f64, bool)> {
    if !hypa_v3_active(snapshot, db) { return None; }
    V3Preset::selected(db).map(|preset| (preset.query_chat_count(), preset.preserve_orphaned_memory()))
}

/// The history was read for the memory mode of the reservation. Another mode chosen since then needs other messages.
pub(super) fn admit_history(snapshot: &PreparationSnapshot, db: &Value) -> Result<(), PreparationError> {
    if snapshot.history.paged_default() {
        return if snapshot.history.offset() == 0 || pages(snapshot, db) { Ok(()) } else { Err(PreparationError::Invalid("memory-history-window".into())) };
    }
    let (window, summary_window) = (snapshot.history.window.is_some(), snapshot.hypa_v3_window.is_some());
    let suits = if hypa_v3_active(snapshot, db) { window == summary_window } else { !summary_window && !(window && active(snapshot, db)) };
    if suits { Ok(()) } else { Err(PreparationError::Invalid("memory-history-window".into())) }
}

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

/// Whether the page serves the summaries: DistilBART's, or those of a chat model HypaV3 runs there.
pub(super) fn local_summary(snapshot: &PreparationSnapshot, db: &Value) -> bool {
    if !active(snapshot, db) || hanurai_active(snapshot) { return false; }
    let local = if hypa_v3_active(snapshot, db) { V3Preset::selected(db).is_some_and(|preset| !preset.sub_model()) }
        else { db["supaModelType"] == "distilbart" };
    local && snapshot.host.as_ref().is_some_and(|host| host.local_distil_bart)
}

fn qualify(snapshot: &PreparationSnapshot, db: &Value, model_type: &Text) -> Result<(), StageError> {
    // Legacy completions uses globalFetch without any requestChatData hooks, and the page runs the local models.
    if !model_type.equals_ascii(b"subModel") { return Ok(()); }
    aux_request::resolve_summary(snapshot, db, "")
        .map(drop).map_err(|error| match error {
            PreparationError::Unsupported(name) => StageError::Unsupported(Cow::Owned(name)),
            PreparationError::Invalid(field) => StageError::Invalid(Cow::Owned(field)),
            _ => invalid("memory-config"),
        })
}

pub(super) fn hypa_v3_summary_needs_history(snapshot: &PreparationSnapshot, db: &Value) -> bool {
    hypa_v3_active(snapshot, db)
        && V3Preset::selected(db).is_some_and(|preset| preset.sub_model())
        && aux_request::summary_uses_schema_cbs(snapshot, db)
}

fn scalar_text(value: &Value, budget: &Budget) -> Result<Text, StageError> {
    let value = stored_scalar(value, budget)?;
    Ok(value.stored_text(budget)?.unwrap_or(Text::from_str("", budget)?))
}

/// The summary policy of an active memory other than HanuraiMemory, from the stored settings, whether or not the send
/// reaches its summary threshold.
pub(super) fn admit_summary(snapshot: &PreparationSnapshot, db: &Value, budget: &Budget) -> Result<(), StageError> {
    if !active(snapshot, db) || hanurai_active(snapshot) { return Ok(()); }
    let model = if hypa_v3_active(snapshot, db) {
        // The run reports a missing preset.
        let Some(preset) = V3Preset::selected(db) else { return Ok(()); };
        Text::from_str(preset.summary_model(), budget)?
    } else { scalar_text(&db["supaModelType"], budget)? };
    qualify(snapshot, db, &model)
}

/// Preparation of an unused summary adapter is allowed to fail without declining a send.
struct QualifiedSummary {
    adapter: Result<(Summary<SharedText>, Option<Text>), StageError>,
    paid: Option<Arc<PaidMemory>>,
    /// The request plans allow several summaries to be open at the same time.
    together: bool,
}

const SUMMARY_FAILURE_MESSAGE: &str = "Memory summary request failed.";
impl QualifiedSummary {
    fn ready(&mut self) -> Result<&mut (Summary<SharedText>, Option<Text>), StageError> {
        self.adapter.as_mut().map_err(|error| error.clone())
    }
}
impl SummaryService for QualifiedSummary {
    fn summarize(&mut self, text: Text, budget: &Budget) -> Result<Step<SummaryOutput>, StageError> {
        self.ready()?.0.summarize(text, budget)
    }
    fn runs_together(&self) -> bool { self.together && self.adapter.as_ref().is_ok_and(|(summary, _)| summary.runs_together()) }
    fn summarize_all(&mut self, texts: Vec<Text>, budget: &Budget) -> Result<Step<SummaryOutput>, StageError> {
        self.ready()?.0.summarize_all(texts, budget)
    }
    fn summarize_staged(&mut self, inputs: &mut dyn Iterator<Item = Result<Text, StageError>>,
        writer: Box<dyn risunest_ir::history::PreparedBatchWriter>, budget: &Budget) -> Result<Step<SummaryOutput>, StageError> {
        self.ready()?.0.summarize_staged(inputs, writer, budget)
    }
    fn following(&mut self) -> Result<Step<SummaryOutput>, StageError> { self.ready()?.0.following() }
    fn resume(&mut self, reply: HostReply, budget: &Budget) -> Result<Step<SummaryOutput>, StageError> {
        let paid = self.paid.clone();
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
                if let Some(paid) = paid { paid.receive(); }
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
    keeper: Keeper,
}
impl<T: TokenCounter + Send, R: Retrieval + Send> SupaStage<T, R> {
    fn step(&self, step: Result<Step<MemoryOutput>, StageError>, budget: &Budget) -> Result<Step<MemoryOutput>, StageError> {
        self.keeper.keep(&step, || self.policy.paid(budget));
        let step = step?;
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
        self.step(step, budget)
    }
    fn resume(&mut self, reply: HostReply, budget: &Budget) -> Result<Step<MemoryOutput>, StageError> {
        self.cut.resumed();
        let step = self.policy.resume(reply, budget);
        self.step(step, budget)
    }
}

const MISSING_PRESET: &str = "hypa-v3-preset";

/// What the user reads when the memory policy itself cannot continue.
pub(super) fn diagnostic(name: &str) -> Option<&'static str> {
    Some(match name {
        LEGACY_QUERY_MEMO => "Legacy Hypa could not form the embedding query because a chat ID was not text.",
        UNREADABLE_RECORD => "The saved memory of this chat could not be read.",
        MISSING_PRESET => "Preset not found. Please select a valid preset.",
        _ => return None,
    })
}

struct V3Stage<T, R> {
    policy: HypaV3<T, R, QualifiedSummary, SharedRng>,
    cut: DependencyCut,
    keeper: Keeper,
}

impl<T: TokenCounter + Send, R: Retrieval + Send> V3Stage<T, R> {
    fn step(&self, step: Result<Step<MemoryOutput>, StageError>, budget: &Budget) -> Result<Step<MemoryOutput>, StageError> {
        self.keeper.keep(&step, || self.policy.paid(budget));
        match &step {
            Ok(Step::NeedsHost(HostRequest::Llm(_) | HostRequest::LlmBatch(_) | HostRequest::LlmStagedBatch(_)
                | HostRequest::LlmNext | HostRequest::LocalChat { .. })) => self.cut.wait_for_v3_summary(self.policy.queued_summaries()),
            Ok(Step::NeedsHost(HostRequest::Embed(_) | HostRequest::Http(_))) => match self.policy.queued_embeddings() {
                Some(queued) => self.cut.wait_for_v3_embedding(queued),
                // No limit counts the standard mode's requests or the groups of a contextual model.
                None => self.cut.finish_v3(),
            },
            Ok(Step::NeedsHost(_)) => {}
            _ => self.cut.finish_v3(),
        }
        step
    }
}

impl<T: TokenCounter + Send, R: Retrieval + Send> MemoryStage for V3Stage<T, R> {
    fn summary_boundary(&self) -> Option<usize> { self.policy.summary_boundary() }

    fn select_paged_boundary(&mut self, budget: &Budget) -> Result<Option<usize>, StageError> { self.policy.select_paged_boundary(budget) }

    fn run_paged(&mut self, source: Arc<dyn risunest_ir::history::PreparedHistory>, current_tokens: f64,
        max_context: f64, history_start_index: usize, budget: &Budget) -> Result<Step<MemoryOutput>, StageError> {
        let step = self.policy.run_paged(source, current_tokens, max_context, history_start_index, budget);
        self.step(step, budget)
    }

    fn run_with_history(&mut self, input: MemoryInput, raw_memos: OwnedVec<(usize, Ir)>, history_start_index: usize, budget: &Budget)
        -> Result<Step<MemoryOutput>, StageError> {
        let step = self.policy.run_with_history(input, raw_memos, history_start_index, budget);
        self.step(step, budget)
    }

    fn run(&mut self, input: MemoryInput, budget: &Budget) -> Result<Step<MemoryOutput>, StageError> {
        self.run_with_memos(input, OwnedVec::new(budget)?, budget)
    }

    fn run_with_memos(&mut self, input: MemoryInput, raw_memos: OwnedVec<(usize, Ir)>, budget: &Budget)
        -> Result<Step<MemoryOutput>, StageError> {
        let step = self.policy.run_with_memos(input, raw_memos, budget);
        self.step(step, budget)
    }

    fn resume(&mut self, reply: HostReply, budget: &Budget) -> Result<Step<MemoryOutput>, StageError> {
        self.cut.resumed();
        let step = self.policy.resume(reply, budget);
        self.step(step, budget)
    }
}

/// A failed embedding request's message without the key it may repeat.
pub(super) fn shown_failure(credential: Option<&Text>, message: &[u16], budget: &Budget) -> StageError {
    let shown = DiagnosticSecrets::for_credential(credential.and_then(Text::as_unicode), budget)
        .and_then(|secrets| secrets.shown_units(message, budget));
    StageError::Host(shown.unwrap_or_else(|_| "Memory embedding request failed.".encode_utf16().collect()))
}

enum Searched<R> {
    By(R),
    /// HypaV3 without a similarity share and SupaMemory without legacy Hypa never search.
    Never,
    /// Neither the page nor a service has the stored model name, which fails the first search.
    UnknownModel,
}

struct RouteRetrieval<R> {
    inner: Searched<R>,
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

    /// One call of the policy. `empty` answers it where nothing is searched.
    fn search(&mut self, texts: bool, empty: RetrievalOutput, budget: &Budget,
        call: impl FnOnce(&mut R) -> Result<Step<RetrievalOutput>, StageError>) -> Result<Step<RetrievalOutput>, StageError> {
        if texts { self.cut.start(); }
        let step = match &mut self.inner {
            Searched::By(inner) => call(inner),
            Searched::UnknownModel if texts => Err(unknown_model()),
            Searched::Never | Searched::UnknownModel => return Ok(Step::Done(empty)),
        };
        self.accept(step, budget)
    }

    fn searcher(&self) -> Option<&R> { match &self.inner { Searched::By(inner) => Some(inner), _ => None } }
}

impl<R: Retrieval> Retrieval for RouteRetrieval<R> {
    fn is_contextual_summary(&self) -> bool { self.searcher().is_some_and(Retrieval::is_contextual_summary) }
    fn document_order(&self) -> Option<&[usize]> { self.searcher().and_then(Retrieval::document_order) }
    fn queued_embeddings(&self) -> Option<usize> { self.searcher().and_then(Retrieval::queued_embeddings) }

    fn prepare_queries(&mut self, queries: Vec<Text>, budget: &Budget) -> Result<Step<RetrievalOutput>, StageError> {
        self.search(!queries.is_empty(), RetrievalOutput::Prepared, budget, |inner| inner.prepare_queries(queries, budget))
    }

    fn prepare_groups(&mut self, documents: Vec<Text>, group_lengths: &[usize], budget: &Budget)
        -> Result<Step<RetrievalOutput>, StageError>
    {
        self.search(!documents.is_empty(), RetrievalOutput::Prepared, budget, |inner| inner.prepare_groups(documents, group_lengths, budget))
    }

    fn prepare(&mut self, documents: Vec<Text>, budget: &Budget) -> Result<Step<RetrievalOutput>, StageError> {
        self.search(!documents.is_empty(), RetrievalOutput::Prepared, budget, |inner| inner.prepare(documents, budget))
    }

    fn query(&mut self, query: Text, budget: &Budget) -> Result<Step<RetrievalOutput>, StageError> {
        self.search(true, RetrievalOutput::Scored(Vec::new()), budget, |inner| inner.query(query, budget))
    }

    fn resume(&mut self, reply: HostReply, budget: &Budget) -> Result<Step<RetrievalOutput>, StageError> {
        self.cut.resumed();
        let Searched::By(inner) = &mut self.inner else { return Err(invalid("resume")); };
        let step = inner.resume(reply, budget);
        self.accept(step, budget)
    }
}

struct LegacyRetrieval<R> {
    inner: R,
    cut: DependencyCut,
}

impl<R> LegacyRetrieval<R> {
    fn step(&self, result: Result<Step<RetrievalOutput>, StageError>) -> Result<Step<RetrievalOutput>, StageError> {
        if matches!(&result, Err(StageError::Host(_))) { self.cut.wait(Dependency::StoppableEmbeddingFailure); }
        result
    }
}

impl<R: Retrieval> Retrieval for LegacyRetrieval<R> {
    fn prepare(&mut self, documents: Vec<Text>, budget: &Budget) -> Result<Step<RetrievalOutput>, StageError> {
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
    let retrieval = route_retrieval(db, cut, stop_dependency(db), cache, false, budget)?;
    Ok(Box::new(Hanurai::new(config, tokens, retrieval)))
}

/// The wait of a mode whose embeddings of the page finish after a user Stop.
fn stop_dependency(db: &Value) -> Dependency {
    if local_model(db).is_some() { Dependency::LocalEmbedding } else { Dependency::Embedding }
}

fn unknown_model() -> StageError { StageError::Host("Unsupported embedding model.".encode_utf16().collect()) }

pub(super) fn embedding_config(db: &Value, local: bool, budget: &Budget)
    -> Result<(EmbeddingTarget, impl Fn(&Budget) -> Result<CapturedConfig, risunest_providers::embeddings::Failure> + Send + 'static, Option<Text>), StageError> {
    let model = if local { local_model(db) } else { remote_embedding(db) }.ok_or_else(unknown_model)?;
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
    let target = if local { target.for_local_model() } else { target };
    let capture = move |budget: &Budget| {
        let key = request_key.as_ref();
        if voyage { return CapturedConfig::voyage(key, budget); }
        CapturedConfig::capture(model_name.as_ref(), if custom { key } else { None }, None, if custom { None } else { key }, budget)
    };
    Ok((target, capture, credential))
}

fn route_retrieval(db: &Value, cut: DependencyCut, dependency: Dependency, cache: Option<(&Operation, NativeCache)>,
    unsearched: bool, budget: &Budget) -> Result<impl Retrieval + Send + 'static, StageError>
{
    let local = local_model(db).is_some();
    if unsearched { return Ok(RouteRetrieval { inner: Searched::Never, cut, dependency, credential: None }); }
    if !local && remote_embedding(db).is_none() {
        return Ok(RouteRetrieval { inner: Searched::UnknownModel, cut, dependency, credential: None });
    }
    let (operation, cache) = cache.ok_or_else(|| invalid("memory-cache"))?;
    let (target, capture, credential) = embedding_config(db, local, budget)?;
    let target = if matches!(dependency, Dependency::HypaV3Embedding) {
        // A model of the page takes ten texts at a time and a service fifty.
        if experimental_hypa_v3(db) { target.for_experimental_summary(if local { 10 } else { 50 }) } else { target.for_summary_chunks() }
    } else { target };
    // Use short cache segments for document batches on both desktop and mobile.
    const CACHE_BATCH: usize = 64;
    let inner = PolicyRetrieval::new(target, cache, capture, CACHE_BATCH, operation, local)?;
    Ok(RouteRetrieval { inner: Searched::By(inner), cut, dependency, credential })
}

/// The retrieval of one trigger similarity search, built as Hanurai builds its `new HypaProcesser()`.
pub(super) fn search_retrieval(db: &Value, cut: DependencyCut, dependency: Dependency,
    cache: Option<(&Operation, NativeCache)>, budget: &Budget) -> Result<impl Retrieval + Send + 'static, StageError> {
    route_retrieval(db, cut, dependency, cache, false, budget)
}

struct V2Stage<T, R> {
    policy: HypaV2<T, R, QualifiedSummary>,
    cut: DependencyCut,
    keeper: Keeper,
}

impl<T: TokenCounter + Send, R: Retrieval + Send> V2Stage<T, R> {
    fn accept(&self, step: Result<Step<MemoryOutput>, StageError>, budget: &Budget) -> Result<Step<MemoryOutput>, StageError> {
        self.keeper.keep(&step, || self.policy.paid(budget));
        let step = step?;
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
        self.accept(step, budget)
    }

    fn resume(&mut self, reply: HostReply, budget: &Budget) -> Result<Step<MemoryOutput>, StageError> {
        if self.cut.pending(Dependency::Summary) { self.cut.resumed(); }
        let step = self.policy.resume(reply, budget);
        self.accept(step, budget)
    }
}

struct NoMemory;
impl MemoryStage for NoMemory {
    fn run(&mut self, _: MemoryInput, _: &Budget) -> Result<Step<MemoryOutput>, StageError> { Err(invalid("memory")) }
    fn resume(&mut self, _: HostReply, _: &Budget) -> Result<Step<MemoryOutput>, StageError> { Err(invalid("resume")) }
}

type Stage = Box<dyn MemoryStage + Send>;

/// Notes when the memory began and how long it took.
struct TimedStage { stage: Stage, started_at: Option<u64>, time: Arc<OnceLock<MemoryTime>> }

pub(super) fn timed(stage: Stage, time: Arc<OnceLock<MemoryTime>>) -> Stage { Box::new(TimedStage { stage, started_at: None, time }) }

impl TimedStage {
    fn step(&mut self, run: impl FnOnce(&mut Stage) -> Result<Step<MemoryOutput>, StageError>) -> Result<Step<MemoryOutput>, StageError> {
        let started_at = *self.started_at.get_or_insert_with(now_ms);
        let step = run(&mut self.stage);
        if matches!(step, Ok(Step::Done(_))) { let _ = self.time.set(MemoryTime::Ran { started_at, spent: now_ms().saturating_sub(started_at) }); }
        step
    }
}

impl MemoryStage for TimedStage {
    fn summary_boundary(&self) -> Option<usize> { self.stage.summary_boundary() }

    fn select_paged_boundary(&mut self, budget: &Budget) -> Result<Option<usize>, StageError> { self.stage.select_paged_boundary(budget) }

    fn run(&mut self, input: MemoryInput, budget: &Budget) -> Result<Step<MemoryOutput>, StageError> {
        self.step(|stage| stage.run(input, budget))
    }

    fn run_with_memos(&mut self, input: MemoryInput, raw_memos: OwnedVec<(usize, Ir)>, budget: &Budget)
        -> Result<Step<MemoryOutput>, StageError> {
        self.step(|stage| stage.run_with_memos(input, raw_memos, budget))
    }

    fn run_with_history(&mut self, input: MemoryInput, raw_memos: OwnedVec<(usize, Ir)>, history_start_index: usize, budget: &Budget)
        -> Result<Step<MemoryOutput>, StageError> {
        self.step(|stage| stage.run_with_history(input, raw_memos, history_start_index, budget))
    }

    fn run_paged(&mut self, source: Arc<dyn risunest_ir::history::PreparedHistory>, current_tokens: f64,
        max_context: f64, history_start_index: usize, budget: &Budget) -> Result<Step<MemoryOutput>, StageError> {
        self.step(|stage| stage.run_paged(source, current_tokens, max_context, history_start_index, budget))
    }

    fn resume(&mut self, reply: HostReply, budget: &Budget) -> Result<Step<MemoryOutput>, StageError> {
        self.step(|stage| stage.resume(reply, budget))
    }
}

pub(super) fn stage<T: TokenCounter + Send + 'static>(snapshot: &PreparationSnapshot, db: &Value,
    tokens: T, processor: SharedText, runtime: (DependencyCut, SharedRng), paid: Option<Arc<PaidMemory>>, cache: Option<(&Operation, NativeCache)>,
    budget: &Budget)
    -> Result<Stage, StageError>
{
    if !active(snapshot, db) { return Ok(Box::new(NoMemory)); }
    let (cut, rng) = runtime;
    let keeper = |fields: &[&'static str]| Keeper::new(paid, &snapshot.history.conversation, fields);
    if hanurai_active(snapshot) {
        return hanurai_stage(snapshot, db, tokens, cut, cache, budget);
    }
    if hypa_v3_active(snapshot, db) {
        let preset = V3Preset::selected(db).ok_or_else(|| invalid(MISSING_PRESET))?;
        let summary = (|| {
            let model = Text::from_str(preset.summary_model(), budget)?;
            qualify(snapshot, db, &model)?;
            let prompt = Text::from_str(preset.prompt(), budget)?;
            Ok((Summary::hypa_v3(&model, &prompt, processor, budget)?, None))
        })();
        let similar_memory_ratio = preset.similarity_ratio();
        let retrieval = route_retrieval(db, cut.clone(), Dependency::HypaV3Embedding, cache, similar_memory_ratio <= 0.0, budget)?;
        let use_experimental_impl = preset.experimental();
        // Both loops compare whole message counts with these settings, so a fraction completes the message it reaches in
        // a batch and drops out of the minimum. A batch needs at least one message to make progress.
        const MAX_COUNT: f64 = 9_007_199_254_740_991.0;
        let max_chats_per_summary = preset.number("maxChatsPerSummary", 6.0).ceil().clamp(1.0, MAX_COUNT);
        let query_chat_count = preset.query_chat_count().floor().clamp(0.0, MAX_COUNT);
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
            summary_limits: preset.summary_limits(),
            embedding_limits: Some(preset.embedding_limits()),
            contextual_embedding: retrieval.is_contextual_summary(),
            prepared: snapshot.hypa_v3_window.as_ref().map(|window| {
                let effective_memos = window.effective_memos.iter().map(|memo| Text::from_str(memo, budget))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok::<_, StageError>(match &window.boundary_memo {
                    // Prompt assembly supplies the actual index after the greeting via run_with_history.
                    Some(memo) => HypaV3PreparedHistory::Boundary {
                        boundary_memo: Text::from_str(memo, budget)?, effective_memos, history_start_index: 0,
                    },
                    None => HypaV3PreparedHistory::Window { effective_memos, greeting: window.greeting },
                })
            }).transpose()?,
        };
        let stored = snapshot.history.conversation.get("hypaV3Data").map(|value| ir_value(value, 0, budget)).transpose()?;
        let keeper = keeper(&["hypaV3Data"]);
        // Stored CBS in a schema or a template renders from the prompt in progress, which serves one request at a time.
        let together = !aux_request::summary_uses_schema_cbs(snapshot, db);
        let policy = HypaV3::new(config, stored, tokens, retrieval, QualifiedSummary { adapter: summary, paid: keeper.slot(), together }, rng);
        let policy = match snapshot.history.lua_history.as_ref().and_then(|source| source.memo_index()) {
            Some(index) => policy.with_paged_index(index),
            None => policy,
        };
        return Ok(Box::new(V3Stage { policy, cut, keeper }));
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
            else { Summary::supa(&model, &prompt, key.as_ref(), processor, budget) }?;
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
        let retrieval = route_retrieval(db, cut.clone(), stop_dependency(db), cache, false, budget)?;
        let keeper = keeper(&["hypaV2Data"]);
        let policy = HypaV2::new(config, stored, tokens, retrieval, QualifiedSummary { adapter: summary, paid: keeper.slot(), together: false });
        return Ok(Box::new(V2Stage { policy, cut, keeper }));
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
    let inner = route_retrieval(db, cut.clone(), stop_dependency(db), cache, !as_hyper, budget)?;
    let retrieval = LegacyRetrieval { inner, cut: cut.clone() };
    let keeper = keeper(&["supaMemoryData", "lastMemory"]);
    let policy = SupaMemory::new(config, stored, tokens, retrieval, QualifiedSummary { adapter: summary, paid: keeper.slot(), together: false });
    Ok(Box::new(SupaStage { policy, cut, keeper }))
}
