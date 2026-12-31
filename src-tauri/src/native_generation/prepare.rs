use super::aux_request::BannedScripts;
use super::cbs::{Draws, HostCapture, LuaSeed};
use super::inputs::{array, effective_settings, selected_persona, truth, LocalEmbedding, PreparationError, PreparationSnapshot};
use super::preparation_effects::{preparation_variables_with_view, saved_text, selected_persona_id, stored, PreparedVariablePlan, RecordUnit};
use super::modules::Evaluation;
use super::{memory_http::Operation, paid_memory::PaidMemory, rng::Dependency};
use crate::persistent_store::commands::hypa::native_cache::NativeCache;
use super::profile::{self, Profile, SendTarget};
use crate::native_tokenizer::{GenerationCountError, GenerationCounter};
use super::scripts::{edit_output_scripts, edit_process_scripts, ProcessEmotions, RouteScripts, SharedText};
use risunest_ir::chat::PromptMessage;
use risunest_ir::stage::{
    Effect, HostReply, HostRequest, MemoryStage, SimilaritySearch, StageError, Step, TextProcessor, TokenCounter, TokenInput,
};
use risunest_ir::{Budget, Limits, OwnedVec, Text, Value as Ir};
use risunest_memory::supa::LEGACY_QUERY_MEMO;
use risunest_prompt::accounting::{message_accounting, MessageAccounting};
use risunest_prompt::machine::{PromptFailure, PromptInput, PromptMachine, PromptOutcome, PromptOutput, PromptPolicy, PromptStages, TriggerWait};
use risunest_records::{preset::Preset, root::Root, settings::Settings};
use risunest_tokenizer::counter::google::{Answer, GoogleCloud};
use serde::Serialize;
use serde_json::{json, Number, Value};
use std::borrow::Cow;
use std::collections::VecDeque;
use std::sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex, PoisonError};
use super::{cbs, emotion, igp, lore, lua_admission, lua_models, memory, request_triggers, rng, scripts, tool_entries, trigger_similarity, triggers};
#[cfg(test)]
use super::{commands, ollama_decode, owner_response};

mod admission;
mod response_admission;
mod lowering;
mod tokens;
mod schema;
mod machine;
mod stored_rows;

pub(crate) use admission::*;
pub(crate) use response_admission::*;
pub(crate) use stored_rows::{cbs_stored_rows, has_message_cbs, names_stored_rows};
pub(super) use lowering::*;
pub(super) use tokens::*;
pub(super) use schema::*;
pub(super) use machine::*;

// One send's stored records; the store already bounds the bytes of the history.
pub(crate) const PREPARATION_LIMITS: Limits = Limits { max_owned_bytes: 1 << 30, max_json_bytes: 1 << 26, max_text_units: 1 << 26,
    max_values: 1 << 26, max_depth: 128, max_work: usize::MAX / 4 };

fn memory_failure(error: &StageError) -> Option<PreparationError> {
    let StageError::Invalid(name) = error else { return None };
    super::memory::diagnostic(name).map(|message| PreparationError::Memory(message.into()))
}

// The interaction writes a fresh counter when the stored container is malformed.
pub(crate) fn next_statics(root: &Value) -> Result<Value, PreparationError> {
    let Some(statics) = root.get("statics").and_then(Value::as_object) else {
        return Ok(json!({"messages": 1, "imports": 0}));
    };
    let error = |_| PreparationError::Invalid("statics.messages".into());
    let budget = Budget::new(PREPARATION_LIMITS, Arc::new(AtomicBool::new(false))).map_err(error)?;
    let count = stored_scalar(statics.get("messages").unwrap_or(&Value::Null), &budget)
        .and_then(|stored| stored.stored_number(&budget)).map_err(error)?
        .filter(|count| count.is_finite()).unwrap_or(0.0);
    let mut next = statics.clone();
    next.insert("messages".into(), Value::Number(finite_metadata(count + 1.0, "statics.messages")?));
    Ok(Value::Object(next))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct PreparedMessage {
    pub role: String,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PreparedOllamaTurn {
    pub messages: Vec<PreparedMessage>,
    #[serde(skip)]
    pub(super) before_request: Option<Vec<PromptMessage>>,
    #[serde(skip)]
    pub(super) request_triggers: bool,
    #[serde(skip)]
    pub(super) buffered_messages: Option<Vec<PromptMessage>>,
    #[serde(skip)]
    pub(super) ollama_format: Option<risunest_providers::common::reformat::MessageFormat>,
    #[serde(skip)]
    pub(super) bias: Vec<(Text, f64)>,
    #[serde(skip)]
    pub(super) bias_tokens: super::novelai_transport::BiasTokens,
    #[serde(skip)]
    pub(super) chat_bias: Vec<(Text, f64)>,
    #[serde(skip)]
    pub(super) deferred_chat_bias_error: Option<Box<super::owner::Diagnostic>>,
    #[serde(skip)]
    pub(super) deferred_novelai_bias_error: Option<Box<super::owner::Diagnostic>>,
    pub input_tokens: Number,
    pub output_tokens: Number,
    pub max_context: Number,
    /// None keeps the old marker. A present effect deletes it or writes its JSON value.
    pub last_memory: Option<Option<Value>>,
    pub character_name: String,
    pub user_name: String,
    /// The response row's `promptInfo` from the start of the send; `None` keeps `{}`.
    #[serde(skip)]
    pub(super) prompt_info: Option<Value>,
    /// The response row's `generationInfo.tokenBreakdown`.
    #[serde(skip)]
    pub(crate) token_breakdown: Option<Value>,
    /// The evaluated `db.localStopStrings` an Ooba or Mancer request sends; `None` sends `getStopStrings`.
    #[serde(skip)]
    pub(super) stop_strings: Option<Vec<Text>>,
    #[serde(skip)]
    pub(super) schema: Option<RequestSchema>,
    #[serde(skip)]
    pub(super) lua_edit_output: bool,
    /// The selection the send's tool owner lists from.
    #[serde(skip)]
    pub(super) tools: super::tool_entries::ToolSelection,
    #[serde(skip)]
    pub(super) banned: Arc<BannedScripts>,
}

#[cfg(test)]
impl PreparedOllamaTurn {
    pub(crate) fn buffered_messages(&self) -> Option<&[PromptMessage]> { self.buffered_messages.as_deref() }
}

/// What a preparation that did not fail sends: the request, or nothing when the start trigger set `stopSending`, after
/// which TS stores the trigger's writes and ends the send before Memory and the request.
#[derive(Debug)]
pub(crate) enum PreparedSend { Turn(PreparedOllamaTurn), Stopped }

impl PreparedSend {
    #[cfg(test)]
    pub(crate) fn turn(self) -> PreparedOllamaTurn {
        match self { Self::Turn(turn) => turn, Self::Stopped => panic!("the start trigger stopped the send") }
    }
}

#[derive(Debug)]
pub(crate) struct PreparationAttempt {
    pub result: Result<PreparedSend, PreparationError>,
    pub variables: PreparedVariablePlan,
    pub(super) preview_history: Option<risunest_ir::history::HistoryRef>,
    #[cfg(test)]
    pub(crate) process_emotions: Vec<String>,
    pub(super) stoppable_embedding_failure: bool,
    pub(super) dynamic_assets: bool,
}

pub(crate) fn admit_preview(snapshot: &PreparationSnapshot, body: bool) -> Result<Admission, PreparationError> {
    admit_route(snapshot, AdmissionStage::Preview { body })
}

/// Whether the page that captured the host state answers page calls.
fn page_calls(snapshot: &PreparationSnapshot) -> bool {
    snapshot.host.as_ref().is_some_and(|host| host.page_calls)
}

pub(super) struct OwnedStart { pub(super) names: Names, #[cfg_attr(not(test), allow(dead_code))] pub(super) budget: Budget, pub(super) progress: CoreYield }

fn start_owned_with(snapshot: &PreparationSnapshot, stage: AdmissionStage, draws: &Draws, paid: Option<Arc<PaidMemory>>, cache: Option<(&Operation, NativeCache)>, emotions: ProcessEmotions,
    evaluation: impl FnOnce() -> Result<(Budget, Evaluation), PreparationError>) -> Result<OwnedStart, PreparationError> { let _span = risunest_ir::span!("prep.start_owned");
    let db = effective_settings(snapshot)?;
    let targets = profile::send_targets(snapshot)?;
    let _part = risunest_ir::span!("prep.admit-records");
    let (scripts, _, banned) = admit(snapshot, &db, &targets, stage)?;
    drop(_part);
    let (budget, mut evaluation) = evaluation()?;
    let _part = risunest_ir::span!("prep.names-tools");
    let tools = super::tool_entries::admit(snapshot, &evaluation.modules, &targets, stage, &budget)?;
    let names = names(snapshot, &db, &budget)?;
    if stage.has_reply() { admit_output_scripts(snapshot, &db, &mut evaluation, &budget, OutputScope::Preflight)?; }
    let names = Names { prompt_info: prompt_info(&evaluation, &budget)?, tools, banned,
        request_triggers: super::request_triggers::active(snapshot, &evaluation),
        lua_edit_output: has_output_listener(snapshot, &evaluation), dynamic_assets: evaluation.dynamic_assets, ..names };
    drop(_part);
    let progress = match build_machine(snapshot, &db, &scripts, evaluation, &budget, draws, None, paid, cache, emotions) {
        Ok(core) => core.start(&budget), Err(raw) => CoreYield::Done(raw),
    };
    Ok(OwnedStart { names, budget, progress })
}

pub(super) fn start_owned(snapshot: &PreparationSnapshot, stage: AdmissionStage, operation: &Operation, cache: Option<NativeCache>, emotions: ProcessEmotions)
    -> Result<OwnedStart, PreparationError> {
    let budget = operation.budget();
    start_owned_with(snapshot, stage, &Draws::Fresh, Some(operation.paid_memory().clone()), cache.map(|cache| (operation, cache)), emotions, || {
        let evaluation = evaluation_with_budget(snapshot, budget).map_err(|error| preparation_error(error, &TokenizerFailure::default()))?;
        Ok((budget.clone(), evaluation))
    })
}

#[cfg(test)]
pub(crate) fn prepare_ollama_owned(snapshot: &PreparationSnapshot) -> PreparationAttempt {
    prepare_ollama_with(snapshot, &Draws::Fresh)
}

/// The owned run under `draws`, which the oracle comparisons pin.
#[cfg(test)]
pub(crate) fn prepare_ollama_with(snapshot: &PreparationSnapshot, draws: &Draws) -> PreparationAttempt {
    let emotions = ProcessEmotions::default();
    match start_owned_with(snapshot, AdmissionStage::Owned, draws, None, None, emotions.clone(), || evaluation(snapshot)) {
        Ok(OwnedStart { names, budget, progress }) => {
            let mut attempt = serve_to_completion(progress, snapshot, &budget).finish(snapshot, names, &budget, false);
            attempt.process_emotions = emotions.take();
            attempt
        }
        Err(error) => PreparationAttempt { result: Err(error), variables: PreparedVariablePlan::default(), preview_history: None, process_emotions: Vec::new(), stoppable_embedding_failure: false, dynamic_assets: false },
    }
}

pub(super) fn uses_local_stop_strings(targets: &[SendTarget<'_>]) -> bool {
    targets.iter().any(|target| matches!(target.profile, Profile::TextTemplate(profile::TextModel::Ooba | profile::TextModel::Mancer)))
}

// `db.localStopStrings.map((v) => risuChatParser(v.replace(/\\n/g, "\n")))`, which `requestOoba` and `requestOobaLegacy`
// send in place of `getStopStrings` when the stored list is truthy, evaluated with the run's CBS.
fn local_stop_strings(snapshot: &PreparationSnapshot, targets: &[SendTarget<'_>], text: Option<SharedText>, budget: &Budget)
    -> Result<Option<Vec<Text>>, PreparationError> { let _span = risunest_ir::span!("prepare.local_stop_strings");
    if !uses_local_stop_strings(targets) {
        return Ok(None);
    }
    let Some(entries) = profile::local_stop_strings(snapshot, budget)? else { return Ok(None) };
    let mut text = text.ok_or_else(|| PreparationError::Invalid("localStopStrings".into()))?;
    let context = risunest_ir::stage::TextContext::default();
    entries.iter().map(|entry| text.process(entry, &context, budget).map(|output| output.text)
        .map_err(|error| preparation_error(error, &TokenizerFailure::default()))).collect::<Result<_, _>>().map(Some)
}

// Only the active provider can fail its request, after its request hooks. Budget and cancellation failures remain immediate.
fn prepare_bias<T: Default>(result: Result<T, GenerationCountError>, defer: bool)
    -> Result<(T, Option<Box<super::owner::Diagnostic>>), PreparationError> {
    let (category, field) = match result {
        Ok(value) => return Ok((value, None)),
        Err(GenerationCountError::Tokenizer(code)) if defer => ("tokenizer", code),
        Err(GenerationCountError::Stage(StageError::Invalid(name))) if defer => ("invalid", name.into_owned()),
        Err(GenerationCountError::Stage(StageError::Unsupported(name))) if defer => ("unsupported", name.into_owned()),
        Err(GenerationCountError::Tokenizer(code)) => return Err(PreparationError::Tokenizer(code)),
        Err(GenerationCountError::Stage(error)) => return Err(preparation_error(error, &TokenizerFailure::default())),
    };
    let failure = super::owner_response::descriptor(category, Some(&field), Some("request"));
    Ok((T::default(), Some(Box::new(super::owner::Diagnostic { failure, message: None, prefix: None }))))
}

fn finish_preparation(snapshot: &PreparationSnapshot, machine: Machine, names: Names, variables: &mut PreparedVariablePlan,
    budget: &Budget, preview_history: Option<&mut Option<risunest_ir::history::HistoryRef>>) -> Result<PreparedSend, PreparationError>
{ let _span = risunest_ir::span!("prep.finish_preparation");
    let (mut plan, conversion) = preparation_variables_with_view(snapshot, &machine.effects, budget, preview_history);
    plan.note_times(&machine.effects, &machine.made);
    *variables = plan;
    // Preserve the original failure even when a later effect cannot be represented.
    match refused(machine.outcome?)? {
        PromptOutcome::Ready(output) => {
            conversion?;
            qualify_continue_edits(snapshot, variables)?;
            let targets = profile::send_targets(snapshot)?;
            let profile = targets[0].profile.transport(&snapshot.root);
            let stop_strings = local_stop_strings(snapshot, &targets, machine.text, budget)?;
            let format = if profile.is_ollama() {
                super::ollama_transport::message_format(snapshot, profile == Profile::OllamaCloud, budget)?
            } else { None };
            // NovelAI previews return before tokenizing bias. NovelList needs it even as a later preview target.
            let novelai = snapshot.record_units.is_some() && targets.iter().any(|target| target.profile == Profile::NovelAi);
            let retain_bias = novelai || targets.iter().any(|target| target.profile == Profile::NovelList);
            let chat = targets.iter().any(|target| target.uses_chat(snapshot));
            let mut turn = prepared_turn(output, variables, names, profile, snapshot, format, retain_bias || chat)?;
            if let Some(counter) = machine.bias_counter.filter(|_| !turn.bias.is_empty()) {
                let defer = targets.len() > 1 || turn.request_triggers || snapshot.host.as_ref().is_some_and(HostCapture::has_before_request);
                if novelai {
                    let tokens = super::novelai_transport::bias_tokens(&counter, &turn.bias, budget);
                    (turn.bias_tokens, turn.deferred_novelai_bias_error) = prepare_bias(tokens, defer)?;
                }
                if chat {
                    let tokens = risunest_providers::openai_compatible::request::resolve_logit_bias(
                        &[], &turn.bias, &mut |text| counter.model_ids(text, budget),
                        &mut |text| counter.strong_ban_ids(text, budget), budget,
                    );
                    (turn.chat_bias, turn.deferred_chat_bias_error) = prepare_bias(tokens, defer)?;
                    if !retain_bias { turn.bias = Vec::new(); }
                }
            }
            turn.stop_strings = stop_strings;
            turn.schema = machine.schema.map(|schema| schema.for_turn(snapshot, &targets, budget)).transpose()?;
            Ok(PreparedSend::Turn(turn))
        }
        PromptOutcome::Failed { reason: PromptFailure::StopSending, .. } => { conversion?; Ok(PreparedSend::Stopped) }
        PromptOutcome::Failed { reason: PromptFailure::ContextLimit { .. }, .. } => Err(PreparationError::ContextLimit),
        PromptOutcome::Failed { .. } => Err(PreparationError::Invalid("outcome".into())),
    }
}

#[cfg(test)]
pub(crate) fn prepare_ollama(snapshot: &PreparationSnapshot) -> Result<PreparedOllamaTurn, PreparationError> {
    prepare_ollama_owned(snapshot).result.map(PreparedSend::turn)
}

#[cfg(test)]
pub(crate) fn openai_request_body(snapshot: &PreparationSnapshot, budget: &Budget) -> Value {
    let target = profile::send_targets(snapshot).unwrap()[0];
    let provider = target.capture_provider(snapshot, &mut None).unwrap().unwrap().provider;
    let super::owner::CompatibleProvider::OpenAiCompatible(config) = provider else { panic!("expected OpenAI-compatible provider") };
    let built = super::openai_transport::build(Vec::new(), &config, budget).unwrap();
    serde_json::from_slice(&built.spec.body).unwrap()
}

#[cfg(test)]
pub(crate) fn preparation_from_outcome(snapshot: &PreparationSnapshot, mut outcome: Result<PromptOutcome, PreparationError>,
    mut effects: Vec<Effect>) -> PreparationAttempt
{
    if let Ok(outcome) = &mut outcome { effects.extend(take_outcome_effects(outcome)); }
    let mut variables = PreparedVariablePlan::default();
    let budget = Budget::new(PREPARATION_LIMITS, Arc::new(AtomicBool::new(false))).unwrap();
    let names = names(snapshot, &effective_settings(snapshot).unwrap(), &budget).unwrap();
    let result = finish_preparation(snapshot, Machine { outcome, effects, made: Vec::new(), text: None, bias_counter: None, schema: None },
        names, &mut variables, &budget, None);
    PreparationAttempt { result, variables, preview_history: None, process_emotions: Vec::new(), stoppable_embedding_failure: false, dynamic_assets: false }
}

#[cfg(test)]
pub(crate) fn record_value(value: &Value, budget: &Budget) -> Result<Ir, risunest_ir::Error> { ir_value(value, 0, budget) }
