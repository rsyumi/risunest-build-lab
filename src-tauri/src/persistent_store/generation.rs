use super::{lww::UnitMutation, ConversationMutation, ConversationWindowQuery, PersistentStore, StoreError, StoreResult, WorkingSetCommit};
use crate::asset_repository::{job_pins::{CasJobKind, CasJobOwner, CasObjectRole, CasReleaseOutcome, DurableCasJob}, PayloadCas};
use crate::native_generation::operation::{runtime_session_id, ActiveGeneration, Checkpoint, FollowUp, Owner, Phase, Start, Status, StoredHistory, StoredWindow, Target, Ticket};
use crate::native_generation::operation::{GenerationLease, ProjectionIdentity, OriginalIdState, OriginalRowWitness,
    NormalizationWitness, NormalizationReceipt, NormalizationEvidence, NormalizationResolution,
    ProjectionUnavailable, NormalizedResidentRow, NormalizationProjection, NormalizationMapping, NormalizationProjectionResult};
use crate::native_generation::inputs::{LocalEmbedding, OllamaIntent, PreparationError, PreparationSnapshot, PreparedHypaV3Window, SendMode};
use crate::native_generation::preparation_effects::{PreparedRecord, PreparedVariablePlan, RecordUnit};
use crate::native_generation::{cbs::HostCapture, prepare::{admit_ollama, next_statics}, send_mode, service::GenerationError};
use risunest_ir::chat::MessageRole;
use risunest_sync_wire::unit::UnitKey;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, value::RawValue, Value};
use std::{borrow::Cow, collections::{BTreeMap, BTreeSet}, sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex, OnceLock, Weak}, time::{Duration, SystemTime, UNIX_EPOCH}};

// The stored envelope carries the version; a body of any other version or shape is refused, never rewritten.
pub(super) const JOURNAL_KEY: &str = "native-generation-journal-v1";
const STREAM_PARTIAL_PREFIX: &str = "native-generation-stream-partial-v1:";
const JOURNAL_VERSION: u64 = 1;
const MAX_DESCRIPTOR_BYTES: usize = 64;
const MAX_RESERVED: usize = 64;
const MAX_ACTIVE: usize = 16;
const MAX_TERMINAL: usize = 64;
const MAX_HISTORY_MESSAGES: i64 = 4096;
pub(crate) const MAX_HISTORY_BYTES: usize = 8 * 1024 * 1024;
const MAX_WINDOW_MESSAGES: usize = 4096;
const MAX_WINDOW_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Copy)]
enum HistoryRead<'a> {
    Metadata,
    Complete,
    Suffix(StoredWindow, &'a Fence),
    AfterReply(&'a Record),
}

impl<'a> HistoryRead<'a> {
    fn recorded(record: &'a Record) -> Self {
        record.preparation.as_ref().and_then(|value| value.window)
            .map_or(Self::Complete, |window| Self::Suffix(window, &record.fence))
    }

    fn window(self) -> Option<StoredWindow> {
        match self {
            Self::Suffix(window, _) => Some(window),
            Self::AfterReply(record) => record.preparation.as_ref().and_then(|value| value.window),
            Self::Metadata | Self::Complete => None,
        }
    }
}

const MAX_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
// The Ollama label starts with a fixed prefix, then a setting already bounded by preparation.
const MAX_STREAM_MODEL_UNITS: usize = crate::native_generation::prepare::PREPARATION_LIMITS.max_text_units
    + crate::native_generation::owner::OLLAMA_MODEL_LABEL_PREFIX.len();
// The serialized `promptInfo` a stream partial keeps.
const MAX_PROMPT_INFO_BYTES: usize = crate::native_generation::prepare::PREPARATION_LIMITS.max_json_bytes;
// JSON can use six bytes to encode a single UTF-16 code unit.
const MAX_STREAM_PARTIAL_BYTES: usize = 6 * (MAX_OUTPUT_BYTES + MAX_STREAM_MODEL_UNITS) + MAX_PROMPT_INFO_BYTES + 512;
const MAX_PROTECTION_JOURNAL_BYTES: usize = 32 * 1024 * 1024;
const MAX_PROJECTION_ROWS: usize = 128;
// Definite revision conflicts that left the target unchanged; each retry is a new frozen request.
const MAX_REVISION_RETRIES: usize = 8;

#[cfg(test)]
std::thread_local! {
    static FINISH_WAITING_FOR_SEGMENT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(crate) static BEFORE_PREPARING_JOURNAL_ADMISSION: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(crate) static BEFORE_GENERATION_LEASE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(crate) static BEFORE_CHECKPOINT_COMMIT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(all(test, target_os = "windows"))]
pub(crate) fn with_finish_waiting_for_segment<T>(hook: Box<dyn FnOnce()>, work: impl FnOnce() -> T) -> T {
    struct Restore(Option<Box<dyn FnOnce()>>, std::marker::PhantomData<std::rc::Rc<()>>);
    impl Drop for Restore {
        fn drop(&mut self) { FINISH_WAITING_FOR_SEGMENT.with(|slot| slot.replace(self.0.take())); }
    }
    let _restore = Restore(FINISH_WAITING_FOR_SEGMENT.with(|slot| slot.replace(Some(hook))), std::marker::PhantomData);
    work()
}

#[cfg(all(test, target_os = "windows"))]
#[test]
fn scoped_waiting_hook_restores_after_unwind_and_allows_callback_reentry() {
    use std::{cell::Cell, rc::Rc};
    let called = Rc::new(Cell::new(false));
    let observed = called.clone();
    with_finish_waiting_for_segment(Box::new(move || {
        with_finish_waiting_for_segment(Box::new(|| {}), || observed.set(true));
    }), || {
        assert!(std::panic::catch_unwind(|| with_finish_waiting_for_segment(
            Box::new(|| panic!("inner hook must be removed")), || panic!("synthetic unwind"))).is_err());
        FINISH_WAITING_FOR_SEGMENT.with(|slot| slot.borrow_mut().take()).unwrap()();
    });
    assert!(called.get());
}

fn invalid(code: &str) -> StoreError {
    StoreError::Validation { message: format!("native-generation:{code}") }
}

fn history_read_decline(error: StoreError) -> GenerationError {
    if error == invalid("history-limit") {
        PreparationError::Unsupported("historyReadLimit".into()).into()
    } else {
        error.into()
    }
}

fn require_preparing_admission(external_hard: Option<&AtomicBool>) -> StoreResult<()> {
    if external_hard.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        return Err(invalid("preparing-cancel-pending"));
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct UnitFence { stamp: String, version: String }

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct Fence {
    character: Option<UnitFence>,
    conversation: Option<UnitFence>,
    messages: Option<UnitFence>,
    count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct Attempt {
    request_id: String,
    intent_digest: String,
    expected_revision: i64,
    kind: AttemptKind,
    // A Variables write that also stores the start trigger's message edits: the history's row count after it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    edited_count: Option<i64>,
    // This Variables attempt also stores the prepared lastMemory marker.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    settles_memory: bool,
    // The receipt for this attempt will also prove which summary units were written.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    supa_memory_written: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    hypa_v2_written: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    hypa_v3_written: bool,
    // The record unit keys this Variables attempt writes, which its receipt proves.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    records_written: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
enum AttemptKind {
    Output { sequence: u64, output_hash: String, #[serde(default, skip_serializing_if = "std::ops::Not::not")] tool_calls: bool },
    ToolCalls,
    HistoryIds,
    Effect { effect: SendEffect },
}

// The send settles interaction, the prepared chat variables, author note and memory before dispatch.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
enum SendEffect { Interaction, Variables, Memory }

// A settled effect keeps its receipt; one that needed no write settles without one.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
enum EffectState { Pending, Settled { receipt: Option<(String, String, i64)> } }

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct SendEffects { interaction: EffectState, variables: EffectState, memory: EffectState }

impl SendEffects {
    fn pending() -> Self { Self { interaction: EffectState::Pending, variables: EffectState::Pending, memory: EffectState::Pending } }
    fn get(&self, effect: SendEffect) -> &EffectState {
        match effect { SendEffect::Interaction => &self.interaction, SendEffect::Variables => &self.variables, SendEffect::Memory => &self.memory }
    }
    fn get_mut(&mut self, effect: SendEffect) -> &mut EffectState {
        match effect { SendEffect::Interaction => &mut self.interaction, SendEffect::Variables => &mut self.variables, SendEffect::Memory => &mut self.memory }
    }
}

fn effect_settled(record: &Record, effect: SendEffect) -> bool {
    record.preparation.as_ref().is_some_and(|value| matches!(value.effects.get(effect), EffectState::Settled { .. }))
}

// Each effect names the units its receipt may have written. A Variables receipt can also name message edits and the
// memory summary units.
#[derive(Debug)]
pub(crate) struct SendEffectKeys {
    statics: UnitKey,
    interaction: UnitKey,
    variables: UnitKey,
    note: UnitKey,
    memory: UnitKey,
    supa_memory_data: UnitKey,
    hypa_v2_data: UnitKey,
    hypa_v3_data: UnitKey,
    reroll_recovery: UnitKey,
    tool_calls: UnitKey,
    messages: UnitKey,
}

impl SendEffectKeys {
    fn for_effect(&self, effect: SendEffect) -> Vec<&UnitKey> {
        match effect {
            SendEffect::Interaction => vec![&self.statics, &self.interaction],
            SendEffect::Variables => vec![&self.variables, &self.note, &self.memory],
            SendEffect::Memory => vec![&self.memory],
        }
    }
}

pub(crate) fn send_effect_unit_keys(target: &Target) -> StoreResult<SendEffectKeys> {
    let key = |parts: &[&str]| UnitKey::new(parts).map_err(|_| invalid("invalid-target"));
    Ok(SendEffectKeys {
        statics: key(&["root", "statics"])?, interaction: key(&["character", &target.character_id, "lastInteraction"])?,
        variables: key(&["conversation", &target.character_id, &target.conversation_id, "scriptstate"])?,
        note: key(&["conversation", &target.character_id, &target.conversation_id, "note"])?,
        memory: key(&["conversation", &target.character_id, &target.conversation_id, "lastMemory"])?,
        supa_memory_data: key(&["conversation", &target.character_id, &target.conversation_id, "supaMemoryData"])?,
        hypa_v2_data: key(&["conversation", &target.character_id, &target.conversation_id, "hypaV2Data"])?,
        hypa_v3_data: key(&["conversation", &target.character_id, &target.conversation_id, "hypaV3Data"])?,
        reroll_recovery: key(&["conversation", &target.character_id, &target.conversation_id, "rerollRecovery"])?,
        tool_calls: key(&["conversation", &target.character_id, &target.conversation_id, "toolCalls"])?,
        messages: key(&["messages", &target.character_id, &target.conversation_id])?,
    })
}

// The character's six record fields, the persona's prompt and the conversation's `localLore`.
const MAX_RECORD_UNITS: usize = 8;

fn record_unit_key(unit: &RecordUnit, character_id: &str, conversation_id: &str) -> StoreResult<UnitKey> {
    let parts = match unit {
        RecordUnit::Character(field) => vec!["character", character_id, *field],
        RecordUnit::Persona(id) => vec!["persona", id.as_str(), "personaPrompt"],
        RecordUnit::LocalLore => vec!["conversation", character_id, conversation_id, "localLore"],
    };
    UnitKey::new(&parts).map_err(|_| invalid("invalid-target"))
}

// Generation compares the live field to the original first. Input fences the entire revision that supplied it.
pub(super) fn record_mutation(record: &PreparedRecord, character_id: &str, conversation_id: &str) -> StoreResult<Option<UnitMutation>> {
    let key = record_unit_key(&record.unit, character_id, conversation_id)?;
    Ok(memory_mutation(&key, record.original.as_ref(), record.value.as_ref()))
}

// The record unit a guarded key names under the send's target.
fn record_unit(key: &str, target: &Target) -> Option<RecordUnit> {
    let parts = UnitKey::try_from(key.to_owned()).ok()?.components();
    match parts.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["character", character, field] if *character == target.character_id =>
            RecordUnit::of(field, None).filter(|unit| matches!(unit, RecordUnit::Character(_))),
        ["persona", id, "personaPrompt"] => RecordUnit::of("personaPrompt", Some(*id)),
        ["conversation", character, conversation, "localLore"]
            if *character == target.character_id && *conversation == target.conversation_id => Some(RecordUnit::LocalLore),
        _ => None,
    }
}

/// `chat.toolCalls ??= {}` and `chat.toolCalls[key] = record` for each record in order. A stored value that is not an
/// object is replaced by a fresh one.
fn with_tool_calls(stored: &Value, records: &[(String, Value)]) -> Value {
    let mut calls = match stored { Value::Object(calls) => calls.clone(), _ => serde_json::Map::new() };
    for (key, record) in records { calls.insert(key.clone(), record.clone()); }
    Value::Object(calls)
}

/// Whether the store reads `messages` back as a whole history, as a reservation requires of the stored one.
pub(crate) fn generation_history_fits(messages: &[Value]) -> bool {
    i64::try_from(messages.len()).is_ok_and(|count| count <= MAX_HISTORY_MESSAGES) && normalized_history_fits(messages, MAX_HISTORY_BYTES).is_ok()
}

// `Edits` also replaces a range of the history's rows, leaving `count` rows.
enum EffectPlan { Settled, Mutations(Vec<UnitMutation>), Edits { units: Vec<UnitMutation>, messages: ConversationMutation, count: i64 }, Stale }

fn effect_error(error: GenerationError) -> StoreError {
    match error { GenerationError::Store(error) => error, GenerationError::Preparation(_) => invalid("send-effects") }
}

// The chat variables, author note, summaries, record writes and message edits share a write guarded by the values
// preparation read. The effect's fence holds the `count` history rows unchanged until the write. `root` is the current
// root, which a persona write reads.
fn variable_mutation(history: &StoredHistory, root: Option<&Value>, plan: &PreparedVariablePlan, keys: &SendEffectKeys, target: &Target,
    count: i64) -> StoreResult<EffectPlan> {
    if plan.is_empty() { return Ok(EffectPlan::Settled); }
    let written: BTreeSet<_> = plan.assignments.iter().map(|(name, _)| format!("${name}")).collect();
    if written.len() != plan.original.len() || written.iter().any(|key| !plan.original.contains_key(key)) { return Err(invalid("variable-plan")); }
    let note = history.conversation.get("note");
    if plan.note.as_ref().is_some_and(|planned| note != planned.original.as_ref()) { return Ok(EffectPlan::Stale); }
    let mut mutations = Vec::new();
    if !plan.assignments.is_empty() {
        let stored = history.conversation.get("scriptstate");
        let malformed = stored.filter(|state| !state.is_null() && !state.is_object());
        let stored_map = stored.and_then(Value::as_object);
        if stored_map.is_none() && malformed != plan.malformed_scriptstate.as_ref() { return Ok(EffectPlan::Stale); }
        let mut current = stored_map.cloned().unwrap_or_default();
        if plan.original.iter().any(|(key, expected)| current.get(key) != expected.as_ref()) { return Ok(EffectPlan::Stale); }
        let before = current.clone();
        for (name, value) in &plan.assignments { current.insert(format!("${name}"), value.clone()); }
        // A variable whose last write is `undefined` is left out, as TS's next save leaves it out; the others keep their order.
        for name in &plan.removed { current.shift_remove(&format!("${name}")); }
        if malformed.is_some() || current != before {
            mutations.push(UnitMutation::Set { key: keys.variables.clone(), value: Value::Object(current) });
        }
    }
    if let Some(planned) = plan.note.as_ref().filter(|planned| note != Some(&planned.value)) {
        mutations.push(UnitMutation::Set { key: keys.note.clone(), value: planned.value.clone() });
    }
    for (field, key, planned) in [
        ("lastMemory", &keys.memory, &plan.last_memory),
        ("supaMemoryData", &keys.supa_memory_data, &plan.supa_memory_data),
        ("hypaV2Data", &keys.hypa_v2_data, &plan.hypa_v2_data),
        ("hypaV3Data", &keys.hypa_v3_data, &plan.hypa_v3_data),
    ] {
        let Some(planned) = planned else { continue };
        let current = history.conversation.get(field);
        if current != planned.original.as_ref() { return Ok(EffectPlan::Stale); }
        if let Some(mutation) = memory_mutation(key, current, planned.value.as_ref()) { mutations.push(mutation); }
    }
    // A record unit another writer changed since preparation read it keeps the live value, as `updateCapturedCharacterField`
    // returns false, and the other writes still land.
    for record in &plan.records {
        let current = match &record.unit {
            RecordUnit::Character(field) => history.character.get(*field),
            RecordUnit::LocalLore => history.conversation.get("localLore"),
            RecordUnit::Persona(id) => {
                let root = root.ok_or_else(|| invalid("variable-plan"))?;
                let persona = root["personas"].as_array().and_then(|personas| personas.iter().find(|persona| persona["id"] == id.as_str()));
                // A removed persona keeps nothing.
                let Some(persona) = persona.and_then(Value::as_object) else { continue };
                persona.get("personaPrompt")
            }
        };
        if current != record.original.as_ref() { continue; }
        if let Some(mutation) = record_mutation(record, &target.character_id, &target.conversation_id)? { mutations.push(mutation); }
    }
    if let Some(edits) = &plan.messages {
        let integer = |value: usize| i64::try_from(value).map_err(|_| invalid("variable-plan"));
        if integer(edits.base_count)? != count || edits.start + edits.delete_count > edits.base_count { return Err(invalid("variable-plan")); }
        let messages = ConversationMutation::ReplaceRange { character_id: target.character_id.clone(), conversation_id: target.conversation_id.clone(),
            start: integer(edits.start)?, delete_count: integer(edits.delete_count)?, messages: edits.rows.clone(), conversation: None, configured_index: None };
        return Ok(EffectPlan::Edits { units: mutations, messages, count: integer(edits.count())? });
    }
    Ok(if mutations.is_empty() { EffectPlan::Settled } else { EffectPlan::Mutations(mutations) })
}

fn memory_mutation(key: &UnitKey, current: Option<&Value>, value: Option<&Value>) -> Option<UnitMutation> {
    if current == value { return None; }
    Some(match value {
        Some(value) => UnitMutation::Set { key: key.clone(), value: value.clone() },
        None => UnitMutation::Delete { key: key.clone() },
    })
}

// How a preparation that sends no request ends: with its original error, Failed, or at the start trigger's
// `stopSending`, Cancelled. Either keeps the preparation's writes.
#[derive(Debug, Clone, Copy)]
enum PreparationEnd<'a> { Failed(&'a PreparationError), Stopped }

impl PreparationEnd<'_> {
    fn phase(self) -> Phase { match self { Self::Failed(_) => Phase::Failed, Self::Stopped => Phase::Cancelled } }

    fn durable_error(self) -> Option<PreparationError> {
        match self {
            Self::Failed(PreparationError::Memory(_)) => Some(PreparationError::MemoryFailed),
            Self::Failed(error) => Some(error.clone()),
            Self::Stopped => None,
        }
    }
}

impl Preparation {
    // The phase a pinned end finishes the record in once no attempt is pending.
    fn pinned_phase(&self) -> Option<Phase> {
        if self.error.is_some() { Some(Phase::Failed) } else if self.stopped { Some(Phase::Cancelled) } else { None }
    }
}

fn pin_preparation_end(record: &mut Record, end: PreparationEnd) -> StoreResult<()> {
    let preparation = record.preparation.as_mut().ok_or_else(|| invalid("preparation-required"))?;
    let error = end.durable_error();
    let conflicting = match &error {
        Some(error) => preparation.stopped || preparation.error.as_ref().is_some_and(|pinned| pinned != error),
        None => preparation.error.is_some(),
    };
    if preparation.ready || record.execution.is_some() || record.preparing.as_ref().is_some_and(|value| value.completion.is_some()) || conflicting {
        return Err(invalid("preparation-error-pinned"));
    }
    match end {
        PreparationEnd::Failed(_) => preparation.error = error,
        PreparationEnd::Stopped => preparation.stopped = true,
    }
    preparation.host = None;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct EffectReceipt {
    pub(crate) request_id: String,
    pub(crate) digest: String,
    pub(crate) revision: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EffectsEvidence {
    pub(crate) affected_unit_keys: Vec<String>,
    pub(crate) receipts: Vec<EffectReceipt>,
}

// The send metadata the first output row carries, as TS records it; the store adds the generation ID and stage 1.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct OutputInfo {
    pub(crate) model: String,
    pub(crate) input_tokens: serde_json::Number,
    pub(crate) output_tokens: serde_json::Number,
    pub(crate) max_context: serde_json::Number,
    // Whole milliseconds from the dispatch claim to the output offer.
    pub(crate) stage3: u64,
    // Completion starts after response application and ends at the final ownership check, before the row freezes.
    #[serde(skip)]
    pub(crate) stage4_started: Option<std::time::Instant>,
    // `promptInfo` as the send started; `None` writes `{}`. A partial saved without it reads as `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) prompt_info: Option<serde_json::Value>,
    // The records `encodeToolCall` stored during the send, each under its key in order; the first output row writes
    // them into the chat's `toolCalls`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) tool_calls: Vec<(String, serde_json::Value)>,
}

#[derive(Clone)]
pub(crate) struct ClosingOutput {
    pub(crate) text: Arc<str>,
    pub(crate) info: OutputInfo,
}

#[derive(Clone)]
pub(crate) struct StreamClosing {
    pub(crate) output: Option<ClosingOutput>,
}

#[derive(Serialize, Deserialize)]
struct StreamPartial<'a> {
    sequence: u64,
    text: Cow<'a, str>,
    info: Cow<'a, OutputInfo>,
}

impl StreamPartial<'_> {
    fn validate(&self) -> StoreResult<()> {
        let model = &self.info.model;
        if self.sequence == 0 || self.text.len() > MAX_OUTPUT_BYTES
            || (model.len() > MAX_STREAM_MODEL_UNITS && model.encode_utf16().count() > MAX_STREAM_MODEL_UNITS)
            || self.info.prompt_info.as_ref().is_some_and(|info| serde_json::to_vec(info).map_or(true, |json| json.len() > MAX_PROMPT_INFO_BYTES)) {
            return Err(invalid("stream-partial-limit"));
        }
        Ok(())
    }
}

fn now_millis() -> StoreResult<u64> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|_| invalid("invalid-clock"))?.as_millis();
    u64::try_from(now).map_err(|_| invalid("invalid-clock"))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct IdAssignment { index: usize, original_hash: String, id: String }

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
enum Normalization {
    Pending { assignments: Option<Vec<IdAssignment>> },
    Settled { receipt: Option<(String, String, i64)> },
}

// The window itself pins the selected range. The memo list is rebuilt from fenced rows.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct HypaV3WindowRecord {
    #[serde(deserialize_with = "required")]
    summary: Option<UnitFence>,
    preserve_orphaned_memory: bool,
    query_chat_count_bits: u64,
    max_context_bits: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct Preparation {
    preset_id: String,
    #[serde(default, skip_serializing_if = "SendMode::is_ordinary")]
    mode: SendMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    continued_message_id: Option<String>,
    // The wrapper removes the old reply before admission. Pin the attempt that owns the replacement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reroll_attempt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tool_calls_fence: Option<UnitFence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    window: Option<StoredWindow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    hypa_v3_window: Option<HypaV3WindowRecord>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    streaming: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    anthropic_batch: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    defer_streaming_display: bool,
    normalization: Normalization,
    ready: bool,
    error: Option<PreparationError>,
    effects: SendEffects,
    // Wall-clock milliseconds bounding prompt assembly, the TS stage 1 timing.
    #[serde(default)]
    normalized_at: Option<u64>,
    #[serde(default)]
    ready_at: Option<u64>,
    // The WebView's host capture of the reservation, which the preparation reads; a record without it declines what
    // reads it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    host: Option<HostCapture>,
    // The history's row count once the settled Variables write stored the start trigger's message edits, where the output
    // row goes; a record without edits has none and keeps `initial_count`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    edited_count: Option<i64>,
    // A Variables receipt includes each summary key its attempt wrote.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    supa_memory_written: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    hypa_v2_written: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    hypa_v3_written: bool,
    // The owned run stopped there: the Variables write keeps the trigger's writes and the record ends Cancelled with no
    // request, as a pinned `error` ends it Failed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    stopped: bool,
    // The record unit keys the reservation's guard holds, which the send may write, and those a settled Variables
    // receipt wrote.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    record_units: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    records_written: Vec<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) enum CancelReason { User, Edit, Plugin, Authority, Lifecycle }

// A compact typed classification; live transport details are not journaled.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct FailureDescriptor {
    pub(crate) category: String,
    pub(crate) detail: Option<String>,
    pub(crate) stage: Option<String>,
    pub(crate) http_status: Option<u16>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) enum TerminalDecision {
    Normal {
        sequence: u64,
        output_hash: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        follow_up: Option<FollowUp>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        resend_chat: bool,
    },
    Cancelled { reason: CancelReason },
    Failed { failure: FailureDescriptor },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct OutputReceipt {
    pub(crate) request_id: String,
    pub(crate) intent_digest: String,
    pub(crate) receipt_revision: i64,
    pub(crate) source_sequence: u64,
    pub(crate) output_hash: String,
}

pub(crate) enum CheckpointRows {
    Reply { role: MessageRole, variants: Vec<String> },
    FirstChoice { role: MessageRole },
    FinalChoices { first: OutputReceipt, role: MessageRole, variants: Vec<String> },
    EmptyChoices,
}

impl CheckpointRows {
    pub(crate) fn hash(&self, text: &str) -> String {
        match self {
            Self::Reply { .. } | Self::FirstChoice { .. } | Self::FinalChoices { .. } => risunest_sync_wire::hash(text.as_bytes()),
            Self::EmptyChoices => empty_choices_hash(),
        }
    }
}

// The receipt's digest distinguishes no choices from every stored message, even an empty one.
// No UTF-8 message can start with this byte.
fn empty_choices_hash() -> String { risunest_sync_wire::hash(b"\xffempty-choices") }

impl OutputReceipt {
    pub(crate) fn empty_choices(&self) -> bool { self.output_hash == empty_choices_hash() }
}

// Members whose loss would widen authority are required; lost evidence only reads as unavailable.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Execution {
    pub(crate) lifecycle_id: String,
    #[serde(deserialize_with = "required")]
    pub(crate) dispatch_id: Option<String>,
    #[serde(default)]
    pub(crate) dispatch_attempts: u32,
    #[serde(deserialize_with = "required")]
    pub(crate) cancel: Option<CancelReason>,
    #[serde(default)]
    pub(crate) terminal: Option<TerminalDecision>,
    #[serde(default)]
    pub(crate) output_receipt: Option<OutputReceipt>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    igp_claimed: bool,
}

#[derive(Debug)]
pub(crate) enum DispatchClaim {
    Issued { dispatch_id: String, status: Status },
    Refused(Status),
}

/// Which request a dispatch claim issues, with the dispatch it replaces.
#[derive(Clone, Copy)]
enum AttemptClaim<'a> { First, Retry(&'a str), FollowUp(&'a str) }

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OutputResolution {
    Committed(OutputReceipt),
    Uncommitted,
    Unresolved,
}

#[derive(Clone, Copy)]
enum Settlement { Owner, Recovery { foreign: bool } }

enum ReceiptCheck { Verified(OutputReceipt), Missing, Mismatch }

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct PreparingOwnership {
    pub(crate) lifecycle_id: String,
    #[serde(deserialize_with = "required")]
    pub(crate) cancel: Option<CancelReason>,
    pub(crate) hard_cancel: bool,
    #[serde(deserialize_with = "required")]
    pub(crate) completion: Option<PreparingCompletion>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) enum PreparingCompletion { Ready, Cancelled { reason: CancelReason } }

#[derive(Debug, Clone, Copy)]
pub(crate) enum PreparingOutcome<'a> {
    Ready,
    #[cfg(test)]
    UserStopped,
    Failed(&'a PreparationError),
    StoppableMemoryFailure(&'a PreparationError),
    Stopped,
}

fn require_preparing<'a>(record: &'a Record, owner: &Owner, lifecycle_id: &str) -> StoreResult<&'a PreparingOwnership> {
    require_owner(record, owner)?;
    if owner.session != runtime_session_id() { return Err(invalid("stale-owner")); }
    let preparing = record.preparing.as_ref().ok_or_else(|| invalid("preparing-evidence-lost"))?;
    if preparing.lifecycle_id != lifecycle_id { return Err(invalid("stale-lifecycle")); }
    Ok(preparing)
}

fn pin_preparing_completion(record: &mut Record, completion: &PreparingCompletion) -> StoreResult<()> {
    let preparation = record.preparation.as_ref().ok_or_else(|| invalid("preparation-required"))?;
    if preparation.ready || preparation.pinned_phase().is_some() || record.execution.is_some() {
        return Err(invalid("preparation-error-pinned"));
    }
    let preparing = record.preparing.as_mut().ok_or_else(|| invalid("preparing-evidence-lost"))?;
    let completion = match completion {
        PreparingCompletion::Ready => preparing.cancel.map_or(PreparingCompletion::Ready, |reason| PreparingCompletion::Cancelled { reason }),
        PreparingCompletion::Cancelled { reason } if preparing.cancel == Some(*reason) => completion.clone(),
        _ => return Err(invalid("preparing-cancel")),
    };
    if preparing.completion.as_ref().is_some_and(|pinned| pinned != &completion) {
        return Err(invalid("preparation-error-pinned"));
    }
    preparing.completion = Some(completion);
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
enum ToolWrite { Pending, Committed(EffectReceipt) }

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct Record {
    target: Target,
    phase: Phase,
    #[serde(deserialize_with = "required")]
    session: Option<String>,
    #[serde(deserialize_with = "required")]
    owner: Option<String>,
    message_id: String,
    message_time: u64,
    fence: Fence,
    initial_count: i64,
    checkpoint: u64,
    // A staged buffered reply becomes complete at FinalChoices, before any IGP append.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    staged_choices: bool,
    output_hash: Option<String>,
    committed_revision: Option<i64>,
    // A rowless decision can still be waiting for the owner to submit its retained records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tool_write: Option<ToolWrite>,
    #[serde(deserialize_with = "required")]
    attempt: Option<Attempt>,
    #[serde(deserialize_with = "required")]
    preparation: Option<Preparation>,
    #[serde(deserialize_with = "required")]
    execution: Option<Execution>,
    #[serde(deserialize_with = "required")]
    preparing: Option<PreparingOwnership>,
}

impl Record {
    fn tool_receipt(&self) -> Option<&EffectReceipt> {
        match &self.tool_write { Some(ToolWrite::Committed(receipt)) => Some(receipt), _ => None }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Journal {
    epoch: String,
    high_water: u64,
    #[serde(deserialize_with = "unique_records")]
    records: BTreeMap<u64, Record>,
}

fn required<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(deserializer: D) -> Result<Option<T>, D::Error> {
    Option::<T>::deserialize(deserializer)
}

fn unique_records<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(deserializer: D) -> Result<BTreeMap<u64, T>, D::Error> {
    struct Records<T>(std::marker::PhantomData<T>);
    impl<'de, T: Deserialize<'de>> serde::de::Visitor<'de> for Records<T> {
        type Value = BTreeMap<u64, T>;
        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("unique generation ticket sequences")
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut records = BTreeMap::new();
            while let Some((key, record)) = map.next_entry::<String, T>()? {
                let sequence = key.parse::<u64>().map_err(serde::de::Error::custom)?;
                if records.insert(sequence, record).is_some() {
                    return Err(serde::de::Error::custom("duplicate generation ticket sequence"));
                }
                if records.len() > MAX_RESERVED + MAX_ACTIVE + MAX_TERMINAL {
                    return Err(serde::de::Error::custom("generation journal record limit"));
                }
            }
            Ok(records)
        }
    }
    deserializer.deserialize_map(Records(std::marker::PhantomData))
}

#[derive(Default)]
struct JournalMembers<'a> {
    version: Option<&'a RawValue>,
    journal: Option<&'a RawValue>,
}

impl<'de> Deserialize<'de> for JournalMembers<'de> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Members;
        impl<'de> serde::de::Visitor<'de> for Members {
            type Value = JournalMembers<'de>;
            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a native generation journal object")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut seen = BTreeSet::new();
                let mut members = JournalMembers::default();
                while let Some(key) = map.next_key::<String>()? {
                    if !seen.insert(key.clone()) { return Err(serde::de::Error::custom("duplicate generation journal member")); }
                    let slot = match key.as_str() {
                        "version" => &mut members.version,
                        "journal" => &mut members.journal,
                        _ => { map.next_value::<serde::de::IgnoredAny>()?; continue; }
                    };
                    *slot = Some(map.next_value::<&'de RawValue>()?);
                }
                Ok(members)
            }
        }
        deserializer.deserialize_map(Members)
    }
}

// Every reader decodes through here.
fn decode_journal(body: &str) -> StoreResult<Journal> {
    let format = |_: serde_json::Error| invalid("journal-format");
    let members: JournalMembers = serde_json::from_str(body).map_err(format)?;
    let version = members.version.ok_or_else(|| invalid("journal-shape"))?;
    let version = serde_json::from_str::<u64>(version.get()).map_err(|_| invalid("journal-version"))?;
    // A later build's journal is kept intact for that build; this one runs no native generation beside it.
    if version > JOURNAL_VERSION { return Err(invalid("journal-newer")); }
    if version != JOURNAL_VERSION { return Err(invalid("journal-version")); }
    let body = members.journal.ok_or_else(|| invalid("journal-shape"))?.get();
    let journal: Journal = serde_json::from_str(body).map_err(format)?;
    validate_protection_journal(&journal)?;
    Ok(journal)
}

fn encode_journal(journal: &Journal) -> StoreResult<String> {
    #[derive(Serialize)]
    struct Envelope<'a> { version: u64, journal: &'a Journal }
    Ok(serde_json::to_string(&Envelope { version: JOURNAL_VERSION, journal })?)
}

fn descriptor_token(value: &str) -> bool {
    !value.is_empty() && value.len() <= MAX_DESCRIPTOR_BYTES
        && value.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

// Some admission codes qualify the failing operation, for example lua-host:similarity.
fn descriptor_detail(value: &str) -> bool {
    match value.split_once(':') {
        Some((kind, name)) => value.len() <= MAX_DESCRIPTOR_BYTES && descriptor_token(kind) && descriptor_token(name),
        None => descriptor_token(value),
    }
}

fn rowless_tools(record: &Record) -> bool {
    record.checkpoint == 0 && record.execution.as_ref().is_some_and(|execution| execution.dispatch_id.is_some()
        && matches!(execution.terminal, Some(TerminalDecision::Cancelled { .. } | TerminalDecision::Failed { .. })))
}

fn valid_decision(decision: &TerminalDecision) -> bool {
    match decision {
        TerminalDecision::Normal { sequence, output_hash, follow_up, .. } => *sequence > 0 && digest(output_hash)
            && follow_up.is_none_or(|FollowUp::Continue { used_continue_tokens, .. }| used_continue_tokens <= send_mode::MAX_CONTINUE_TOKENS),
        TerminalDecision::Cancelled { .. } => true,
        TerminalDecision::Failed { failure } => descriptor_token(&failure.category)
            && failure.detail.as_deref().is_none_or(descriptor_detail) && failure.stage.as_deref().is_none_or(descriptor_token)
            && failure.http_status.is_none_or(|code| (100..=599).contains(&code)),
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum NativeGenerationTarget<'a> {
    Character { character_id: &'a str },
    Conversation { character_id: &'a str, conversation_id: &'a str },
}

// Callers own the paired store admission and device-before-library write guards through commit.
pub(crate) fn has_protected_target(device: &Connection, library: &Connection, target: NativeGenerationTarget<'_>) -> StoreResult<bool> {
    has_protected_target_limited(device, library, target, MAX_PROTECTION_JOURNAL_BYTES)
}

fn has_protected_target_limited(device: &Connection, library: &Connection, target: NativeGenerationTarget<'_>, max_bytes: usize) -> StoreResult<bool> {
    for connection in [device, library] {
        if connection.transaction_state(Some(rusqlite::MAIN_DB))? != rusqlite::TransactionState::Write {
            return Err(invalid("protection-write-guard"));
        }
    }
    let (character_id, conversation_id) = match target {
        NativeGenerationTarget::Character { character_id } => (character_id, None),
        NativeGenerationTarget::Conversation { character_id, conversation_id } => (character_id, Some(conversation_id)),
    };
    if character_id.is_empty() || conversation_id.is_some_and(str::is_empty) { return Err(invalid("invalid-target")); }
    let library_identity = super::active_generation(library)?;
    if library_identity.is_empty() { return Err(invalid("protection-identity")); }
    let authority = super::lww::authority(device)?;
    // This bounds the read, not all historical LWW request IDs captured in a fence.
    let Some(journal) = read_owned_journal(device, max_bytes)? else { return Ok(false) };
    validate_protection_journal(&journal)?;
    Ok(journal.records.values().any(|record| {
        owns_target(record, &library_identity, authority)
            && record.target.character_id == character_id
            && conversation_id.is_none_or(|id| record.target.conversation_id == id)
    }))
}

/// The conversations a native generation of this library and binding still owns.
// Unlike `has_protected_target` it needs no write guards, and without a journal it protects nothing.
pub(crate) fn protected_conversations(device: &Connection, library: &Connection) -> StoreResult<Vec<super::lww::MessageLocator>> {
    let Some(journal) = read_owned_journal(device, MAX_PROTECTION_JOURNAL_BYTES)? else { return Ok(Vec::new()) };
    validate_protection_journal(&journal)?;
    let library_identity = super::active_generation(library)?;
    if library_identity.is_empty() { return Err(invalid("protection-identity")); }
    let authority = super::lww::authority(device)?;
    Ok(journal.records.values().filter(|record| owns_target(record, &library_identity, authority))
        .map(|record| super::lww::MessageLocator {
            character_id: record.target.character_id.clone(), conversation_id: record.target.conversation_id.clone(), start: None,
        }).collect())
}

// A record of this library and binding owns its target while it runs or while an attempt is unresolved.
fn owns_target(record: &Record, library_identity: &str, authority: risunest_sync_wire::stamp::DecimalU64) -> bool {
    record.target.library_identity == library_identity && record.target.binding_authority == authority
        && (record.phase == Phase::Running || record.attempt.is_some())
}

fn canonical_uuid(value: &str) -> bool {
    uuid::Uuid::parse_str(value).is_ok_and(|id| id.to_string() == value)
}

fn digest(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn validate_protection_journal(journal: &Journal) -> StoreResult<()> {
    if !canonical_uuid(&journal.epoch) { return Err(invalid("protection-journal")); }
    let (mut reserved, mut active, mut terminal) = (0, 0, 0);
    for (sequence, record) in &journal.records {
        let target = &record.target;
        if *sequence == 0 || *sequence > journal.high_water || target.library_identity.is_empty()
            || target.character_id.is_empty() || target.character_id.len() > 512
            || target.conversation_id.is_empty() || target.conversation_id.len() > 512
            || target.expected_revision < 0 || record.initial_count < 0 {
            return Err(invalid("protection-journal"));
        }
        let window = record.preparation.as_ref().and_then(|preparation| preparation.window);
        let within_history_limit = |count: i64| {
            let Ok(count) = usize::try_from(count) else { return false };
            match window {
                Some(window) => count.checked_sub(window.start).is_some_and(|rows| rows <= MAX_WINDOW_MESSAGES),
                None => count <= MAX_HISTORY_MESSAGES as usize,
            }
        };
        if (window.is_some() && !within_history_limit(record.initial_count))
            || record.preparation.as_ref().is_some_and(|preparation| preparation.hypa_v3_window.is_some() && window.is_none()) {
            return Err(invalid("protection-window"));
        }
        if record.phase == Phase::Running || record.attempt.is_some() {
            active += 1;
            if !record.session.as_deref().is_some_and(canonical_uuid) || !record.owner.as_deref().is_some_and(canonical_uuid) {
                return Err(invalid("protection-owner"));
            }
        } else if record.phase == Phase::Reserved { reserved += 1; } else { terminal += 1; }
        if let Some(attempt) = &record.attempt {
            if !canonical_uuid(&attempt.request_id) || !digest(&attempt.intent_digest) || attempt.expected_revision < 0
                || ((attempt.settles_memory || attempt.supa_memory_written || attempt.hypa_v2_written || attempt.hypa_v3_written
                    || !attempt.records_written.is_empty()) && attempt.kind != AttemptKind::Effect { effect: SendEffect::Variables })
                // A send writes only the record units the reservation's guard holds.
                || attempt.records_written.iter().any(|key| !record.preparation.as_ref().is_some_and(|value| value.record_units.contains(key)))
                || attempt.edited_count.is_some_and(|count| !within_history_limit(count)
                    || attempt.kind != AttemptKind::Effect { effect: SendEffect::Variables }) {
                return Err(invalid("protection-attempt"));
            }
            match &attempt.kind {
                AttemptKind::Output { sequence, output_hash, tool_calls } => {
                    if *sequence == 0 || !digest(output_hash) || *tool_calls && !record.execution.as_ref().is_some_and(|e| e.dispatch_id.is_some()) {
                        return Err(invalid("protection-attempt"));
                    }
                }
                AttemptKind::ToolCalls => {
                    if !matches!(record.tool_write, Some(ToolWrite::Pending)) { return Err(invalid("protection-attempt")); }
                }
                AttemptKind::Effect { effect } => {
                    let Some(preparation) = &record.preparation else { return Err(invalid("protection-attempt")) };
                    let phase = match effect {
                        SendEffect::Interaction => !preparation.ready && matches!(preparation.normalization, Normalization::Pending { assignments: None }),
                        SendEffect::Variables => matches!(preparation.normalization, Normalization::Settled { .. })
                            && effect_settled(record, SendEffect::Interaction) && !effect_settled(record, SendEffect::Memory)
                            && if preparation.ready { preparation.error.is_none() && record.execution.as_ref().is_some_and(|execution| execution.dispatch_id.is_none()) }
                                else { (preparation.pinned_phase().is_some() || record.preparing.as_ref().is_some_and(|value| value.completion.is_some()))
                                    && record.execution.is_none() },
                        SendEffect::Memory => preparation.ready && matches!(preparation.normalization, Normalization::Settled { .. })
                            && effect_settled(record, SendEffect::Variables)
                            && record.execution.as_ref().is_some_and(|execution| execution.dispatch_id.is_none()),
                    };
                    if !phase || *preparation.effects.get(*effect) != EffectState::Pending { return Err(invalid("protection-attempt")); }
                }
                AttemptKind::HistoryIds if !matches!(record.preparation.as_ref().map(|value| &value.normalization),
                    Some(Normalization::Pending { assignments: Some(_) })) => return Err(invalid("protection-attempt")),
                AttemptKind::HistoryIds => {}
            }
        }
        if let Some(preparation) = &record.preparation {
            if preparation.reroll_attempt.as_ref().is_some_and(|id| id.is_empty() || id.len() > 512
                || preparation.mode.is_continue() && preparation.continued_message_id.is_none()) {
                return Err(invalid("protection-preparation"));
            }
            if preparation.continued_message_id.as_ref().is_some_and(|id| !preparation.mode.is_continue() || preparation.streaming
                || id.is_empty() || id.len() > 512) {
                return Err(invalid("protection-preparation"));
            }
            if let Normalization::Pending { assignments: Some(assignments) } = &preparation.normalization {
                let start = window.map_or(0, |window| window.start);
                let recorded_rows = usize::try_from(record.initial_count).map_err(|_| invalid("protection-attempt"))? - start;
                if assignments.is_empty() || assignments.len() > recorded_rows.min(MAX_WINDOW_MESSAGES) { return Err(invalid("protection-attempt")); }
                let mut previous = None;
                for assignment in assignments {
                    if assignment.index < start || assignment.index as u64 >= record.initial_count as u64
                        || previous.is_some_and(|index| index >= assignment.index)
                        || !canonical_uuid(&assignment.id) || !digest(&assignment.original_hash) {
                        return Err(invalid("protection-attempt"));
                    }
                    previous = Some(assignment.index);
                }
            }
            if !effect_settled(record, SendEffect::Interaction)
                && (preparation.ready || !matches!(preparation.normalization, Normalization::Pending { assignments: None })) {
                return Err(invalid("protection-effects"));
            }
            // Edits, summary and record writes must be backed by a Variables receipt.
            if preparation.edited_count.is_some_and(|count| !within_history_limit(count))
                || ((preparation.edited_count.is_some() || preparation.supa_memory_written
                    || preparation.hypa_v2_written || preparation.hypa_v3_written || !preparation.records_written.is_empty())
                    && !matches!(preparation.effects.variables, EffectState::Settled { receipt: Some(_) }))
                || preparation.records_written.iter().any(|key| !preparation.record_units.contains(key)) {
                return Err(invalid("protection-effects"));
            }
            if preparation.record_units.len() > MAX_RECORD_UNITS
                || preparation.record_units.iter().enumerate().any(|(index, key)| record_unit(key, &record.target).is_none()
                    || preparation.record_units[..index].contains(key)) {
                return Err(invalid("protection-preparation"));
            }
            if preparation.pinned_phase().is_some() && (preparation.ready || record.execution.is_some() || record.phase == Phase::Reserved
                || (record.phase == Phase::Running && !matches!(preparation.normalization, Normalization::Settled { .. }))
                || record.attempt.as_ref().is_some_and(|attempt| !matches!(attempt.kind, AttemptKind::Effect { effect: SendEffect::Variables }))) {
                return Err(invalid("protection-preparation"));
            }
            // A stop never ends a send with an error as well.
            if preparation.stopped && preparation.error.is_some() { return Err(invalid("protection-preparation")); }
            if record.execution.as_ref().is_some_and(|execution| execution.dispatch_id.is_some())
                && [SendEffect::Interaction, SendEffect::Variables, SendEffect::Memory].into_iter().any(|effect| !effect_settled(record, effect)) {
                return Err(invalid("protection-effects"));
            }
        }
        if let Some(preparing) = &record.preparing {
            let Some(preparation) = &record.preparation else { return Err(invalid("protection-preparing")) };
            if matches!(record.phase, Phase::Reserved | Phase::Completed) || preparation.ready || record.execution.is_some()
                || !canonical_uuid(&preparing.lifecycle_id)
                || !record.owner.as_deref().is_some_and(canonical_uuid) || !record.session.as_deref().is_some_and(canonical_uuid)
                || record.checkpoint != 0 || record.output_hash.is_some()
                || record.attempt.as_ref().is_some_and(|attempt| matches!(attempt.kind, AttemptKind::Output { .. }))
                || (preparing.hard_cancel && preparing.cancel.is_none())
                || preparing.cancel.is_some_and(|reason| reason != CancelReason::User && !preparing.hard_cancel) {
                return Err(invalid("protection-preparing"));
            }
            let pinned = preparation.pinned_phase();
            let cancelled = matches!(preparing.completion, Some(PreparingCompletion::Cancelled { .. }));
            let valid_phase = match record.phase {
                Phase::Running | Phase::Stale => true,
                Phase::Failed => pinned == Some(Phase::Failed),
                Phase::Cancelled => pinned == Some(Phase::Cancelled) || (pinned.is_none() && (cancelled || preparing.hard_cancel)),
                Phase::Interrupted => pinned.is_none() && !cancelled,
                Phase::Reserved | Phase::Completed => false,
            };
            if !valid_phase { return Err(invalid("protection-preparing")); }
            if let Some(completion) = &preparing.completion {
                if preparation.pinned_phase().is_some()
                    || !matches!(preparation.normalization, Normalization::Settled { .. })
                    || !effect_settled(record, SendEffect::Interaction)
                    || record.attempt.as_ref().is_some_and(|attempt| !matches!(attempt.kind, AttemptKind::Effect { effect: SendEffect::Variables }))
                    || matches!(completion, PreparingCompletion::Ready if preparing.cancel.is_some())
                    || matches!(completion, PreparingCompletion::Cancelled { reason } if preparing.cancel != Some(*reason)) {
                    return Err(invalid("protection-preparing"));
                }
            }
        }
        if matches!(record.tool_write, Some(ToolWrite::Pending)) && !rowless_tools(record) { return Err(invalid("protection-execution")); }
        if let Some(receipt) = record.tool_receipt() {
            if !canonical_uuid(&receipt.request_id) || !digest(&receipt.digest) || receipt.revision <= target.expected_revision
                || !rowless_tools(record) && !record.execution.as_ref().is_some_and(|e| e.output_receipt.is_some()) {
                return Err(invalid("protection-execution"));
            }
        }
        if let Some(execution) = &record.execution {
            let ready = record.preparation.as_ref().is_some_and(|value| value.ready && matches!(value.normalization, Normalization::Settled { .. }));
            if record.phase == Phase::Reserved || !ready || !canonical_uuid(&execution.lifecycle_id)
                || execution.dispatch_id.as_deref().is_some_and(|id| !canonical_uuid(id))
                || (execution.dispatch_id.is_none() && execution.dispatch_attempts != 0)
                || (execution.igp_claimed && execution.output_receipt.as_ref().is_none_or(OutputReceipt::empty_choices))
                || execution.terminal.as_ref().is_some_and(|decision| !valid_decision(decision)
                    || (matches!(decision, TerminalDecision::Normal { .. }) && execution.dispatch_id.is_none())
                    || (matches!(decision, TerminalDecision::Normal { follow_up: Some(_), .. } | TerminalDecision::Normal { resend_chat: true, .. })
                        && !record.preparation.as_ref().is_some_and(|preparation| !preparation.streaming))) {
                return Err(invalid("protection-execution"));
            }
            if let Some(receipt) = &execution.output_receipt {
                if execution.dispatch_id.is_none() || !canonical_uuid(&receipt.request_id) || !digest(&receipt.intent_digest)
                    || receipt.receipt_revision <= target.expected_revision || receipt.source_sequence == 0
                    || receipt.source_sequence > record.checkpoint || !digest(&receipt.output_hash)
                    || record.output_hash.as_deref() != Some(receipt.output_hash.as_str()) {
                    return Err(invalid("protection-execution"));
                }
            }
        }
    }
    if reserved > MAX_RESERVED || active > MAX_ACTIVE || terminal > MAX_TERMINAL { return Err(invalid("protection-journal-limit")); }
    Ok(())
}

impl Journal {
    fn new() -> Self {
        Self { epoch: uuid::Uuid::new_v4().to_string(), high_water: 0, records: BTreeMap::new() }
    }

    fn record(&self, ticket: &Ticket) -> StoreResult<&Record> {
        if ticket.epoch != self.epoch { return Err(invalid("expired-ticket")); }
        if ticket.sequence.0 == 0 || ticket.sequence.0 > self.high_water { return Err(invalid("unknown-ticket")); }
        self.records.get(&ticket.sequence.0).ok_or_else(|| invalid("expired-ticket"))
    }

    fn prune(&mut self) {
        for (maximum, reserved) in [(MAX_RESERVED, true), (MAX_TERMINAL, false)] {
            let eligible: Vec<_> = self.records.iter().filter(|(_, record)| {
                record.attempt.is_none() && if reserved { record.phase == Phase::Reserved } else { record.phase.terminal() }
            }).map(|(sequence, _)| *sequence).collect();
            for sequence in eligible.iter().take(eligible.len().saturating_sub(maximum)) {
                self.records.remove(sequence);
            }
        }
    }
}

// The byte cap applies in SQL before the body is materialized.
fn read_journal_limited(db: &Connection, max_bytes: usize) -> StoreResult<Option<Journal>> {
    let body: Option<Option<String>> = db.query_row(
        "SELECT CASE WHEN length(CAST(value AS BLOB))<=?2 THEN value ELSE NULL END FROM device_settings WHERE key=?1",
        params![JOURNAL_KEY, i64::try_from(max_bytes).unwrap_or(i64::MAX)], |row| row.get(0)).optional()?;
    body.map(|body| decode_journal(&body.ok_or_else(|| invalid("protection-journal-limit"))?)).transpose()
}

fn read_journal(db: &Connection) -> StoreResult<Option<Journal>> {
    read_journal_limited(db, MAX_PROTECTION_JOURNAL_BYTES)
}

// The runs this build owns: a later build's journal holds none of them.
fn read_owned_journal(db: &Connection, max_bytes: usize) -> StoreResult<Option<Journal>> {
    match read_journal_limited(db, max_bytes) {
        Err(error) if error == invalid("journal-newer") => Ok(None),
        result => result,
    }
}

// Stores `next` at `sequence` with the terminal cleanup, then the pruned journal.
fn store_record(tx: &Connection, journal: &mut Journal, sequence: u64, next: &Record) -> StoreResult<()> {
    let mut stored = next.clone();
    let ended = stored.phase.terminal() && stored.attempt.is_none();
    if ended {
        if let Some(Preparation { normalization: Normalization::Pending { assignments }, .. }) = &mut stored.preparation {
            *assignments = None;
        }
    }
    journal.records.insert(sequence, stored);
    journal.prune();
    // The journal validates first, so a refused write deletes nothing.
    write_journal(tx, journal)?;
    if ended {
        tx.execute("DELETE FROM device_settings WHERE key=?1", [format!("{STREAM_PARTIAL_PREFIX}{}:{sequence}", journal.epoch)])?;
    }
    Ok(())
}

fn replace_record_in(tx: &Connection, ticket: &Ticket, previous: &Record, next: &Record, external_hard: Option<&AtomicBool>) -> StoreResult<()> {
    let mut journal = read_journal(tx)?.ok_or_else(|| invalid("expired-ticket"))?;
    if journal.record(ticket)? != previous { return Err(StoreError::CommitBusy); }
    require_preparing_admission(external_hard)?;
    store_record(tx, &mut journal, ticket.sequence.0, next)
}

/// Clears the attempt that waits on `request_id`, in the device transaction that removes its intent
/// once nothing of it was applied. `end_stale` ends a running record Stale, as a retargeted one does.
/// A journal this build cannot use stays as it is, and never fails the caller's commit.
pub(super) fn settle_unapplied_attempt(device: &Connection, library: &Connection, request_id: &str, end_stale: bool) -> StoreResult<()> {
    let named: Option<bool> = device.query_row("SELECT instr(value,?2)>0 FROM device_settings WHERE key=?1",
        params![JOURNAL_KEY, request_id], |row| row.get(0)).optional()?;
    if named != Some(true) { return Ok(()); }
    let mut journal = match read_journal(device) {
        Ok(Some(journal)) => journal,
        Ok(None) | Err(StoreError::Validation { .. }) => return Ok(()),
        Err(error) => return Err(error),
    };
    let Some((sequence, record)) = journal.records.iter()
        .find(|(_, record)| record.attempt.as_ref().is_some_and(|attempt| attempt.request_id == request_id))
        .map(|(sequence, record)| (*sequence, record.clone())) else { return Ok(()) };
    if record.target.library_identity != super::active_generation(library)? { return Ok(()); }
    let receipt: bool = library.query_row("SELECT EXISTS(SELECT 1 FROM lww_requests WHERE request_id=?1)", [request_id], |row| row.get(0))?;
    if receipt { return Ok(()); }
    let mut next = record;
    next.attempt = None;
    if (end_stale || super::lww::authority(device)? != next.target.binding_authority) && !next.phase.terminal() {
        next.phase = Phase::Stale;
    }
    match store_record(device, &mut journal, sequence, &next) {
        Err(StoreError::Validation { .. }) => Ok(()),
        result => result,
    }
}

fn write_journal(db: &Connection, journal: &Journal) -> StoreResult<()> {
    validate_protection_journal(journal)?;
    let body = encode_journal(journal)?;
    if body.len() > MAX_PROTECTION_JOURNAL_BYTES { return Err(invalid("protection-journal-limit")); }
    db.execute("INSERT INTO device_settings(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![JOURNAL_KEY, body])?;
    Ok(())
}

fn stream_partial_key(ticket: &Ticket) -> String {
    format!("{STREAM_PARTIAL_PREFIX}{}:{}", ticket.epoch, ticket.sequence.0)
}

fn read_stream_partial(db: &Connection, key: &str) -> StoreResult<Option<StreamPartial<'static>>> {
    let body: Option<Option<String>> = db.query_row(
        "SELECT CASE WHEN length(CAST(value AS BLOB))<=?2 THEN value END FROM device_settings WHERE key=?1",
        params![key, MAX_STREAM_PARTIAL_BYTES as i64], |row| row.get(0)).optional()?;
    let Some(body) = body else { return Ok(None) };
    let body = body.ok_or_else(|| invalid("stream-partial-limit"))?;
    let partial: StreamPartial<'static> = serde_json::from_str(&body).map_err(|_| invalid("stream-partial-format"))?;
    partial.validate()?;
    Ok(Some(partial))
}

fn stream_partial_execution(record: &Record) -> Option<&Execution> {
    record.execution.as_ref().filter(|execution| {
        record.phase == Phase::Running && record.attempt.is_none() && record.checkpoint == 0
            && record.preparation.as_ref().is_some_and(|preparation| preparation.streaming)
            && execution.dispatch_id.is_some() && execution.cancel.is_none() && execution.terminal.is_none()
            && execution.output_receipt.is_none()
    })
}

fn prune_stream_partials(db: &Connection, journal: &Journal) -> StoreResult<()> {
    let retained: Vec<_> = journal.records.iter().filter(|(_, record)| {
        record.phase == Phase::Running || record.attempt.is_some()
    }).map(|(sequence, _)| format!("{STREAM_PARTIAL_PREFIX}{}:{sequence}", journal.epoch)).collect();
    db.execute("DELETE FROM device_settings WHERE key GLOB ?1 AND key NOT IN (SELECT value FROM json_each(?2))",
        params![format!("{STREAM_PARTIAL_PREFIX}*"), serde_json::to_string(&retained)?])?;
    Ok(())
}

fn status(ticket: &Ticket, record: &Record) -> Status {
    let follow_up = match record.execution.as_ref().and_then(|execution| execution.terminal.as_ref()) {
        Some(TerminalDecision::Normal { follow_up, .. }) if record.phase == Phase::Completed => *follow_up,
        _ => None,
    };
    Status { ticket: ticket.clone(), phase: record.phase.clone(), message_id: record.message_id.clone(),
        continued_message_id: record.preparation.as_ref().and_then(|preparation| preparation.continued_message_id.clone()),
        follow_up,
        checkpoint: record.checkpoint.into(), committed_revision: record.committed_revision, pending_commit: record.attempt.is_some(),
        preparation_ready: record.preparation.as_ref().is_some_and(|value| value.ready),
        preparation_error: record.preparation.as_ref().and_then(|value| value.error.clone()),
        stopped: record.preparation.as_ref().is_some_and(|value| value.stopped),
        defer_streaming_display: record.preparation.as_ref().is_some_and(|value| value.defer_streaming_display),
        message_time: record.message_time }
}

fn history_count_before_output(record: &Record) -> i64 {
    record.preparation.as_ref().and_then(|preparation| preparation.edited_count).unwrap_or(record.initial_count)
}

fn continues(record: &Record) -> bool {
    record.preparation.as_ref().is_some_and(|preparation| preparation.mode.is_continue())
}

// A continuation claims the last row of the history the send prepared, including any start edits.
fn output_index(record: &Record) -> i64 { history_count_before_output(record) - i64::from(continues(record)) }

fn primary_sequence(record: &Record) -> u64 { if record.staged_choices { 2 } else { 1 } }

fn may_complete(record: &Record, sequence: u64) -> bool {
    !record.staged_choices || sequence == 2
        || (sequence == 3 && record.execution.as_ref().is_some_and(|run| run.igp_claimed))
}

fn same_generation_target(left: &Target, right: &Target) -> bool {
    left.character_id == right.character_id && left.conversation_id == right.conversation_id
        && left.library_identity == right.library_identity && left.binding_authority == right.binding_authority
}

fn reroll_matches(record: &Record, conversation: &Value) -> bool {
    record.preparation.as_ref().is_none_or(|preparation| match preparation.reroll_attempt.as_deref() {
        Some(attempt) => send_mode::generating_reroll(conversation) == Some(attempt),
        None => {
            let recovery = &conversation["rerollRecovery"];
            recovery.is_null() || recovery["phase"] == "prepared"
        }
    })
}

fn require_owner(record: &Record, owner: &Owner) -> StoreResult<()> {
    if record.session.as_deref() != Some(owner.session.as_str()) || record.owner.as_deref() != Some(owner.token.as_str()) {
        return Err(invalid("stale-owner"));
    }
    Ok(())
}

// Provider work and renderer callbacks never hold this gate. It covers only one issued store segment.
fn segment_gate(ticket: &Ticket) -> StoreResult<Arc<Mutex<()>>> {
    static GATES: OnceLock<Mutex<BTreeMap<String, Weak<Mutex<()>>>>> = OnceLock::new();
    let mut gates = GATES.get_or_init(|| Mutex::new(BTreeMap::new())).lock().map_err(|_| invalid("segment-poisoned"))?;
    gates.retain(|_, gate| gate.strong_count() > 0);
    let key = format!("{}:{}", ticket.epoch, ticket.sequence.0);
    if let Some(gate) = gates.get(&key).and_then(Weak::upgrade) { return Ok(gate); }
    let gate = Arc::new(Mutex::new(()));
    gates.insert(key, Arc::downgrade(&gate));
    Ok(gate)
}

struct DeviceBarrier { _connection: Connection }

// The blocking encoder prepares the CAS object without a store segment. Keep its pin until
// activation, including when a stopped owner never enters the publication segment.
pub(crate) struct PreparedInlay {
    job: DurableCasJob,
    outcome: CasReleaseOutcome,
    alias: super::AssetAlias,
    created_at: i64,
}

impl PreparedInlay {
    pub(crate) fn prepare(root: &std::path::Path, bytes: Vec<u8>, image: crate::native_media::InlayImageMetadata) -> StoreResult<Self> {
        if image.kind != "inlay" || image.inlay_type != "image" || image.key != image.name || image.size != bytes.len() as u64 {
            return Err(invalid("inlay-metadata"));
        }
        let created_at = i64::try_from(now_millis()?).map_err(|_| invalid("invalid-clock"))?;
        let cas = PayloadCas::new(root)?;
        let size = i64::try_from(image.size).map_err(|_| invalid("inlay-size"))?;
        let job = DurableCasJob::begin(root, &image.key, CasJobKind::DirectAssetOrInlayWrite, CasJobOwner::native_file_job(&image.key), created_at)?;
        let mut prepared = Self {
            job, outcome: CasReleaseOutcome::Aborted, created_at,
            alias: super::AssetAlias {
                key: image.key, object_hash: None, kind: image.kind, size, mime: image.mime, name: image.name, ext: image.ext,
                inlay_type: Some(image.inlay_type), width: image.width.map(i64::from), height: image.height.map(i64::from),
                metadata: json!({}),
            },
        };
        let object = prepared.job.prepare_bytes(&cas, &bytes, CasObjectRole::DirectObject)?;
        prepared.alias.object_hash = Some(object.content_hash);
        Ok(prepared)
    }
}

impl Drop for PreparedInlay {
    fn drop(&mut self) {
        if self.job.release(self.outcome).is_err() {
            crate::nlog!("warn", "Generated inlay CAS pin cleanup failed");
        }
    }
}

fn require_image_dispatch(record: &Record, owner: &Owner, lifecycle_id: &str, dispatch_id: &str) -> StoreResult<()> {
    require_owner(record, owner)?;
    let execution = record.execution.as_ref().ok_or_else(|| invalid("execution-evidence-lost"))?;
    if execution.lifecycle_id != lifecycle_id { return Err(invalid("stale-lifecycle")); }
    if execution.dispatch_id.as_deref() != Some(dispatch_id) { return Err(invalid("stale-dispatch")); }
    if record.phase != Phase::Running || record.attempt.is_some() || record.checkpoint != 0
        || execution.cancel.is_some() || execution.terminal.is_some() || execution.output_receipt.is_some()
        || !record.preparation.as_ref().is_some_and(|value| value.ready && !value.streaming) {
        return Err(invalid("execution-closed"));
    }
    Ok(())
}

fn row_hash(row: &Value) -> StoreResult<String> {
    Ok(risunest_sync_wire::hash(&serde_json::to_vec(row)?))
}

fn needs_history_id(row: &Value) -> bool { row.is_object() && row["chatId"].is_null() }

fn normalized_history_fits(messages: &[Value], max_bytes: usize) -> StoreResult<()> {
    let mut bytes = 0usize;
    for row in messages {
        let mut normalized;
        let value = if needs_history_id(row) {
            normalized = row.clone();
            normalized.as_object_mut().ok_or_else(|| invalid("invalid-message"))?
                .insert("chatId".into(), json!("00000000-0000-4000-8000-000000000000"));
            &normalized
        } else { row };
        bytes = bytes.checked_add(serde_json::to_vec(value)?.len()).ok_or_else(|| invalid("history-limit"))?;
        if bytes > max_bytes { return Err(invalid("history-limit")); }
    }
    Ok(())
}

fn preparation_ready(record: &Record) -> bool {
    record.preparation.as_ref().is_none_or(|value| value.ready && matches!(value.normalization, Normalization::Settled { .. }))
}

fn unit_fence(db: &Connection, parts: &[&str]) -> StoreResult<Option<UnitFence>> {
    let key = UnitKey::new(parts).map_err(|_| invalid("invalid-target"))?;
    Ok(db.query_row("SELECT stamp,version FROM lww_units WHERE key=?1", [key.as_str()],
        |row| Ok(UnitFence { stamp: row.get(0)?, version: row.get(1)? })).optional()?)
}

fn tool_calls_fence(db: &Connection, target: &Target) -> StoreResult<Option<UnitFence>> {
    unit_fence(db, &["conversation", &target.character_id, &target.conversation_id, "toolCalls"])
}

fn capture_fence(db: &Connection, target: &Target, count: i64) -> StoreResult<Fence> {
    Ok(Fence {
        character: unit_fence(db, &["exists", "character", &target.character_id])?,
        conversation: unit_fence(db, &["exists", "conversation", &target.character_id, &target.conversation_id])?,
        messages: unit_fence(db, &["messages", &target.character_id, &target.conversation_id])?, count,
    })
}

fn normalization_commit(target: &Target, offset: usize, messages: &[Value], assignments: &[IdAssignment], expected_revision: i64, request_id: &str) -> StoreResult<WorkingSetCommit> {
    let expected_indices: Vec<_> = messages.iter().enumerate().filter_map(|(index, row)| needs_history_id(row).then_some(offset + index)).collect();
    if assignments.iter().map(|entry| entry.index).collect::<Vec<_>>() != expected_indices { return Err(invalid("assignment-integrity")); }
    let mut ranges: Vec<(usize, Vec<Value>)> = Vec::new();
    for assignment in assignments {
        let row = &messages[assignment.index - offset];
        if row_hash(row)? != assignment.original_hash || !canonical_uuid(&assignment.id) { return Err(invalid("assignment-integrity")); }
        let mut row = row.clone();
        row.as_object_mut().ok_or_else(|| invalid("invalid-message"))?.insert("chatId".into(), json!(assignment.id));
        match ranges.last_mut() {
            Some((start, rows)) if *start + rows.len() == assignment.index => rows.push(row),
            _ => ranges.push((assignment.index, vec![row])),
        }
    }
    Ok(WorkingSetCommit {
        expected_revision, request_id: Some(request_id.into()), binding_authority: Some(target.binding_authority),
        conversations: Some(ranges.into_iter().map(|(start, messages)| ConversationMutation::ReplaceRange {
            character_id: target.character_id.clone(), conversation_id: target.conversation_id.clone(),
            start: start as i64, delete_count: messages.len() as i64, messages, conversation: None, configured_index: None,
        }).collect()), ..Default::default()
    })
}

fn projection_identity(db: &Connection) -> StoreResult<ProjectionIdentity> {
    let identity = super::sync_selection::identity(db)?;
    Ok(ProjectionIdentity { store_id: identity.store_id, library_epoch: identity.library_epoch,
        generation: identity.generation, selection_epoch: identity.selection_epoch })
}

fn original_id_state(row: &Value) -> OriginalIdState {
    match row.get("chatId") { None => OriginalIdState::Missing, Some(Value::Null) => OriginalIdState::Null, _ => OriginalIdState::Present }
}

fn normalization_evidence(record: &Record) -> StoreResult<NormalizationEvidence> {
    Ok(match &record.preparation.as_ref().ok_or_else(|| invalid("preparation-required"))?.normalization {
        Normalization::Pending { .. } if record.phase.terminal() && record.attempt.is_none() => NormalizationEvidence::NoIdEffects,
        Normalization::Pending { .. } => NormalizationEvidence::Pending,
        Normalization::Settled { receipt: None } => NormalizationEvidence::NoIdEffects,
        Normalization::Settled { receipt: Some((request_id, intent_digest, receipt_revision)) } => {
            if !canonical_uuid(request_id) || !digest(intent_digest) || *receipt_revision <= record.target.expected_revision {
                return Err(invalid("receipt-integrity"));
            }
            NormalizationEvidence::Recorded(NormalizationReceipt { target: record.target.clone(), request_id: request_id.clone(),
                intent_digest: intent_digest.clone(), receipt_revision: *receipt_revision })
        }
    })
}

fn normalization_receipt_matches(db: &Connection, receipt: &NormalizationReceipt) -> StoreResult<bool> {
    let actual: Option<(String, i64)> = db.query_row("SELECT digest,revision FROM lww_requests WHERE request_id=?1",
        [&receipt.request_id], |row| Ok((row.get(0)?, row.get(1)?))).optional()?;
    Ok(actual == Some((receipt.intent_digest.clone(), receipt.receipt_revision)))
}

fn projection_count(db: &Connection, target: &Target) -> StoreResult<Option<i64>> {
    Ok(db.query_row("SELECT message_count FROM conversations WHERE generation=?1 AND character_id=?2 AND conversation_id=?3",
        params![target.library_identity, target.character_id, target.conversation_id], |row| row.get(0)).optional()?)
}

fn unavailable(reason: ProjectionUnavailable) -> NormalizationMapping { NormalizationMapping::Unavailable(reason) }

#[derive(Clone, Copy)]
struct ProjectionLimits { history_rows: usize, history_bytes: usize, resident_rows: usize }

const PROJECTION_LIMITS: ProjectionLimits = ProjectionLimits {
    history_rows: MAX_HISTORY_MESSAGES as usize, history_bytes: MAX_HISTORY_BYTES, resident_rows: MAX_PROJECTION_ROWS,
};

impl PersistentStore {
    fn generation_projection_record(&self, ticket: &Ticket) -> StoreResult<Record> {
        let journal = read_journal(self.device_store()?.connection())?.ok_or_else(|| invalid("expired-ticket"))?;
        validate_protection_journal(&journal)?;
        Ok(journal.record(ticket)?.clone())
    }

    fn generation_projection_rows(&self, target: &Target, lease: &GenerationLease, start: usize, count: usize,
        max_rows: usize, max_bytes: usize) -> StoreResult<Result<Vec<Value>, ProjectionUnavailable>> {
        if count > max_rows { return Ok(Err(ProjectionUnavailable::Limit)); }
        let mut rows = Vec::new();
        let mut bytes = 0usize;
        while rows.len() < count {
            let Some(page) = self.read_conversation_window(&ConversationWindowQuery {
                character_id: target.character_id.clone(), conversation_id: target.conversation_id.clone(),
                start_index: Some((start + rows.len()) as i64), limit: Some((count - rows.len()).min(128) as i64),
                anchor_message_id: None, anchor_occurrence: None, before: None, after: None, skip_parser_work: None,
            }, Some(&lease.token))? else { return Ok(Err(ProjectionUnavailable::HistoryChanged)) };
            if page.revision != lease.revision || page.value.messages.is_empty() { return Ok(Err(ProjectionUnavailable::HistoryChanged)); }
            for row in &page.value.messages {
                let Some(next) = bytes.checked_add(serde_json::to_vec(row)?.len()) else { return Ok(Err(ProjectionUnavailable::Limit)) };
                bytes = next;
                if bytes > max_bytes { return Ok(Err(ProjectionUnavailable::Limit)); }
            }
            rows.extend(page.value.messages);
        }
        Ok(Ok(rows))
    }

    fn generation_projection_witness_rows(&self, target: &Target, lease: &GenerationLease, indices: impl IntoIterator<Item = usize>,
        mut max_bytes: usize) -> StoreResult<Result<Vec<OriginalRowWitness>, ProjectionUnavailable>> {
        let mut witnesses = Vec::new();
        for index in indices {
            let rows = match self.generation_projection_rows(target, lease, index, 1, 1, max_bytes)? {
                Ok(rows) => rows,
                Err(reason) => return Ok(Err(reason)),
            };
            let row = &rows[0];
            max_bytes -= serde_json::to_vec(row)?.len();
            witnesses.push(OriginalRowWitness { original_index: index, row_hash: row_hash(row)?, id_state: original_id_state(row) });
        }
        Ok(Ok(witnesses))
    }

    pub(crate) fn generation_capture_normalization_witness(&self, ticket: &Ticket, original: &GenerationLease, indices: &[usize]) -> StoreResult<NormalizationWitness> {
        self.generation_capture_normalization_witness_limited(ticket, original, indices, PROJECTION_LIMITS)
    }

    fn generation_capture_normalization_witness_limited(&self, ticket: &Ticket, original: &GenerationLease, indices: &[usize], limits: ProjectionLimits) -> StoreResult<NormalizationWitness> {
        let gate = segment_gate(ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let record = self.generation_projection_record(ticket)?;
        if record.preparation.is_none() { return Err(invalid("preparation-required")); }
        if indices.len() > limits.resident_rows { return Err(invalid("projection-limit")); }
        if !self.revision_leases.contains_key(&original.token) { return Err(invalid("projection-lease-unavailable")); }
        let (db, read) = self.read_view(Some(&original.token))?;
        if read.revision != original.revision || original.revision != record.target.expected_revision { return Err(invalid("projection-stale-lease")); }
        let identity = projection_identity(db)?;
        if identity != projection_identity(&self.connection)? || identity.generation != record.target.library_identity
            || self.lww_binding_authority()? != record.target.binding_authority { return Err(invalid("projection-identity")); }
        let count = projection_count(db, &record.target)?.ok_or_else(|| invalid("projection-history"))?;
        if count != record.initial_count || count < 0 { return Err(invalid("projection-history")); }
        let count = usize::try_from(count).map_err(|_| invalid("projection-limit"))?;
        if indices.iter().any(|index| *index >= count) || indices.windows(2).any(|pair| pair[0] >= pair[1]) { return Err(invalid("projection-witness")); }
        let projection_error = |reason| invalid(if reason == ProjectionUnavailable::Limit { "projection-limit" } else { "projection-history" });
        let rows = if record.preparation.as_ref().and_then(|value| value.window).is_some() {
            self.generation_projection_witness_rows(&record.target, original, indices.iter().copied(), limits.history_bytes)?
                .map_err(projection_error)?
        } else {
            if count > MAX_HISTORY_MESSAGES as usize || count > limits.history_rows { return Err(invalid("projection-limit")); }
            let rows = self.generation_projection_rows(&record.target, original, 0, count, limits.history_rows, limits.history_bytes)?
                .map_err(projection_error)?;
            indices.iter().map(|index| Ok(OriginalRowWitness { original_index: *index,
                row_hash: row_hash(&rows[*index])?, id_state: original_id_state(&rows[*index]) })).collect::<StoreResult<Vec<_>>>()?
        };
        if identity != projection_identity(&self.connection)? || self.lww_binding_authority()? != record.target.binding_authority { return Err(invalid("projection-identity")); }
        Ok(NormalizationWitness { ticket: ticket.clone(), target: record.target, identity,
            original_revision: original.revision, original_count: count, rows })
    }

    pub(crate) fn generation_resolve_normalization(&mut self, ticket: &Ticket) -> StoreResult<NormalizationResolution> {
        let previous = self.generation_projection_record(ticket)?;
        if self.library_identity()? != previous.target.library_identity || self.lww_binding_authority()? != previous.target.binding_authority {
            return Ok(NormalizationResolution { status: status(ticket, &previous), evidence: normalization_evidence(&previous)? });
        }
        self.generation_recover(ticket)?;
        let gate = segment_gate(ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let record = self.generation_projection_record(ticket)?;
        let mut evidence = normalization_evidence(&record)?;
        if let NormalizationEvidence::Recorded(receipt) = &evidence {
            if self.library_identity()? == record.target.library_identity && self.lww_binding_authority()? == record.target.binding_authority {
                if self.revision()? < receipt.receipt_revision || !normalization_receipt_matches(&self.connection, receipt)? { return Err(invalid("receipt-integrity")); }
                evidence = NormalizationEvidence::Verified(receipt.clone());
            }
        }
        if self.library_identity()? != record.target.library_identity || self.lww_binding_authority()? != record.target.binding_authority {
            evidence = normalization_evidence(&record)?;
        }
        Ok(NormalizationResolution { status: status(ticket, &record), evidence })
    }

    pub(crate) fn generation_project_normalization(&self, ticket: &Ticket, witness: &NormalizationWitness,
        original: &GenerationLease, current: &GenerationLease) -> StoreResult<NormalizationProjectionResult> {
        self.generation_project_normalization_limited(ticket, witness, original, current, PROJECTION_LIMITS)
    }

    fn generation_project_normalization_limited(&self, ticket: &Ticket, witness: &NormalizationWitness,
        original: &GenerationLease, current: &GenerationLease, limits: ProjectionLimits) -> StoreResult<NormalizationProjectionResult> {
        let gate = segment_gate(ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let record = match self.generation_projection_record(ticket) {
            Ok(record) => record,
            Err(StoreError::Validation { message }) if message == "native-generation:expired-ticket" => return Ok(NormalizationProjectionResult {
                status: None, evidence: NormalizationEvidence::Unknown, mapping: unavailable(ProjectionUnavailable::ExpiredTicket),
            }),
            Err(error) => return Err(error),
        };
        let mut evidence = normalization_evidence(&record)?;
        let mut mapping = self.generation_normalization_mapping(ticket, &record, witness, original, current, limits, &mut evidence)?;
        if witness.identity != projection_identity(&self.connection)? || self.lww_binding_authority()? != record.target.binding_authority {
            evidence = normalization_evidence(&record)?;
            mapping = unavailable(ProjectionUnavailable::IdentityChanged);
        }
        Ok(NormalizationProjectionResult { status: Some(status(ticket, &record)), evidence, mapping })
    }

    fn generation_normalization_mapping(&self, ticket: &Ticket, record: &Record, witness: &NormalizationWitness,
        original: &GenerationLease, current: &GenerationLease, limits: ProjectionLimits, evidence: &mut NormalizationEvidence) -> StoreResult<NormalizationMapping> {
        use ProjectionUnavailable as U;
        if record.attempt.is_some() || matches!(evidence, NormalizationEvidence::Pending) { return Ok(unavailable(U::Pending)); }
        if witness.ticket != *ticket || witness.target != record.target || witness.original_revision != record.target.expected_revision
            || i64::try_from(witness.original_count).ok() != Some(record.initial_count) { return Ok(unavailable(U::InvalidWitness)); }
        if witness.rows.len() > limits.resident_rows { return Ok(unavailable(U::Limit)); }
        if witness.rows.iter().any(|row| row.original_index >= witness.original_count || !digest(&row.row_hash))
            || witness.rows.windows(2).any(|pair| pair[0].original_index >= pair[1].original_index) { return Ok(unavailable(U::InvalidWitness)); }
        if !self.revision_leases.contains_key(&original.token) || !self.revision_leases.contains_key(&current.token) { return Ok(unavailable(U::LeaseUnavailable)); }
        let (old_db, old_read) = self.read_view(Some(&original.token))?;
        let (new_db, new_read) = self.read_view(Some(&current.token))?;
        if old_read.revision != original.revision || original.revision != record.target.expected_revision || new_read.revision != current.revision
            || current.revision < original.revision { return Ok(unavailable(U::StaleLease)); }
        let identity = projection_identity(old_db)?;
        if identity != witness.identity || identity != projection_identity(new_db)? || identity != projection_identity(&self.connection)?
            || identity.generation != record.target.library_identity || self.lww_binding_authority()? != record.target.binding_authority { return Ok(unavailable(U::IdentityChanged)); }
        let window = record.preparation.as_ref().and_then(|value| value.window);
        let start = window.map_or(0, |window| window.start);
        let Some(loaded_rows) = witness.original_count.checked_sub(start) else { return Ok(unavailable(U::InvalidWitness)); };
        let max_rows = if window.is_some() { MAX_WINDOW_MESSAGES } else { MAX_HISTORY_MESSAGES as usize };
        if loaded_rows > max_rows || loaded_rows > limits.history_rows { return Ok(unavailable(U::Limit)); }
        let prefix_witnesses: Vec<_> = witness.rows.iter().take_while(|row| row.original_index < start).collect();
        if !prefix_witnesses.is_empty() {
            let expected = match self.generation_projection_witness_rows(&record.target, original,
                prefix_witnesses.iter().map(|row| row.original_index), limits.history_bytes)? {
                Ok(rows) => rows, Err(reason) => return Ok(unavailable(reason)),
            };
            if !prefix_witnesses.into_iter().eq(expected.iter()) { return Ok(unavailable(U::InvalidWitness)); }
        }
        let suffix_witnesses = || witness.rows.iter().skip_while(|row| row.original_index < start);
        let receipt = match evidence {
            NormalizationEvidence::NoIdEffects => {
                if window.is_some() {
                    let Some(count) = projection_count(new_db, &record.target)? else { return Ok(unavailable(U::HistoryChanged)); };
                    if capture_fence(new_db, &record.target, count)? != record.fence { return Ok(unavailable(U::MessageFenceChanged)); }
                }
                let rows = match self.generation_projection_rows(&record.target, original, start, loaded_rows, limits.history_rows, limits.history_bytes)? {
                    Ok(rows) => rows, Err(reason) => return Ok(unavailable(reason)),
                };
                for row in suffix_witnesses() {
                    if row.row_hash != row_hash(&rows[row.original_index - start])? || row.id_state != original_id_state(&rows[row.original_index - start]) { return Ok(unavailable(U::InvalidWitness)); }
                }
                return Ok(NormalizationMapping::NoIdEffects);
            }
            NormalizationEvidence::Recorded(receipt) => receipt.clone(),
            _ => return Ok(unavailable(U::Pending)),
        };
        if current.revision < receipt.receipt_revision { return Ok(unavailable(U::StaleLease)); }
        if !normalization_receipt_matches(new_db, &receipt)? { return Ok(unavailable(U::ReceiptIntegrity)); }
        *evidence = NormalizationEvidence::Verified(receipt.clone());
        let count = record.initial_count;
        let replaced = (record.checkpoint > 0 && continues(record)).then(|| output_index(record));
        let Some(current_count) = projection_count(new_db, &record.target)? else { return Ok(unavailable(U::HistoryChanged)) };
        if count < 0 || projection_count(old_db, &record.target)? != Some(count) { return Ok(unavailable(U::HistoryChanged)); }
        let current_fence = capture_fence(new_db, &record.target, current_count)?;
        if current_fence != record.fence || current_fence.character.is_none() || current_fence.conversation.is_none() { return Ok(unavailable(U::MessageFenceChanged)); }
        let Some(message_fence) = &current_fence.messages else { return Ok(unavailable(U::MessageFenceChanged)) };
        // Variables, Memory and tool records can commit after normalization without changing any message row.
        let latest_effect = record.preparation.as_ref().and_then(|preparation| [SendEffect::Variables, SendEffect::Memory].into_iter()
            .filter_map(|effect| match preparation.effects.get(effect) {
                EffectState::Settled { receipt: Some((_, _, revision)) } => Some(*revision),
                _ => None,
            }).max()).max(record.tool_receipt().map(|receipt| receipt.revision));
        if record.checkpoint == 0 {
            if message_fence.version != receipt.request_id || current_count != count
                || record.committed_revision != Some(latest_effect.unwrap_or(receipt.receipt_revision)) { return Ok(unavailable(U::MessageFenceChanged)); }
        } else {
            let Some(revision) = record.committed_revision else { return Ok(unavailable(U::ReceiptIntegrity)) };
            if current.revision < revision { return Ok(unavailable(U::StaleLease)); }
            if current_count != count.checked_add(i64::from(replaced.is_none())).ok_or_else(|| invalid("history-limit"))? || message_fence.version == receipt.request_id
                || !canonical_uuid(&message_fence.version) || revision <= receipt.receipt_revision { return Ok(unavailable(U::MessageFenceChanged)); }
            let output_receipt: Option<(String, i64)> = new_db.query_row("SELECT digest,revision FROM lww_requests WHERE request_id=?1",
                [&message_fence.version], |row| Ok((row.get(0)?, row.get(1)?))).optional()?;
            if !output_receipt.is_some_and(|(hash, actual)| digest(&hash) && actual == revision) { return Ok(unavailable(U::ReceiptIntegrity)); }
            let slot = usize::try_from(output_index(record)).map_err(|_| invalid("history-limit"))?;
            let output = match self.generation_projection_rows(&record.target, current, slot, 1, 1, MAX_OUTPUT_BYTES + 4096)? {
                Ok(rows) => rows, Err(reason) => return Ok(unavailable(reason)),
            };
            if output[0]["chatId"].as_str() != Some(record.message_id.as_str())
                || output[0]["data"].as_str().map(|text| risunest_sync_wire::hash(text.as_bytes())) != record.output_hash { return Ok(unavailable(U::HistoryChanged)); }
        }
        let old = match self.generation_projection_rows(&record.target, original, start, loaded_rows, limits.history_rows, limits.history_bytes)? {
            Ok(rows) => rows, Err(reason) => return Ok(unavailable(reason)),
        };
        let new = match self.generation_projection_rows(&record.target, current, start, loaded_rows, limits.history_rows, limits.history_bytes)? {
            Ok(rows) => rows, Err(reason) => return Ok(unavailable(reason)),
        };
        for row in suffix_witnesses() {
            if row.row_hash != row_hash(&old[row.original_index - start])? || row.id_state != original_id_state(&old[row.original_index - start]) { return Ok(unavailable(U::InvalidWitness)); }
        }
        let mut ids: std::collections::BTreeSet<String> = old.iter().filter_map(|row| row["chatId"].as_str().map(str::to_owned)).collect();
        ids.insert(record.message_id.clone());
        let mut assignments = Vec::new();
        for (index, (old, new)) in old.iter().zip(&new).enumerate() {
            let absolute = start + index;
            let replaced = replaced == Some(absolute as i64);
            let mut expected = old.clone();
            if needs_history_id(old) {
                let id = if replaced {
                    record.preparation.as_ref().and_then(|preparation| preparation.continued_message_id.as_deref())
                } else { new["chatId"].as_str() };
                let Some(id) = id else { return Ok(unavailable(U::HistoryChanged)) };
                if !canonical_uuid(id) || !ids.insert(id.to_owned()) { return Ok(unavailable(U::HistoryChanged)); }
                let Some(object) = expected.as_object_mut() else { return Ok(unavailable(U::HistoryChanged)) };
                object.insert("chatId".into(), json!(id));
                assignments.push(IdAssignment { index: absolute, original_hash: row_hash(old)?, id: id.into() });
            }
            if !replaced && expected != *new { return Ok(unavailable(U::HistoryChanged)); }
        }
        if assignments.is_empty() { return Ok(unavailable(U::ReceiptIntegrity)); }
        let commit = normalization_commit(&record.target, start, &old, &assignments, receipt.receipt_revision.checked_sub(1).ok_or_else(|| invalid("receipt-integrity"))?, &receipt.request_id)?;
        if super::lww::commit_intent_digest(&commit)? != receipt.intent_digest { return Ok(unavailable(U::ReceiptIntegrity)); }
        let rows = witness.rows.iter().filter(|row| replaced != Some(row.original_index as i64))
            .filter_map(|row| assignments.binary_search_by_key(&row.original_index, |entry| entry.index).ok().map(|index| {
                NormalizedResidentRow { original_index: row.original_index, current_index: row.original_index,
                    original_row_hash: row.row_hash.clone(), original_id_state: row.id_state.clone(), assigned_id: assignments[index].id.clone() }
            })).collect();
        Ok(NormalizationMapping::Mapped(NormalizationProjection { baseline_revision: original.revision, receipt_revision: receipt.receipt_revision,
            projected_revision: current.revision, original_count: count as usize, current_count: current_count as usize,
            prefix_count: usize::try_from(replaced.unwrap_or(count)).map_err(|_| invalid("history-limit"))?, rows }))
    }

    fn generation_record(&self, ticket: &Ticket) -> StoreResult<Record> {
        let journal = read_journal(self.device_store()?.connection())?.ok_or_else(|| invalid("expired-ticket"))?;
        Ok(journal.record(ticket)?.clone())
    }

    fn generation_replace_record(&mut self, ticket: &Ticket, previous: &Record, next: &Record) -> StoreResult<()> {
        self.generation_replace_record_checked(ticket, previous, next, None)
    }

    fn generation_replace_record_checked(&mut self, ticket: &Ticket, previous: &Record, next: &Record,
        external_hard: Option<&AtomicBool>) -> StoreResult<()> {
        let tx = self.device_store_mut()?.transaction()?;
        let mut journal = read_journal(&tx)?.ok_or_else(|| invalid("expired-ticket"))?;
        if journal.record(ticket)? != previous { return Err(StoreError::CommitBusy); }
        #[cfg(test)]
        if external_hard.is_some() {
            BEFORE_PREPARING_JOURNAL_ADMISSION.with(|hook| hook.borrow_mut().take()).map(|hook| hook());
        }
        require_preparing_admission(external_hard)?;
        store_record(&tx, &mut journal, ticket.sequence.0, next)?;
        tx.commit()?;
        Ok(())
    }

    fn generation_snapshot(&mut self, target: &Target, history: bool) -> StoreResult<(StoredHistory, Fence)> {
        self.generation_snapshot_limited(target, history, MAX_HISTORY_MESSAGES, MAX_HISTORY_BYTES)
    }

    fn generation_record_history(&mut self, record: &Record) -> StoreResult<(StoredHistory, Fence)> {
        self.generation_read_history(&record.target, HistoryRead::recorded(record), MAX_HISTORY_MESSAGES, MAX_HISTORY_BYTES)
    }

    fn generation_snapshot_limited(&mut self, target: &Target, history: bool, max_messages: i64, max_bytes: usize) -> StoreResult<(StoredHistory, Fence)> {
        let history = if history { HistoryRead::Complete } else { HistoryRead::Metadata };
        self.generation_read_history(target, history, max_messages, max_bytes)
    }

    fn generation_read_history(&mut self, target: &Target, history: HistoryRead<'_>, max_messages: i64, max_bytes: usize) -> StoreResult<(StoredHistory, Fence)> {
        self.generation_history_on_lease(target, |store, lease| store.generation_snapshot_at_lease(target, history, max_messages, max_bytes, lease))
    }

    fn generation_current_lease(&mut self, target: &Target) -> StoreResult<String> {
        let mut retries = 0;
        loop {
            if self.lww_binding_authority()? != target.binding_authority || self.library_identity()? != target.library_identity {
                return Err(invalid("stale-target"));
            }
            let revision = self.revision()?;
            #[cfg(test)]
            BEFORE_GENERATION_LEASE.with(|hook| hook.borrow_mut().take()).map(|hook| hook());
            match self.acquire_revision(revision) {
                Ok(snapshot) => return Ok(snapshot.lease),
                Err(StoreError::RevisionConflict { .. }) if retries < MAX_REVISION_RETRIES => retries += 1,
                Err(error) => return Err(error),
            }
        }
    }

    fn generation_history_on_lease<T>(&mut self, target: &Target, read: impl FnOnce(&Self, &str) -> StoreResult<T>) -> StoreResult<T> {
        let lease = self.generation_current_lease(target)?;
        let result = read(self, &lease);
        let released = self.release_revision(&lease);
        match result { Ok(value) => { released?; Ok(value) }, Err(error) => { let _ = released; Err(error) } }
    }

    fn generation_output_row(&self, target: &Target, index: i64, lease: &str) -> StoreResult<Value> {
        if index < 0 { return Err(invalid("continue-empty-conversation")); }
        let page = self.read_conversation_window(&ConversationWindowQuery {
            character_id: target.character_id.clone(), conversation_id: target.conversation_id.clone(),
            start_index: Some(index), limit: Some(1), anchor_message_id: None,
            anchor_occurrence: None, before: None, after: None, skip_parser_work: None,
        }, Some(lease))?.ok_or_else(|| invalid("missing-output"))?;
        page.value.messages.into_iter().next().filter(Value::is_object).ok_or_else(|| invalid("missing-output"))
    }

    fn generation_output_view(&mut self, record: &Record, read_row: bool) -> StoreResult<(StoredHistory, Fence, Option<Value>)> {
        if !read_row {
            return self.generation_snapshot(&record.target, false).map(|(history, fence)| (history, fence, None));
        }
        self.generation_history_on_lease(&record.target, |store, lease| {
            let (history, fence) = store.generation_snapshot_at_lease(&record.target, HistoryRead::Metadata,
                MAX_HISTORY_MESSAGES, MAX_HISTORY_BYTES, lease)?;
            let row = if fence == record.fence && reroll_matches(record, &history.conversation) {
                Some(store.generation_output_row(&record.target, output_index(record), lease)?)
            } else { None };
            Ok((history, fence, row))
        })
    }

    fn generation_snapshot_at_lease(&self, target: &Target, history: HistoryRead<'_>, max_messages: i64, max_bytes: usize, lease: &str) -> StoreResult<(StoredHistory, Fence)> {
        let (db, read) = self.read_view(Some(lease))?;
        if read.generation != target.library_identity { return Err(invalid("stale-target")); }
        let character = self.read_character(&target.character_id, Some(lease))?.ok_or_else(|| invalid("missing-character"))?.value;
        if character.get("type").and_then(Value::as_str) != Some("character") { return Err(invalid("unsupported-character")); }
        let metadata = self.read_conversation_metadata(&target.character_id, &target.conversation_id, Some(lease))?
            .ok_or_else(|| invalid("missing-conversation"))?.value;
        let fence = capture_fence(db, target, metadata.total_messages)?;
        let mut messages = Vec::new();
        // A concurrent edit can move the absolute window past EOF or over its cap.
        // Return the changed fence to the caller before interpreting that obsolete range.
        if !matches!(history, HistoryRead::Metadata)
            && !matches!(history, HistoryRead::Suffix(_, expected) if *expected != fence)
            && !matches!(history, HistoryRead::AfterReply(record) if record.fence != fence) {
            let total = usize::try_from(metadata.total_messages).map_err(|_| invalid("history-gap"))?;
            let start = history.window().map_or(0, |window| window.start);
            // The owned output has its own byte limit. Keep the original caps on every preceding row.
            let end = match history {
                HistoryRead::AfterReply(record) => {
                    let index = usize::try_from(output_index(record)).map_err(|_| invalid("history-gap"))?;
                    if index.checked_add(1) != Some(total) { return Err(invalid("stale-output")); }
                    index
                }
                _ => total,
            };
            let count = end.checked_sub(start).ok_or_else(|| invalid("history-gap"))?;
            let (max_messages, max_bytes) = if history.window().is_some() {
                (MAX_WINDOW_MESSAGES, MAX_WINDOW_BYTES)
            } else {
                (max_messages as usize, max_bytes)
            };
            if count > max_messages { return Err(invalid("history-limit")); }
            let mut bytes = 0usize;
            while messages.len() < count {
                let page = self.read_conversation_window(&ConversationWindowQuery {
                    character_id: target.character_id.clone(), conversation_id: target.conversation_id.clone(),
                    start_index: Some((start + messages.len()) as i64), limit: Some((count - messages.len()).min(128) as i64), anchor_message_id: None,
                    anchor_occurrence: None, before: None, after: None, skip_parser_work: None,
                }, Some(lease))?.ok_or_else(|| invalid("missing-conversation"))?.value;
                if page.messages.is_empty() { return Err(invalid("history-gap")); }
                for message in &page.messages {
                    bytes = bytes.checked_add(serde_json::to_vec(message)?.len()).ok_or_else(|| invalid("history-limit"))?;
                    if bytes > max_bytes { return Err(invalid("history-limit")); }
                }
                messages.extend(page.messages);
            }
            if let HistoryRead::AfterReply(record) = history {
                let row = self.generation_output_row(target, output_index(record), lease)?;
                if row["chatId"].as_str() != Some(&record.message_id)
                    || row["data"].as_str().is_none_or(|text| text.len() > MAX_OUTPUT_BYTES
                        || record.output_hash.as_deref() != Some(&risunest_sync_wire::hash(text.as_bytes()))) {
                    return Err(invalid("stale-output"));
                }
                messages.push(row);
            }
        }
        Ok((StoredHistory { revision: read.revision, character, conversation: metadata.conversation, messages, window: history.window() }, fence))
    }

    pub(crate) fn generation_preparation_snapshot(&mut self, intent: &OllamaIntent) -> StoreResult<PreparationSnapshot> {
        self.generation_preparation_snapshot_fenced(intent, MAX_HISTORY_MESSAGES, MAX_HISTORY_BYTES, |_, _| Ok(()))
            .map(|(snapshot, _)| snapshot)
    }

    fn generation_preparation_snapshot_fenced<E: From<StoreError>>(&mut self, intent: &OllamaIntent, max_messages: i64,
        max_bytes: usize, precheck: impl FnOnce(&Value, &Value) -> Result<(), E>) -> Result<(PreparationSnapshot, Fence), E>
    {
        self.generation_on_reservation_lease(intent, |store, lease, root, preset| {
            precheck(&root, &preset)?;
            Ok(store.generation_preparation_with_records(intent, lease, HistoryRead::Complete, max_messages, max_bytes, root, preset)?)
        })
    }

    fn generation_on_reservation_lease<T, E: From<StoreError>>(&mut self, intent: &OllamaIntent,
        read: impl FnOnce(&Self, &str, Value, Value) -> Result<T, E>,
    ) -> Result<T, E> {
        let target = &intent.target;
        if target.character_id.is_empty() || target.conversation_id.is_empty() || target.character_id.len() > 512 || target.conversation_id.len() > 512 {
            return Err(invalid("invalid-target").into());
        }
        if intent.effective_preset_id.is_empty() || intent.effective_preset_id.len() > 512 {
            return Err(invalid("invalid-preset").into());
        }
        if self.lww_binding_authority()? != target.binding_authority || self.library_identity()? != target.library_identity {
            return Err(invalid("stale-target").into());
        }
        let lease = self.acquire_revision(target.expected_revision)?.lease;
        let result = (|| {
            let (root, preset) = self.generation_bound_provider_records(intent, &lease)?;
            read(self, &lease, root, preset)
        })();
        let released = self.release_revision(&lease);
        match result { Ok(value) => { released?; Ok(value) }, Err(error) => Err(error) }
    }

    fn generation_reservation_snapshot(&mut self, intent: &OllamaIntent, max_messages: i64, max_bytes: usize)
        -> Result<(PreparationSnapshot, Fence, Option<HypaV3WindowRecord>), GenerationError>
    {
        use crate::native_generation::service::{history_window_selector, plan_hypa_v3_window, precheck_provider};

        let Some(request) = intent.history_window else {
            return self.generation_preparation_snapshot_fenced(intent, max_messages, max_bytes, |root, preset| precheck_provider(root, preset, intent.mode, intent.host.as_ref()))
                .map(|(snapshot, fence)| (snapshot, fence, None));
        };
        if !request.multiplier.is_finite() || request.multiplier < 1.0 {
            return Err(invalid("history-window-multiplier").into());
        }
        self.generation_on_reservation_lease(intent, |store, lease, root, preset| {
            precheck_provider(&root, &preset, intent.mode, intent.host.as_ref())?;
            let (mut snapshot, fence) = store.generation_preparation_with_records(intent, lease, HistoryRead::Metadata, max_messages, max_bytes, root, preset)?;
            let total = usize::try_from(fence.count).map_err(|_| invalid("history-gap"))?;
            let Some((mut selector, counter, settings)) = history_window_selector(&snapshot, total, request.multiplier)? else {
                let (history, _) = store.generation_snapshot_at_lease(&intent.target, HistoryRead::Complete, max_messages, max_bytes, lease)?;
                snapshot.history = history;
                return Ok((snapshot, fence, None));
            };
            let hypa_v3_window = if let Some(settings) = settings {
                let memos = store.generation_hypa_v3_memos(&intent.target, lease, total)?;
                let plan = plan_hypa_v3_window(&snapshot, memos, settings.preserve_orphaned_memory)?;
                if let Some(index) = plan.extend_to { selector.extend_to(index); }
                snapshot.hypa_v3_window = Some(PreparedHypaV3Window { effective_memos: plan.effective_memos });
                Some(HypaV3WindowRecord {
                    summary: store.generation_hypa_v3_summary_fence(&intent.target, lease)?,
                    preserve_orphaned_memory: settings.preserve_orphaned_memory,
                    query_chat_count_bits: settings.query_chat_count.to_bits(),
                    max_context_bits: settings.max_context.to_bits(),
                })
            } else { None };
            let (window, messages) = store.generation_walk_history(&intent.target, lease, selector, counter)?;
            snapshot.history.window = Some(window);
            snapshot.history.messages = messages;
            if snapshot.history.total() != total { return Err(invalid("history-gap").into()); }
            Ok((snapshot, fence, hypa_v3_window))
        })
    }

    fn generation_walk_history(&self, target: &Target, lease: &str, mut selector: risunest_records::history_window::Selector,
        counter: crate::native_tokenizer::GenerationCounter) -> Result<(StoredWindow, Vec<Value>), GenerationError> {
        use crate::native_generation::service::history_window_row;
        use risunest_records::history_window::PAGE_SIZE;

        let (db, read) = self.read_view(Some(lease))?;
        let mut messages = Vec::new();
        let over_limit = || PreparationError::Unsupported("historyWindowLimit".into());
        let mut bytes = 0usize;
        while let Some(last) = selector.next() {
            let end = last + 1;
            let start = end.saturating_sub(PAGE_SIZE);
            super::query::visit_message_rows_reverse(db, &read.generation, &target.character_id, &target.conversation_id,
                start as i64..end as i64, |index, row| -> Result<bool, GenerationError> {
                    if Some(index as usize) != selector.next() { return Err(invalid("history-gap").into()); }
                    if messages.len() >= MAX_WINDOW_MESSAGES { return Err(over_limit().into()); }
                    bytes = bytes.checked_add(serde_json::to_vec(&row).map_err(StoreError::from)?.len()).ok_or_else(over_limit)?;
                    if bytes > MAX_WINDOW_BYTES { return Err(over_limit().into()); }
                    history_window_row(&row, &mut selector, &counter)?;
                    messages.push(row);
                    Ok(selector.next().is_some())
                })?;
            if selector.next().is_some_and(|next| next >= start) { return Err(invalid("history-gap").into()); }
        }
        messages.reverse();
        let selection = selector.finish();
        Ok((StoredWindow { start: selection.start, ended_at_all_before: selection.ended_at_all_before }, messages))
    }

    fn generation_hypa_v3_summary_fence(&self, target: &Target, lease: &str) -> StoreResult<Option<UnitFence>> {
        let (db, _) = self.read_view(Some(lease))?;
        unit_fence(db, &["conversation", &target.character_id, &target.conversation_id, "hypaV3Data"])
    }

    fn generation_hypa_v3_memos(&self, target: &Target, lease: &str, total: usize)
        -> StoreResult<risunest_memory::hypa_v3::HistoryWindowMemos>
    {
        let mut memos = risunest_memory::hypa_v3::HistoryWindowMemos::default();
        let mut start = 0;
        while start < total {
            let limit = (total - start).min(super::CONVERSATION_RANGE_MAX_LIMIT as usize);
            let page = self.read_conversation_message_metadata_window(&ConversationWindowQuery {
                character_id: target.character_id.clone(), conversation_id: target.conversation_id.clone(),
                start_index: Some(start as i64), limit: Some(limit as i64), anchor_message_id: None,
                anchor_occurrence: None, before: None, after: None, skip_parser_work: Some(true),
            }, Some(lease))?.ok_or_else(|| invalid("missing-conversation"))?.value;
            if page.total_messages != total as i64 || page.start_index != start as i64 || page.messages.len() != limit {
                return Err(invalid("history-gap"));
            }
            for (offset, row) in page.messages.into_iter().enumerate() {
                let index = start + offset;
                match row.disabled {
                    Some(Value::String(marker)) if marker == "allBefore" => memos.reset(index),
                    Some(Value::Bool(true)) => {}
                    _ => if let Some(id) = row.chat_id { memos.push(index, id); },
                }
            }
            start += limit;
        }
        Ok(memos)
    }

    fn generation_preparation_at_lease(&self, intent: &OllamaIntent, lease: &str) -> StoreResult<PreparationSnapshot> {
        self.generation_preparation_with_fence(intent, lease, HistoryRead::Complete, MAX_HISTORY_MESSAGES, MAX_HISTORY_BYTES).map(|(snapshot, _)| snapshot)
    }

    fn generation_bound_provider_records(&self, intent: &OllamaIntent, lease: &str) -> StoreResult<(Value, Value)> {
        let root = self.read_root(Some(lease))?.value;
        let preset = self.read_preset(&intent.effective_preset_id, Some(lease))?
            .ok_or_else(|| invalid("missing-preset"))?.value;
        Ok((root, preset))
    }

    fn generation_preparation_with_fence(&self, intent: &OllamaIntent, lease: &str, history: HistoryRead<'_>, max_messages: i64, max_bytes: usize) -> StoreResult<(PreparationSnapshot, Fence)> {
        let (root, preset) = self.generation_bound_provider_records(intent, lease)?;
        self.generation_preparation_with_records(intent, lease, history, max_messages, max_bytes, root, preset)
    }

    fn generation_preparation_with_records(&self, intent: &OllamaIntent, lease: &str, history: HistoryRead<'_>, max_messages: i64, max_bytes: usize,
        root: Value, preset: Value) -> StoreResult<(PreparationSnapshot, Fence)>
    {
        let (history, fence) = self.generation_snapshot_at_lease(&intent.target, history, max_messages, max_bytes, lease)?;
        let selected_preset_id = self.generation_selected_preset_at_lease(&root, lease)?;
        Ok((PreparationSnapshot { history, root, preset, mode: intent.mode, streaming: None, defer_streaming_display: None, selected_preset_id, host: intent.host.clone(),
            hypa_v3_window: None, record_units: None }, fence))
    }

    pub(crate) fn generation_selected_preset_at_lease(&self, root: &Value, lease: &str) -> StoreResult<Option<String>> {
        // Resolve the GUI selection using the same ID/index/default rules as working-set export.
        let presets = self.query_presets(Some(lease))?.items;
        let selected = match root.get("botPresetsId") {
            Some(Value::String(id)) => presets.iter().position(|preset| preset.id == *id).unwrap_or(0),
            selection => selection.and_then(Value::as_u64).and_then(|index| usize::try_from(index).ok()).unwrap_or(0),
        };
        Ok(presets.get(selected).map(|preset| preset.id.clone()))
    }

    pub(crate) fn generation_reserve(&mut self, target: Target) -> StoreResult<Ticket> {
        if target.character_id.is_empty() || target.conversation_id.is_empty() || target.character_id.len() > 512 || target.conversation_id.len() > 512 {
            return Err(invalid("invalid-target"));
        }
        let (snapshot, fence) = self.generation_snapshot(&target, false)?;
        if snapshot.revision != target.expected_revision {
            return Err(StoreError::RevisionConflict { expected: target.expected_revision, actual: snapshot.revision });
        }
        self.generation_reserve_record(target, fence, None, None)
    }

    fn generation_reserve_record(&mut self, target: Target, fence: Fence, preparation: Option<Preparation>, parent_ticket: Option<&Ticket>) -> StoreResult<Ticket> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|_| invalid("invalid-clock"))?.as_millis();
        let now = u64::try_from(now).map_err(|_| invalid("invalid-clock"))?;
        let tx = self.device_store_mut()?.transaction()?;
        let mut journal = read_journal(&tx)?.unwrap_or_else(Journal::new);
        if let Some(parent_ticket) = parent_ticket {
            let parent = journal.record(parent_ticket)?;
            if journal.records.values().any(|record| same_generation_target(&record.target, &target)
                && record.preparation.as_ref().and_then(|value| value.continued_message_id.as_deref()) == Some(parent.message_id.as_str())) {
                return Err(invalid("auto-continue-parent"));
            }
        }
        journal.high_water = journal.high_water.checked_add(1).ok_or_else(|| invalid("ticket-overflow"))?;
        let ticket = Ticket { epoch: journal.epoch.clone(), sequence: journal.high_water.into() };
        journal.records.insert(journal.high_water, Record {
            target, phase: Phase::Reserved, session: None, owner: None, message_id: uuid::Uuid::new_v4().to_string(),
            message_time: now, initial_count: fence.count, fence, checkpoint: 0, staged_choices: false, output_hash: None,
            committed_revision: None, tool_write: None, attempt: None, preparation, execution: None, preparing: None,
        });
        journal.prune();
        prune_stream_partials(&tx, &journal)?;
        write_journal(&tx, &journal)?;
        tx.commit()?;
        Ok(ticket)
    }

    pub(crate) fn generation_reserve_ollama(&mut self, intent: &OllamaIntent, parent_ticket: Option<&Ticket>) -> Result<(Ticket, bool, Option<LocalEmbedding>, bool, bool, bool, Vec<String>), GenerationError> {
        self.generation_reserve_ollama_limited(intent, parent_ticket, MAX_HISTORY_MESSAGES, MAX_HISTORY_BYTES).map_err(|error| match error {
            GenerationError::Store(error) if error == invalid("journal-newer") => PreparationError::Unsupported("generationJournalVersion".into()).into(),
            error => error,
        })
    }

    fn generation_follow_up_parent(&self, ticket: &Ticket, intent: &OllamaIntent,
        snapshot: &PreparationSnapshot, fence: &Fence) -> StoreResult<String> {
        let refused = || invalid("auto-continue-parent");
        let parent = self.generation_record(ticket)?;
        let SendMode::Continue { used_continue_tokens } = intent.mode else { return Err(refused()); };
        let Some(TerminalDecision::Normal { sequence, output_hash, follow_up: Some(FollowUp::Continue { used_continue_tokens: used, .. }), .. }) =
            parent.execution.as_ref().and_then(|execution| execution.terminal.as_ref()) else { return Err(refused()); };
        let Some(row) = snapshot.history.messages.last() else { return Err(refused()); };
        let slot = fence.count - 1;
        let reroll = &snapshot.history.conversation["rerollRecovery"];
        if parent.phase != Phase::Completed || *used != used_continue_tokens || !same_generation_target(&intent.target, &parent.target)
            || parent.fence != *fence || output_index(&parent) != slot || row["chatId"].as_str() != Some(parent.message_id.as_str())
            || row["data"].as_str().map(|text| risunest_sync_wire::hash(text.as_bytes())).as_ref() != Some(output_hash)
            || !reroll_matches(&parent, &snapshot.history.conversation)
            || !reroll.is_null() && !send_mode::tracked_reroll_predecessor(reroll, row, slot)
            || !matches!(self.generation_output_receipt(&parent, *sequence, output_hash)?, ReceiptCheck::Verified(_)) {
            return Err(refused());
        }
        Ok(parent.message_id)
    }

    fn generation_reserve_ollama_limited(&mut self, intent: &OllamaIntent, parent_ticket: Option<&Ticket>, max_messages: i64, max_bytes: usize)
        -> Result<(Ticket, bool, Option<LocalEmbedding>, bool, bool, bool, Vec<String>), GenerationError> {
        // Check this unit only if a tool ran. The reservation lease below still requires the original revision.
        let tool_calls_fence = tool_calls_fence(&self.connection, &intent.target)?;
        let (snapshot, fence, hypa_v3_window) = self.generation_reservation_snapshot(intent, max_messages, max_bytes).map_err(|error| match error {
            GenerationError::Store(error) => history_read_decline(error),
            error => error,
        })?;
        let continued_message_id = parent_ticket.map(|ticket| self.generation_follow_up_parent(ticket, intent, &snapshot, &fence)).transpose()?;
        let reroll_attempt = send_mode::admit(&snapshot, intent.mode, continued_message_id.is_some())?.map(str::to_owned);
        if snapshot.history.window.is_some() {
            normalized_history_fits(&snapshot.history.messages, MAX_WINDOW_BYTES).map_err(|error| {
                if error == invalid("history-limit") { PreparationError::Unsupported("historyWindowLimit".into()).into() } else { GenerationError::Store(error) }
            })?;
        } else {
            normalized_history_fits(&snapshot.history.messages, max_bytes).map_err(history_read_decline)?;
        }
        let admission = admit_ollama(&snapshot)?;
        let record_units = admission.record_units.iter().map(|unit| {
            record_unit_key(unit, &intent.target.character_id, &intent.target.conversation_id).map(|key| key.as_str().to_owned())
        }).collect::<StoreResult<Vec<_>>>()?;
        let ticket = self.generation_reserve_record(intent.target.clone(), fence, Some(Preparation {
            preset_id: intent.effective_preset_id.clone(), mode: intent.mode, continued_message_id, reroll_attempt, window: snapshot.history.window,
            hypa_v3_window, tool_calls_fence, streaming: admission.streaming, anthropic_batch: snapshot.anthropic_batch(),
            defer_streaming_display: admission.streaming && snapshot.streaming_display_deferred(),
            normalization: Normalization::Pending { assignments: None },
            ready: false, error: None, effects: SendEffects::pending(), normalized_at: None, ready_at: None,
            host: intent.host.clone().map(|mut host| {
                host.local_mini_lm = admission.local_embedding.is_some();
                host.finish_local_embedding_on_stop = admission.local_embedding == Some(LocalEmbedding::FinishOnStop);
                host.page_calls = admission.page_calls;
                host
            }), edited_count: None, supa_memory_written: false, hypa_v2_written: false, hypa_v3_written: false, stopped: false,
            record_units, records_written: Vec::new(),
        }), parent_ticket)?;
        Ok((ticket, admission.streaming, admission.local_embedding, admission.page_calls, admission.remote_mcp,
            admission.preparation_only_bans, admission.ban_characterset))
    }

    // The reservation's reads and static admission for a preview, which writes nothing: the snapshot an owned run of
    // the same send would prepare from.
    pub(crate) fn generation_preview_snapshot(&mut self, intent: &OllamaIntent) -> Result<PreparationSnapshot, GenerationError> {
        let (mut snapshot, _, _) = self.generation_reservation_snapshot(intent, MAX_HISTORY_MESSAGES, MAX_HISTORY_BYTES).map_err(|error| match error {
            GenerationError::Store(error) => history_read_decline(error),
            error => error,
        })?;
        send_mode::admit(&snapshot, intent.mode, false)?;
        normalized_history_fits(&snapshot.history.messages, MAX_HISTORY_BYTES).map_err(history_read_decline)?;
        // A preview keeps the request's streaming mode but never displays an intermediate reply.
        snapshot.defer_streaming_display = Some(true);
        let admission = crate::native_generation::prepare::admit_preview(&snapshot)?;
        snapshot.streaming = Some(admission.streaming);
        Ok(snapshot)
    }

    // The service registers this exact owner/lifecycle before this Reserved-only acknowledgement.
    pub(crate) fn generation_begin_preparing(&mut self, owner: &Owner, lifecycle_id: &str) -> StoreResult<Start> {
        self.generation_begin_preparing_limited(owner, lifecycle_id, MAX_PROTECTION_JOURNAL_BYTES)
    }

    fn generation_begin_preparing_limited(&mut self, owner: &Owner, lifecycle_id: &str, max_bytes: usize) -> StoreResult<Start> {
        if owner.session != runtime_session_id() || !canonical_uuid(&owner.token) || !canonical_uuid(lifecycle_id) {
            return Err(invalid("preparing-owner"));
        }
        self.generation_reconcile_orphans()?;
        let ticket = &owner.ticket;
        let gate = segment_gate(ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let previous = self.generation_record(ticket)?;
        if previous.phase != Phase::Reserved { return Ok(Start::Existing(status(ticket, &previous))); }
        if previous.preparation.is_none() { return Err(invalid("preparation-required")); }
        // The async owner reads the recorded suffix at normalization, after claiming the ticket.
        let (history, fence) = if previous.preparation.as_ref().and_then(|value| value.window).is_some() {
            self.generation_snapshot(&previous.target, false)?
        } else {
            self.generation_record_history(&previous)?
        };
        if fence != previous.fence { return Ok(Start::Existing(self.generation_stale(ticket, &previous)?)); }
        let mut next = previous.clone();
        next.phase = Phase::Running;
        next.session = Some(owner.session.clone());
        next.owner = Some(owner.token.clone());
        next.preparing = Some(PreparingOwnership { lifecycle_id: lifecycle_id.into(), cancel: None, hard_cancel: false, completion: None });
        let tx = self.device_store_mut()?.transaction()?;
        let mut journal = read_journal(&tx)?.ok_or_else(|| invalid("expired-ticket"))?;
        if journal.record(ticket)? != &previous { return Err(StoreError::CommitBusy); }
        if journal.records.values().filter(|record| record.phase == Phase::Running || record.attempt.is_some()).count() >= MAX_ACTIVE {
            return Err(invalid("active-limit"));
        }
        if journal.records.values().any(|record| record.phase == Phase::Running
            && record.target.library_identity == next.target.library_identity
            && record.target.character_id == next.target.character_id
            && record.target.conversation_id == next.target.conversation_id) {
            return Err(invalid("target-active"));
        }
        journal.records.insert(ticket.sequence.0, next.clone());
        if encode_journal(&journal)?.len() > max_bytes { return Err(invalid("protection-journal-limit")); }
        write_journal(&tx, &journal)?;
        tx.commit()?;
        Ok(Start::Started { owner: owner.clone(), history, status: status(ticket, &next) })
    }

    pub(crate) fn generation_preparing(&self, ticket: &Ticket) -> StoreResult<Option<PreparingOwnership>> {
        Ok(self.generation_record(ticket)?.preparing)
    }

    // Completes the retained computation, never a rerun. Its first attempt pins the chosen outcome.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn generation_complete_preparing(&mut self, owner: &Owner, lifecycle_id: &str,
        outcome: PreparingOutcome<'_>, plan: &PreparedVariablePlan) -> StoreResult<Status> {
        self.generation_complete_preparing_inner(owner, lifecycle_id, outcome, plan, None)
    }

    pub(crate) fn generation_complete_preparing_guarded(&mut self, owner: &Owner, lifecycle_id: &str,
        outcome: PreparingOutcome<'_>, plan: &PreparedVariablePlan, external_hard: &AtomicBool) -> StoreResult<Status> {
        self.generation_complete_preparing_inner(owner, lifecycle_id, outcome, plan, Some(external_hard))
    }

    fn generation_complete_preparing_inner(&mut self, owner: &Owner, lifecycle_id: &str,
        outcome: PreparingOutcome<'_>, plan: &PreparedVariablePlan, external_hard: Option<&AtomicBool>) -> StoreResult<Status> {
        let gate = segment_gate(&owner.ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let previous = self.generation_record(&owner.ticket)?;
        require_preparing(&previous, owner, lifecycle_id)?;
        let previous = self.generation_resolve_attempt(&owner.ticket, &previous)?;
        if previous.phase != Phase::Running { return Ok(status(&owner.ticket, &previous)); }
        let preparing = require_preparing(&previous, owner, lifecycle_id)?;
        if preparing.hard_cancel {
            return Ok(status(&owner.ticket, &self.generation_finish_preparing_record(&owner.ticket, &previous, false)?));
        }
        let preparation = previous.preparation.as_ref().ok_or_else(|| invalid("preparation-required"))?;
        if !matches!(preparation.normalization, Normalization::Settled { .. }) || !effect_settled(&previous, SendEffect::Interaction) {
            let PreparingOutcome::Failed(error) = outcome else { return Err(invalid("normalization-pending")) };
            if !plan.is_empty() { return Err(invalid("normalization-pending")); }
            match self.generation_snapshot(&previous.target, false) {
                Ok((_, fence)) if fence == previous.fence => {}
                Ok(_) | Err(StoreError::Validation { .. }) => return self.generation_stale(&owner.ticket, &previous),
                Err(error) => return Err(error),
            }
            let mut next = previous.clone();
            pin_preparation_end(&mut next, PreparationEnd::Failed(error))?;
            next.phase = Phase::Failed;
            self.generation_replace_record_checked(&owner.ticket, &previous, &next, external_hard)?;
            return Ok(status(&owner.ticket, &next));
        }
        let (end, completion) = match outcome {
            PreparingOutcome::Ready => (None, Some(PreparingCompletion::Ready)),
            // Resolve a Stop under the same gate that records it. A previously pinned failure retains its outcome.
            PreparingOutcome::StoppableMemoryFailure(_) if preparing.cancel == Some(CancelReason::User)
                && preparation.pinned_phase().is_none() =>
                (None, Some(PreparingCompletion::Cancelled { reason: CancelReason::User })),
            #[cfg(test)]
            PreparingOutcome::UserStopped if preparing.cancel == Some(CancelReason::User) =>
                (None, Some(PreparingCompletion::Cancelled { reason: CancelReason::User })),
            #[cfg(test)]
            PreparingOutcome::UserStopped => return Err(invalid("preparing-cancel")),
            PreparingOutcome::Failed(error) | PreparingOutcome::StoppableMemoryFailure(error) =>
                (Some(PreparationEnd::Failed(error)), None),
            PreparingOutcome::Stopped => (Some(PreparationEnd::Stopped), None),
        };
        // Repeated acknowledgement must agree even when the prefix already committed.
        let mut checked = previous.clone();
        if let Some(end) = end { pin_preparation_end(&mut checked, end)?; }
        if let Some(completion) = &completion { pin_preparing_completion(&mut checked, completion)?; }
        let record = if effect_settled(&previous, SendEffect::Variables) {
            match self.generation_snapshot(&previous.target, false) {
                Ok((_, fence)) if fence == previous.fence => {}
                Ok(_) | Err(StoreError::Validation { .. }) => return self.generation_stale(&owner.ticket, &previous),
                Err(error) => return Err(error),
            }
            // An acknowledged prefix never acquires retroactive writes.
            let preparation = checked.preparation.as_mut().unwrap();
            preparation.effects.memory = EffectState::Settled { receipt: None };
            if let Some(end) = end { checked.phase = end.phase(); }
            if checked != previous {
                let guard = if previous.preparation.as_ref().and_then(Preparation::pinned_phase).is_some() { None } else { external_hard };
                self.generation_replace_record_checked(&owner.ticket, &previous, &checked, guard)?;
            }
            checked
        } else {
            let keys = send_effect_unit_keys(&previous.target)?;
            let (target, count) = (previous.target.clone(), previous.fence.count);
            let selection = (!plan.is_empty()).then_some(plan.selected_preset_id.as_deref());
            self.generation_commit_effect(owner, previous, SendEffect::Variables, end, completion.as_ref(), selection, true, external_hard,
                &mut |history, root| variable_mutation(history, Some(root), plan, &keys, &target, count).map_err(Into::into)).map_err(effect_error)?
        };
        Ok(status(&owner.ticket, &self.generation_finish_preparing_record(&owner.ticket, &record, false)?))
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn generation_promote_preparing(&mut self, owner: &Owner, lifecycle_id: &str) -> StoreResult<Status> {
        self.generation_promote_preparing_inner(owner, lifecycle_id, None)
    }

    pub(crate) fn generation_promote_preparing_guarded(&mut self, owner: &Owner, lifecycle_id: &str,
        external_hard: &AtomicBool) -> StoreResult<Status> {
        self.generation_promote_preparing_inner(owner, lifecycle_id, Some(external_hard))
    }

    fn generation_promote_preparing_inner(&mut self, owner: &Owner, lifecycle_id: &str,
        external_hard: Option<&AtomicBool>) -> StoreResult<Status> {
        let gate = segment_gate(&owner.ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let previous = self.generation_record(&owner.ticket)?;
        require_owner(&previous, owner)?;
        if owner.session != runtime_session_id() { return Err(invalid("stale-owner")); }
        if previous.execution.as_ref().is_some_and(|execution| execution.lifecycle_id == lifecycle_id) {
            return Ok(status(&owner.ticket, &previous));
        }
        require_preparing(&previous, owner, lifecycle_id)?;
        let previous = self.generation_resolve_attempt(&owner.ticket, &previous)?;
        if previous.phase != Phase::Running { return Ok(status(&owner.ticket, &previous)); }
        let preparing = require_preparing(&previous, owner, lifecycle_id)?;
        if preparing.hard_cancel || preparing.cancel.is_some() || previous.preparation.as_ref().and_then(Preparation::pinned_phase).is_some() {
            return Ok(status(&owner.ticket, &self.generation_finish_preparing_record(&owner.ticket, &previous, false)?));
        }
        if preparing.completion != Some(PreparingCompletion::Ready)
            || ![SendEffect::Interaction, SendEffect::Variables, SendEffect::Memory].into_iter().all(|effect| effect_settled(&previous, effect)) {
            return Err(invalid("preparation-pending"));
        }
        match self.generation_snapshot(&previous.target, false) {
            Ok((_, fence)) if fence == previous.fence => {}
            Ok(_) | Err(StoreError::Validation { .. }) => return self.generation_stale(&owner.ticket, &previous),
            Err(error) => return Err(error),
        }
        let mut next = previous.clone();
        let preparation = next.preparation.as_mut().ok_or_else(|| invalid("preparation-required"))?;
        if !matches!(preparation.normalization, Normalization::Settled { .. }) { return Err(invalid("normalization-pending")); }
        preparation.ready = true;
        preparation.ready_at = Some(now_millis()?);
        preparation.host = None;
        next.preparing = None;
        next.execution = Some(Execution { lifecycle_id: lifecycle_id.into(), dispatch_id: None, dispatch_attempts: 0, cancel: None, terminal: None, output_receipt: None, igp_claimed: false });
        self.generation_replace_record_checked(&owner.ticket, &previous, &next, external_hard)?;
        Ok(status(&owner.ticket, &next))
    }

    pub(crate) fn generation_settle_preparing_hard(&mut self, owner: &Owner, lifecycle_id: &str) -> StoreResult<Status> {
        let gate = segment_gate(&owner.ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let previous = self.generation_record(&owner.ticket)?;
        require_preparing(&previous, owner, lifecycle_id)?;
        let previous = self.generation_resolve_attempt(&owner.ticket, &previous)?;
        if previous.phase != Phase::Running { return Ok(status(&owner.ticket, &previous)); }
        if !require_preparing(&previous, owner, lifecycle_id)?.hard_cancel {
            return Err(invalid("preparing-hard-cancel-required"));
        }
        Ok(status(&owner.ticket, &self.generation_finish_preparing_record(&owner.ticket, &previous, false)?))
    }

    // Resolves only durable work. A Ready checkpoint cannot reconstruct the lost prompt.
    pub(crate) fn generation_settle_preparing_lost(&mut self, owner: &Owner, lifecycle_id: &str) -> StoreResult<Status> {
        let gate = segment_gate(&owner.ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let previous = self.generation_record(&owner.ticket)?;
        require_owner(&previous, owner)?;
        if !canonical_uuid(lifecycle_id) { return Err(invalid("stale-lifecycle")); }
        if previous.execution.is_some() { return Err(invalid("execution-owned")); }
        if previous.preparing.as_ref().is_some_and(|preparing| preparing.lifecycle_id != lifecycle_id) {
            return Err(invalid("stale-lifecycle"));
        }
        let previous = self.generation_resolve_attempt(&owner.ticket, &previous)?;
        if previous.preparing.is_some() {
            return Ok(status(&owner.ticket, &self.generation_finish_preparing_record(&owner.ticket, &previous, true)?));
        }
        // The registry may retain an exact owner whose begin acknowledgement was lost before the marker was observed.
        if previous.phase != Phase::Running { return Ok(status(&owner.ticket, &previous)); }
        let previous = self.generation_finish_preparation_end(&owner.ticket, &previous)?;
        if previous.phase != Phase::Running { return Ok(status(&owner.ticket, &previous)); }
        let mut next = previous.clone();
        next.phase = match self.generation_snapshot(&previous.target, false) {
            Ok((_, fence)) if fence == previous.fence => Phase::Interrupted,
            Ok(_) | Err(StoreError::Validation { .. }) => Phase::Stale,
            Err(error) => return Err(error),
        };
        self.generation_replace_record(&owner.ticket, &previous, &next)?;
        Ok(status(&owner.ticket, &next))
    }

    fn generation_finish_preparing_record(&mut self, ticket: &Ticket, previous: &Record, lost: bool) -> StoreResult<Record> {
        let preparing = previous.preparing.as_ref().ok_or_else(|| invalid("preparing-evidence-lost"))?;
        if previous.phase != Phase::Running || previous.attempt.is_some() { return Ok(previous.clone()); }
        let pinned = previous.preparation.as_ref().and_then(Preparation::pinned_phase);
        let phase = match (pinned, &preparing.completion) {
            (Some(phase), _) => phase,
            (_, Some(PreparingCompletion::Cancelled { .. })) => Phase::Cancelled,
            _ if lost => Phase::Interrupted,
            _ if preparing.hard_cancel => Phase::Cancelled,
            _ => return Ok(previous.clone()),
        };
        match self.generation_snapshot(&previous.target, false) {
            Ok((_, fence)) if fence == previous.fence => {}
            Ok(_) | Err(StoreError::Validation { .. }) => return self.generation_stale_record(ticket, previous),
            Err(error) => return Err(error),
        }
        let mut next = previous.clone();
        next.phase = phase;
        if let Some(preparation) = next.preparation.as_mut() {
            preparation.host = None;
        }
        self.generation_replace_record(ticket, previous, &next)?;
        Ok(next)
    }

    #[cfg(test)]
    pub(crate) fn generation_start_preparation(&mut self, ticket: &Ticket) -> StoreResult<Start> {
        if self.generation_record(ticket)?.preparation.is_none() { return Err(invalid("preparation-required")); }
        self.generation_start(ticket)
    }

    // The native service holds its execution gate while recovering this existing owner.
    #[cfg(test)]
    pub(crate) fn generation_resume_preparation(&mut self, ticket: &Ticket) -> StoreResult<Start> {
        self.generation_reconcile_orphans()?;
        let gate = segment_gate(ticket)?;
        let segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let previous = self.generation_record(ticket)?;
        if previous.preparation.is_none() { return Err(invalid("preparation-required")); }
        let previous = self.generation_resolve_preparation(ticket, &previous)?;
        if previous.phase == Phase::Reserved {
            drop(segment);
            return self.generation_start_preparation(ticket);
        }
        if previous.preparing.is_some() || previous.phase != Phase::Running || previous.session.as_deref() != Some(runtime_session_id())
            || previous.preparation.as_ref().unwrap().ready {
            return Ok(Start::Existing(status(ticket, &previous)));
        }
        let (history, fence) = match self.generation_record_history(&previous) {
            Ok(value) => value,
            Err(StoreError::Validation { .. }) => return Ok(Start::Existing(self.generation_stale(ticket, &previous)?)),
            Err(error) => return Err(error),
        };
        if fence != previous.fence { return Ok(Start::Existing(self.generation_stale(ticket, &previous)?)); }
        let owner = Owner { ticket: ticket.clone(), session: runtime_session_id().to_owned(),
            token: previous.owner.clone().ok_or_else(|| invalid("stale-owner"))? };
        Ok(Start::Started { owner, history, status: status(ticket, &previous) })
    }

    fn generation_preparation_for_record(&mut self, record: &Record) -> StoreResult<(PreparationSnapshot, Fence)> {
        let preparation = record.preparation.as_ref().ok_or_else(|| invalid("preparation-required"))?;
        let lease = self.generation_current_lease(&record.target)?;
        let intent = OllamaIntent { target: record.target.clone(), effective_preset_id: preparation.preset_id.clone(), mode: preparation.mode, host: preparation.host.clone(), history_window: None };
        let result = (|| {
            let hypa_v3_window = preparation.hypa_v3_window.as_ref().filter(|_| !preparation.ready);
            if let Some(window) = hypa_v3_window {
                if self.generation_hypa_v3_summary_fence(&record.target, &lease)? != window.summary {
                    return Err(invalid("stale-target"));
                }
            }
            let history = if record.checkpoint == primary_sequence(record)
                && record.execution.as_ref().and_then(|run| run.output_receipt.as_ref())
                    .is_some_and(|receipt| receipt.source_sequence == record.checkpoint && !receipt.empty_choices()) {
                HistoryRead::AfterReply(record)
            } else { HistoryRead::recorded(record) };
            let (mut snapshot, fence) = self.generation_preparation_with_fence(&intent, &lease, history,
                MAX_HISTORY_MESSAGES, MAX_HISTORY_BYTES)?;
            // A streamed ticket cannot publish images if the preset changed before preparation.
            if !preparation.ready && preparation.streaming && snapshot.gemini_image_output() {
                return Err(invalid("stale-target"));
            }
            // The route was reserved with the checks for this delivery mode. Later setting edits apply to the next send.
            if snapshot.anthropic_batch() != preparation.anthropic_batch {
                snapshot.root["claudeBatching"] = Value::Bool(preparation.anthropic_batch);
            }
            if !reroll_matches(record, &snapshot.history.conversation) { return Err(invalid("stale-target")); }
            if let Some(window) = hypa_v3_window.filter(|_| fence == record.fence) {
                let settings = crate::native_generation::service::hypa_v3_window_settings(&snapshot)
                    .map_err(|_| invalid("stale-target"))?.ok_or_else(|| invalid("stale-target"))?;
                if settings.preserve_orphaned_memory != window.preserve_orphaned_memory
                    || settings.query_chat_count.to_bits() != window.query_chat_count_bits
                    || settings.max_context.to_bits() != window.max_context_bits {
                    return Err(invalid("stale-target"));
                }
                let total = usize::try_from(fence.count).map_err(|_| invalid("history-gap"))?;
                let memos = self.generation_hypa_v3_memos(&record.target, &lease, total)?;
                snapshot.hypa_v3_window = Some(PreparedHypaV3Window { effective_memos: memos.into_effective_memos() });
            }
            let record_units = preparation.record_units.iter().map(|key| record_unit(key, &record.target).ok_or_else(|| invalid("record-unit")))
                .collect::<StoreResult<_>>()?;
            Ok((PreparationSnapshot { streaming: Some(preparation.streaming), defer_streaming_display: Some(preparation.defer_streaming_display),
                record_units: Some(record_units), ..snapshot }, fence))
        })();
        let released = self.release_revision(&lease);
        match result { Ok(value) => { released?; Ok(value) }, Err(error) => { let _ = released; Err(error) } }
    }

    fn generation_stale(&mut self, ticket: &Ticket, previous: &Record) -> StoreResult<Status> {
        Ok(status(ticket, &self.generation_stale_record(ticket, previous)?))
    }

    fn generation_stale_record(&mut self, ticket: &Ticket, previous: &Record) -> StoreResult<Record> {
        let mut next = previous.clone();
        next.phase = Phase::Stale;
        self.generation_replace_record(ticket, previous, &next)?;
        Ok(next)
    }

    // The current preparation view under the record's fence, with a history the store can read back whole; a changed
    // target ends Stale. Admission ran at the reservation: the Interaction commit after it writes only root `statics`
    // and the character's `lastInteraction`, which admission does not read.
    fn generation_admitted_snapshot(&mut self, ticket: &Ticket, previous: &Record) -> Result<Result<PreparationSnapshot, Status>, GenerationError> {
        let (snapshot, fence) = match self.generation_preparation_for_record(previous) {
            Ok(value) => value,
            Err(StoreError::Validation { .. }) => return Ok(Err(self.generation_stale(ticket, previous)?)),
            Err(error) => return Err(error.into()),
        };
        if fence != previous.fence { return Ok(Err(self.generation_stale(ticket, previous)?)); }
        normalized_history_fits(&snapshot.history.messages, MAX_HISTORY_BYTES)?;
        Ok(Ok(snapshot))
    }

    // The root, character and conversation metadata at one current revision, without history.
    fn generation_effect_view(&mut self, target: &Target, preset_id: Option<&str>, hypa_v3_window: Option<&HypaV3WindowRecord>)
        -> StoreResult<(StoredHistory, Value, Fence, Option<String>)>
    {
        let lease = self.generation_current_lease(target)?;
        let result = self.generation_snapshot_at_lease(target, HistoryRead::Metadata, MAX_HISTORY_MESSAGES, MAX_HISTORY_BYTES, &lease)
            .and_then(|(history, fence)| {
                if let Some(window) = hypa_v3_window {
                    if self.generation_hypa_v3_summary_fence(target, &lease)? != window.summary { return Err(invalid("stale-target")); }
                }
                let root = self.read_root(Some(&lease))?.value;
                let selected = if let Some(preset_id) = preset_id {
                    self.read_preset(preset_id, Some(&lease))?.ok_or_else(|| invalid("missing-preset"))?;
                    self.generation_selected_preset_at_lease(&root, &lease)?
                } else { None };
                Ok((history, root, fence, selected))
            });
        let released = self.release_revision(&lease);
        match result { Ok(value) => { released?; Ok(value) }, Err(error) => { let _ = released; Err(error) } }
    }

    // One pre-dispatch effect: a fresh view under the record's fence, a frozen receipt-backed commit, and a new
    // request after a definite revision conflict that left the target unchanged. A failed or stopped preparation pins
    // its end in the same replacement as the attempt; only this live call may retry its retained plan.
    fn generation_commit_effect(&mut self, owner: &Owner, mut previous: Record, effect: SendEffect,
        end: Option<PreparationEnd>, completion: Option<&PreparingCompletion>, expected_selection: Option<Option<&str>>, settles_memory: bool, external_hard: Option<&AtomicBool>,
        plan: &mut dyn FnMut(&StoredHistory, &Value) -> Result<EffectPlan, GenerationError>) -> Result<Record, GenerationError> {
        let mut retries = 0;
        loop {
            if previous.preparing.as_ref().is_some_and(|value| value.hard_cancel) {
                return Ok(self.generation_finish_preparing_record(&owner.ticket, &previous, false)?);
            }
            let preset = expected_selection.map(|_| previous.preparation.as_ref().ok_or_else(|| invalid("preparation-required")))
                .transpose()?.map(|preparation| preparation.preset_id.as_str());
            let hypa_v3_window = previous.preparation.as_ref().and_then(|preparation| preparation.hypa_v3_window.as_ref())
                .filter(|_| effect == SendEffect::Variables);
            let (history, root, fence, selected) = match self.generation_effect_view(&previous.target, preset, hypa_v3_window) {
                Ok(view) => view,
                Err(StoreError::Validation { .. }) => return Ok(self.generation_stale_record(&owner.ticket, &previous)?),
                Err(error) => return Err(error.into()),
            };
            if fence != previous.fence || !reroll_matches(&previous, &history.conversation)
                || expected_selection.is_some_and(|expected| selected.as_deref() != expected) {
                return Ok(self.generation_stale_record(&owner.ticket, &previous)?);
            }
            let mutations = match plan(&history, &root)? {
                EffectPlan::Stale => return Ok(self.generation_stale_record(&owner.ticket, &previous)?),
                EffectPlan::Settled => {
                    let mut next = previous.clone();
                    if let Some(end) = end { pin_preparation_end(&mut next, end)?; next.phase = end.phase(); }
                    if let Some(completion) = completion { pin_preparing_completion(&mut next, completion)?; }
                    let preparation = next.preparation.as_mut().ok_or_else(|| invalid("preparation-required"))?;
                    *preparation.effects.get_mut(effect) = EffectState::Settled { receipt: None };
                    if settles_memory { preparation.effects.memory = EffectState::Settled { receipt: None }; }
                    self.generation_replace_record_checked(&owner.ticket, &previous, &next, external_hard)?;
                    return Ok(next);
                }
                EffectPlan::Mutations(mutations) => (Some(mutations), None),
                // The edits and the unit writes land in one revision under one receipt.
                EffectPlan::Edits { units, messages, count } => {
                    if let Some(window) = previous.preparation.as_ref().and_then(|value| value.window) {
                        if !matches!(&messages, ConversationMutation::ReplaceRange { start, .. }
                            if usize::try_from(*start).is_ok_and(|start| start >= window.start))
                            || !usize::try_from(count).ok().and_then(|count| count.checked_sub(window.start))
                                .is_some_and(|rows| rows <= MAX_WINDOW_MESSAGES) {
                            return Err(invalid("window-edits").into());
                        }
                    }
                    ((!units.is_empty()).then_some(units), Some((messages, count)))
                }
            };
            let (mutations, messages) = mutations;
            let (supa_memory_written, hypa_v2_written, hypa_v3_written) = if let Some(units) = mutations.as_ref().filter(|_| effect == SendEffect::Variables) {
                let keys = send_effect_unit_keys(&previous.target)?;
                let wrote = |key: &UnitKey| units.iter().any(|unit| unit.key() == key);
                (wrote(&keys.supa_memory_data), wrote(&keys.hypa_v2_data), wrote(&keys.hypa_v3_data))
            } else { (false, false, false) };
            // Every other unit a Variables write stores is a record write.
            let records_written = match mutations.as_ref().filter(|_| effect == SendEffect::Variables) {
                Some(units) => {
                    let keys = send_effect_unit_keys(&previous.target)?;
                    let own = [&keys.variables, &keys.note, &keys.memory, &keys.supa_memory_data, &keys.hypa_v2_data, &keys.hypa_v3_data];
                    units.iter().map(UnitMutation::key).filter(|key| !own.contains(key)).map(|key| key.as_str().to_owned()).collect()
                }
                None => Vec::new(),
            };
            let request_id = uuid::Uuid::new_v4().to_string();
            let commit = WorkingSetCommit { expected_revision: history.revision, request_id: Some(request_id.clone()),
                binding_authority: Some(previous.target.binding_authority), unit_mutations: mutations,
                conversations: messages.as_ref().map(|(messages, _)| vec![messages.clone()]), ..Default::default() };
            let attempt = Attempt { request_id, intent_digest: super::lww::commit_intent_digest(&commit)?,
                expected_revision: commit.expected_revision, kind: AttemptKind::Effect { effect }, edited_count: messages.map(|(_, count)| count),
                settles_memory, supa_memory_written, hypa_v2_written, hypa_v3_written, records_written };
            let mut issued = previous.clone();
            if let Some(end) = end { pin_preparation_end(&mut issued, end)?; }
            if let Some(completion) = completion { pin_preparing_completion(&mut issued, completion)?; }
            let pinned = issued.clone();
            issued.attempt = Some(attempt.clone());
            let entered = std::cell::Cell::new(false);
            let hold = |store: &Self| {
                let barrier = store.generation_barrier(owner, &attempt)?;
                entered.set(true);
                Ok(barrier)
            };
            // The attempt is stored with its intent, so a refusal before the reservation leaves neither.
            let journal = |tx: &Connection| replace_record_in(tx, &owner.ticket, &previous, &issued, external_hard);
            let check = || require_preparing_admission(external_hard);
            let result = self.commit_holding_inner(&commit, external_hard.is_some().then_some(&check as &dyn Fn() -> StoreResult<()>),
                Some(&journal), hold);
            let current = self.generation_record(&owner.ticket)?;
            let resolved = if current.attempt.as_ref() == Some(&attempt) {
                self.generation_resolve_attempt_after(&owner.ticket, &current,
                    !entered.get() || matches!(&result, Err(StoreError::RevisionConflict { .. })))?
            } else if current == previous && pinned != previous {
                // A refused commit still pins the preparation's end, as the attempt would have.
                match self.generation_replace_record_checked(&owner.ticket, &previous, &pinned, external_hard) {
                    Ok(()) => pinned,
                    Err(_) => current,
                }
            } else { current };
            if resolved.phase != Phase::Running || effect_settled(&resolved, effect) { return Ok(resolved); }
            match result {
                Err(StoreError::RevisionConflict { .. }) if retries < MAX_REVISION_RETRIES => { retries += 1; previous = resolved; }
                Err(error) => return Err(error.into()),
                Ok(_) => return Err(invalid("receipt-missing").into()),
            }
        }
    }

    // TS increments the root statics counter and stamps the character's interaction time in one write.
    fn generation_send_interaction(&mut self, owner: &Owner, previous: Record, external_hard: Option<&AtomicBool>) -> Result<Record, GenerationError> {
        let now = now_millis()?;
        let keys = send_effect_unit_keys(&previous.target)?;
        self.generation_commit_effect(owner, previous, SendEffect::Interaction, None, None, None, false, external_hard, &mut |_, root| {
            let value = next_statics(root)?;
            Ok(EffectPlan::Mutations(vec![UnitMutation::Set { key: keys.statics.clone(), value },
                UnitMutation::Set { key: keys.interaction.clone(), value: json!(now) }]))
        })
    }

    pub(crate) fn generation_send_variables(&mut self, owner: &Owner, lifecycle_id: &str, plan: &PreparedVariablePlan) -> StoreResult<Status> {
        let gate = segment_gate(&owner.ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let previous = self.generation_record(&owner.ticket)?;
        require_owner(&previous, owner)?;
        if owner.session != runtime_session_id() { return Err(invalid("stale-owner")); }
        let execution = previous.execution.as_ref().ok_or_else(|| invalid("execution-evidence-lost"))?;
        if execution.lifecycle_id != lifecycle_id { return Err(invalid("stale-lifecycle")); }
        if execution.dispatch_id.is_some() { return Err(invalid("dispatch-claimed")); }
        let previous = self.generation_resolve_attempt(&owner.ticket, &previous)?;
        let execution = previous.execution.as_ref().ok_or_else(|| invalid("execution-evidence-lost"))?;
        if previous.phase != Phase::Running || execution.cancel.is_some() || execution.terminal.is_some() || effect_settled(&previous, SendEffect::Variables) {
            return Ok(status(&owner.ticket, &previous));
        }
        if !previous.preparation.as_ref().is_some_and(|value| value.ready && value.error.is_none() && matches!(value.normalization, Normalization::Settled { .. }))
            || !effect_settled(&previous, SendEffect::Interaction) { return Err(invalid("preparation-pending")); }
        let keys = send_effect_unit_keys(&previous.target)?;
        let selection = (!plan.is_empty()).then_some(plan.selected_preset_id.as_deref());
        let (target, count) = (previous.target.clone(), previous.fence.count);
        let record = self.generation_commit_effect(owner, previous, SendEffect::Variables, None, None, selection, plan.last_memory.is_some(), None,
            &mut |history, root| variable_mutation(history, Some(root), plan, &keys, &target, count).map_err(Into::into)).map_err(effect_error)?;
        Ok(status(&owner.ticket, &record))
    }

    #[cfg(test)]
    pub(crate) fn generation_fail_preparation_with_variables(&mut self, owner: &Owner, error: PreparationError, plan: &PreparedVariablePlan) -> StoreResult<Status> {
        self.generation_end_preparation_with_variables(owner, PreparationEnd::Failed(&error), plan)
    }

    // TS stores the start trigger's writes and ends the send before Memory and the request: the writes commit as a
    // failed preparation's do, and the record ends Cancelled with no dispatch.
    #[cfg(test)]
    pub(crate) fn generation_stop_preparation_with_variables(&mut self, owner: &Owner, plan: &PreparedVariablePlan) -> StoreResult<Status> {
        self.generation_end_preparation_with_variables(owner, PreparationEnd::Stopped, plan)
    }

    #[cfg(test)]
    fn generation_end_preparation_with_variables(&mut self, owner: &Owner, end: PreparationEnd, plan: &PreparedVariablePlan) -> StoreResult<Status> {
        if plan.is_empty() { return self.generation_preparation_result(owner, Some(end), None); }
        let gate = segment_gate(&owner.ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let previous = self.generation_record(&owner.ticket)?;
        require_owner(&previous, owner)?;
        if owner.session != runtime_session_id() { return Err(invalid("stale-owner")); }
        let previous = self.generation_resolve_preparation(&owner.ticket, &previous)?;
        if previous.phase != Phase::Running { return Ok(status(&owner.ticket, &previous)); }
        let preparation = previous.preparation.as_ref().ok_or_else(|| invalid("preparation-required"))?;
        if previous.preparing.is_some() { return Err(invalid("preparing-owned")); }
        if previous.execution.is_some() || preparation.ready { return Err(invalid("execution-owned")); }
        if !matches!(preparation.normalization, Normalization::Settled { .. }) || !effect_settled(&previous, SendEffect::Interaction) {
            return Err(invalid("normalization-pending"));
        }
        let keys = send_effect_unit_keys(&previous.target)?;
        let (target, count) = (previous.target.clone(), previous.fence.count);
        let record = self.generation_commit_effect(owner, previous, SendEffect::Variables, Some(end), None, Some(plan.selected_preset_id.as_deref()), plan.last_memory.is_some(), None,
            &mut |history, root| variable_mutation(history, Some(root), plan, &keys, &target, count).map_err(Into::into)).map_err(effect_error)?;
        Ok(status(&owner.ticket, &self.generation_finish_preparation_end(&owner.ticket, &record)?))
    }

    // Settles the marker when the Variables write did not store it. The absence of an effect preserves the marker.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn generation_send_memory(&mut self, owner: &Owner, lifecycle_id: &str, last_memory: Option<Option<&Value>>) -> StoreResult<Status> {
        let gate = segment_gate(&owner.ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let previous = self.generation_record(&owner.ticket)?;
        require_owner(&previous, owner)?;
        let execution = previous.execution.as_ref().ok_or_else(|| invalid("execution-evidence-lost"))?;
        if execution.lifecycle_id != lifecycle_id { return Err(invalid("stale-lifecycle")); }
        if execution.dispatch_id.is_some() { return Err(invalid("dispatch-claimed")); }
        let previous = self.generation_resolve_attempt(&owner.ticket, &previous)?;
        let execution = previous.execution.as_ref().ok_or_else(|| invalid("execution-evidence-lost"))?;
        if previous.phase != Phase::Running || execution.cancel.is_some() || execution.terminal.is_some() || effect_settled(&previous, SendEffect::Memory) {
            return Ok(status(&owner.ticket, &previous));
        }
        if !effect_settled(&previous, SendEffect::Variables) { return Err(invalid("effects-pending")); }
        let key = send_effect_unit_keys(&previous.target)?.memory;
        let record = self.generation_commit_effect(owner, previous, SendEffect::Memory, None, None, None, false, None, &mut |history, _| {
            let mutation = last_memory.and_then(|value| memory_mutation(&key, history.conversation.get("lastMemory"), value));
            Ok(mutation.map_or(EffectPlan::Settled, |mutation| EffectPlan::Mutations(vec![mutation])))
        }).map_err(effect_error)?;
        Ok(status(&owner.ticket, &record))
    }

    #[cfg(test)]
    pub(crate) fn generation_ensure_history_ids(&mut self, owner: &Owner) -> Result<Status, GenerationError> {
        self.generation_ensure_history_ids_inner(owner, None)
    }

    pub(crate) fn generation_ensure_history_ids_guarded(&mut self, owner: &Owner,
        external_hard: &AtomicBool) -> Result<Status, GenerationError> {
        self.generation_ensure_history_ids_inner(owner, Some(external_hard))
    }

    fn generation_ensure_history_ids_inner(&mut self, owner: &Owner,
        external_hard: Option<&AtomicBool>) -> Result<Status, GenerationError> {
        let gate = segment_gate(&owner.ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let previous = self.generation_record(&owner.ticket)?;
        require_owner(&previous, owner)?;
        let mut previous = self.generation_resolve_preparation(&owner.ticket, &previous)?;
        if previous.phase != Phase::Running { return Ok(status(&owner.ticket, &previous)); }
        if previous.preparing.as_ref().is_some_and(|value| value.hard_cancel) {
            return Ok(status(&owner.ticket, &self.generation_finish_preparing_record(&owner.ticket, &previous, false)?));
        }
        let preparation = previous.preparation.as_ref().ok_or_else(|| invalid("preparation-required"))?;
        if matches!(preparation.normalization, Normalization::Settled { .. }) { return Ok(status(&owner.ticket, &previous)); }
        let interaction = matches!(preparation.normalization, Normalization::Pending { assignments: None })
            && !effect_settled(&previous, SendEffect::Interaction);
        let mut snapshot = match self.generation_admitted_snapshot(&owner.ticket, &previous)? {
            Ok(snapshot) => snapshot,
            Err(status) => return Ok(status),
        };
        // TS counts the send and stamps the interaction time once, before it normalizes history IDs.
        if interaction {
            previous = self.generation_send_interaction(owner, previous, external_hard)?;
            if previous.phase != Phase::Running { return Ok(status(&owner.ticket, &previous)); }
            snapshot = match self.generation_admitted_snapshot(&owner.ticket, &previous)? {
                Ok(snapshot) => snapshot,
                Err(status) => return Ok(status),
            };
        }
        let preparation = previous.preparation.as_ref().ok_or_else(|| invalid("preparation-required"))?;
        let assignments = match &preparation.normalization {
            Normalization::Pending { assignments: Some(assignments) } => assignments.clone(),
            Normalization::Pending { assignments: None } => {
                let mut assignments = Vec::new();
                let mut ids: std::collections::BTreeSet<String> = snapshot.history.messages.iter()
                    .filter_map(|row| row["chatId"].as_str().map(str::to_owned)).collect();
                ids.insert(previous.message_id.clone());
                for (index, row) in snapshot.history.messages.iter().enumerate().filter(|(_, row)| needs_history_id(row)) {
                    let id = loop {
                        let id = uuid::Uuid::new_v4().to_string();
                        if ids.insert(id.clone()) { break id; }
                    };
                    assignments.push(IdAssignment { index: snapshot.history.offset() + index, original_hash: row_hash(row)?, id });
                }
                let mut planned = previous.clone();
                let plan = planned.preparation.as_mut().unwrap();
                plan.normalization = if assignments.is_empty() {
                    plan.normalized_at = Some(now_millis()?);
                    Normalization::Settled { receipt: None }
                } else { Normalization::Pending { assignments: Some(assignments.clone()) } };
                self.generation_replace_record_checked(&owner.ticket, &previous, &planned, external_hard)?;
                previous = planned;
                assignments
            }
            Normalization::Settled { .. } => unreachable!(),
        };
        if assignments.is_empty() { return Ok(status(&owner.ticket, &previous)); }
        let request_id = uuid::Uuid::new_v4().to_string();
        let commit = normalization_commit(&previous.target, snapshot.history.offset(), &snapshot.history.messages, &assignments, snapshot.history.revision, &request_id)?;
        let attempt = Attempt { request_id, expected_revision: commit.expected_revision,
            intent_digest: super::lww::commit_intent_digest(&commit)?, kind: AttemptKind::HistoryIds, edited_count: None, settles_memory: false, supa_memory_written: false, hypa_v2_written: false, hypa_v3_written: false, records_written: Vec::new() };
        let mut issued = previous.clone();
        issued.attempt = Some(attempt.clone());
        let hold = |store: &Self| store.generation_barrier(owner, &attempt);
        // The attempt is stored with its intent, so a refusal before the reservation leaves neither.
        let journal = |tx: &Connection| replace_record_in(tx, &owner.ticket, &previous, &issued, external_hard);
        let check = || require_preparing_admission(external_hard);
        let result = self.commit_holding_inner(&commit, external_hard.is_some().then_some(&check as &dyn Fn() -> StoreResult<()>),
            Some(&journal), hold);
        let current = self.generation_record(&owner.ticket)?;
        let resolved = if current.attempt.as_ref() == Some(&attempt) {
            self.generation_resolve_attempt_after(&owner.ticket, &current,
                matches!(&result, Err(StoreError::RevisionConflict { .. } | StoreError::Validation { .. })))?
        } else { current };
        if resolved.preparation.as_ref().is_some_and(|value| matches!(value.normalization, Normalization::Settled { .. })) {
            return Ok(status(&owner.ticket, &resolved));
        }
        result?;
        Err(invalid("receipt-missing").into())
    }

    pub(crate) fn generation_owned_preparation_snapshot(&mut self, owner: &Owner) -> StoreResult<Option<PreparationSnapshot>> {
        Ok(self.generation_owned_response_snapshot(owner)?.map(|(snapshot, _)| snapshot))
    }

    // Claim only the final primary receipt. An auxiliary request is never replayed.
    pub(crate) fn generation_claim_igp(&mut self, owner: &Owner, primary: &OutputReceipt) -> StoreResult<bool> {
        let gate = segment_gate(&owner.ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let previous = self.generation_record(&owner.ticket)?;
        require_owner(&previous, owner)?;
        let execution = previous.execution.as_ref().ok_or_else(|| invalid("execution-evidence-lost"))?;
        if previous.phase != Phase::Running || execution.cancel.is_some() || execution.terminal.is_some()
            || execution.igp_claimed { return Ok(false); }
        let sequence = primary_sequence(&previous);
        if primary.empty_choices() || primary.source_sequence != sequence
            || !matches!(self.generation_output_receipt(&previous, sequence, &primary.output_hash)?,
                ReceiptCheck::Verified(receipt) if receipt == *primary) {
            return Err(invalid("output-evidence-unavailable"));
        }
        let reroll = previous.preparation.as_ref().is_some_and(|value| value.reroll_attempt.is_some());
        let (snapshot, fence, row) = self.generation_output_view(&previous, reroll)?;
        if fence != previous.fence || !reroll_matches(&previous, &snapshot.conversation)
            || (reroll && !row.as_ref().is_some_and(|row| send_mode::tracked_reroll_predecessor(
                &snapshot.conversation["rerollRecovery"], row, output_index(&previous)))) {
            self.generation_stale(&owner.ticket, &previous)?;
            return Ok(false);
        }
        let mut next = previous.clone();
        next.execution.as_mut().unwrap().igp_claimed = true;
        self.generation_replace_record(&owner.ticket, &previous, &next)?;
        Ok(true)
    }

    pub(crate) fn generation_append_igp(&mut self, owner: &Owner, checkpoint: &Checkpoint) -> StoreResult<Status> {
        let gate = segment_gate(&owner.ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let previous = self.generation_record(&owner.ticket)?;
        require_owner(&previous, owner)?;
        if checkpoint.sequence != primary_sequence(&previous) + 1
            || !previous.execution.as_ref().is_some_and(|run| run.igp_claimed) {
            return Err(invalid("checkpoint-sequence"));
        }
        self.generation_write_checkpoint_held(owner, previous, checkpoint, None, None, false)
    }

    pub(crate) fn generation_owned_response_snapshot(&mut self, owner: &Owner) -> StoreResult<Option<(PreparationSnapshot, u64)>> {
        let gate = segment_gate(&owner.ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let previous = self.generation_record(&owner.ticket)?;
        require_owner(&previous, owner)?;
        let previous = self.generation_resolve_preparation(&owner.ticket, &previous)?;
        if previous.phase != Phase::Running || previous.preparing.as_ref().is_some_and(|value| value.hard_cancel || value.completion.is_some()) {
            return Ok(None);
        }
        if !previous.preparation.as_ref().is_some_and(|value| matches!(value.normalization, Normalization::Settled { .. })) {
            return Err(invalid("normalization-pending"));
        }
        match self.generation_preparation_for_record(&previous) {
            Ok((snapshot, fence)) if fence == previous.fence => Ok(Some((snapshot, previous.message_time))),
            Ok(_) | Err(StoreError::Validation { .. }) => { self.generation_stale(&owner.ticket, &previous)?; Ok(None) }
            Err(error) => Err(error),
        }
    }

    #[cfg(test)]
    pub(crate) fn generation_mark_prepared(&mut self, owner: &Owner) -> StoreResult<Status> {
        self.generation_preparation_result(owner, None, None)
    }

    #[cfg(test)]
    pub(crate) fn generation_fail_preparation(&mut self, owner: &Owner, error: PreparationError) -> StoreResult<Status> {
        self.generation_preparation_result(owner, Some(PreparationEnd::Failed(&error)), None)
    }

    // Persists the ready mark and the owned lifecycle in one record replacement.
    #[cfg(test)]
    pub(crate) fn generation_mark_ready_owned(&mut self, owner: &Owner, lifecycle_id: &str) -> StoreResult<Status> {
        if !canonical_uuid(lifecycle_id) { return Err(invalid("invalid-lifecycle")); }
        self.generation_preparation_result(owner, None, Some(lifecycle_id))
    }

    #[cfg(test)]
    fn generation_preparation_result(&mut self, owner: &Owner, end: Option<PreparationEnd>, lifecycle: Option<&str>) -> StoreResult<Status> {
        let gate = segment_gate(&owner.ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let previous = self.generation_record(&owner.ticket)?;
        require_owner(&previous, owner)?;
        if previous.preparing.is_some() { return Err(invalid("preparing-owned")); }
        if let Some(execution) = &previous.execution {
            if lifecycle == Some(execution.lifecycle_id.as_str()) { return Ok(status(&owner.ticket, &previous)); }
            return Err(invalid("execution-owned"));
        }
        let previous = self.generation_resolve_preparation(&owner.ticket, &previous)?;
        if previous.phase != Phase::Running { return Ok(status(&owner.ticket, &previous)); }
        match self.generation_snapshot(&previous.target, false) {
            Ok((_, fence)) if fence == previous.fence => {},
            Ok(_) | Err(StoreError::Validation { .. }) => return self.generation_stale(&owner.ticket, &previous),
            Err(error) => return Err(error),
        }
        let mut next = previous.clone();
        let preparation = next.preparation.as_mut().ok_or_else(|| invalid("preparation-required"))?;
        if end.is_none() && !matches!(preparation.normalization, Normalization::Settled { .. }) { return Err(invalid("normalization-pending")); }
        if lifecycle.is_some() && preparation.ready { return Err(invalid("ready-unowned")); }
        preparation.ready = end.is_none();
        preparation.host = None;
        if preparation.ready { preparation.ready_at = Some(now_millis()?); }
        preparation.error = end.and_then(PreparationEnd::durable_error);
        preparation.stopped = matches!(end, Some(PreparationEnd::Stopped));
        if let Some(end) = end { next.phase = end.phase(); }
        next.execution = lifecycle.map(|lifecycle_id| Execution { lifecycle_id: lifecycle_id.into(), dispatch_id: None, dispatch_attempts: 0,
            cancel: None, terminal: None, output_receipt: None, igp_claimed: false });
        self.generation_replace_record(&owner.ticket, &previous, &next)?;
        Ok(status(&owner.ticket, &next))
    }

    pub(crate) fn generation_cancel(&mut self, ticket: &Ticket) -> StoreResult<Status> {
        self.generation_cancel_for(ticket, CancelReason::User)
    }

    pub(crate) fn generation_cancel_for(&mut self, ticket: &Ticket, reason: CancelReason) -> StoreResult<Status> {
        self.generation_cancel_with_output(ticket, reason, None)
    }

    // An owned operation records the decision; its owner or recovery settles the phase.
    pub(crate) fn generation_cancel_with_output(&mut self, ticket: &Ticket, reason: CancelReason,
        closing: Option<&(Owner, StreamClosing)>) -> StoreResult<Status> {
        let gate = segment_gate(ticket)?;
        #[cfg(test)]
        if matches!(gate.try_lock(), Err(std::sync::TryLockError::WouldBlock)) {
            FINISH_WAITING_FOR_SEGMENT.with(|hook| hook.borrow_mut().take()).map(|hook| hook());
        }
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let mut previous = self.generation_record(ticket)?;
        // A new document may ask to cancel before reading the status of a dead stream.
        // Settle its previous process's published output and decisions first.
        if closing.is_none() && previous.phase == Phase::Running
            && previous.session.as_deref() != Some(runtime_session_id())
            && previous.preparation.as_ref().is_some_and(|preparation| preparation.streaming)
            && previous.execution.as_ref().is_some_and(|execution| execution.dispatch_id.is_some()) {
            return self.generation_recover_held(ticket, &previous);
        }
        if previous.preparing.is_some() {
            if previous.phase.terminal() { return Ok(status(ticket, &previous)); }
            let mut next = previous.clone();
            let preparing = next.preparing.as_mut().unwrap();
            preparing.cancel.get_or_insert(reason);
            preparing.hard_cancel |= reason != CancelReason::User;
            if matches!(preparing.completion, Some(PreparingCompletion::Ready)) {
                preparing.completion = Some(PreparingCompletion::Cancelled { reason: preparing.cancel.unwrap() });
            }
            if next != previous { self.generation_replace_record(ticket, &previous, &next)?; }
            let resolved = self.generation_resolve_attempt(ticket, &next)?;
            return Ok(status(ticket, &resolved));
        }
        // A pinned failure or stop already decided how the send ends.
        if previous.preparation.as_ref().is_some_and(|preparation| preparation.pinned_phase().is_some()) {
            return Ok(status(ticket, &self.generation_resolve_preparation(ticket, &previous)?));
        }
        if reason == CancelReason::User && previous.execution.as_ref().is_some_and(|execution| execution.igp_claimed
            && execution.cancel.is_none() && execution.terminal.is_none()) && previous.phase == Phase::Running {
            // Stop during IGP completes the already committed Send. Resolve a racing append before choosing its receipt.
            let previous = self.generation_resolve_attempt(ticket, &previous)?;
            if previous.phase.terminal() { return Ok(status(ticket, &previous)); }
            let hash = previous.output_hash.as_deref().ok_or_else(|| invalid("output-evidence-unavailable"))?;
            if !may_complete(&previous, previous.checkpoint)
                || !matches!(self.generation_output_receipt(&previous, previous.checkpoint, hash)?, ReceiptCheck::Verified(_)) {
                return Err(invalid("output-evidence-unavailable"));
            }
            let mut next = previous.clone();
            next.execution.as_mut().unwrap().terminal = Some(TerminalDecision::Normal {
                sequence: previous.checkpoint, output_hash: hash.to_owned(), follow_up: None, resend_chat: false,
            });
            self.generation_replace_record(ticket, &previous, &next)?;
            return Ok(status(ticket, &next));
        }
        if let Some(execution) = &previous.execution {
            if !previous.phase.terminal() && execution.cancel.is_none() && execution.terminal.is_none() {
                if let Some((owner, stream)) = closing {
                    if &owner.ticket != ticket { return Err(invalid("stale-owner")); }
                    require_owner(&previous, owner)?;
                    if let Some(output) = &stream.output {
                        previous = self.generation_close_output_held(owner, previous, output)?;
                    }
                }
                if previous.phase.terminal() { return Ok(status(ticket, &previous)); }
                let mut next = previous.clone();
                if let Some(execution) = next.execution.as_mut() {
                    execution.cancel = Some(reason);
                    // An acknowledged streamed Stop must keep its decision if this process exits
                    // before the owner can finish settling the phase.
                    if closing.is_some() { execution.terminal = Some(TerminalDecision::Cancelled { reason }); }
                }
                self.generation_replace_record(ticket, &previous, &next)?;
                previous = next;
            }
            return Ok(status(ticket, &self.generation_resolve_attempt(ticket, &previous)?));
        }
        let previous = self.generation_resolve_attempt(ticket, &previous)?;
        if previous.phase.terminal() { return Ok(status(ticket, &previous)); }
        match self.generation_snapshot(&previous.target, false) {
            Ok((_, fence)) if fence == previous.fence => {},
            Ok(_) | Err(StoreError::Validation { .. }) => return self.generation_stale(ticket, &previous),
            Err(error) => return Err(error),
        }
        let mut next = previous.clone();
        next.phase = if previous.phase == Phase::Running && previous.session.as_deref() != Some(runtime_session_id()) { Phase::Interrupted } else { Phase::Cancelled };
        self.generation_replace_record(ticket, &previous, &next)?;
        Ok(status(ticket, &next))
    }

    pub(crate) fn generation_status(&self, ticket: &Ticket) -> StoreResult<Status> {
        Ok(status(ticket, &self.generation_record(ticket)?))
    }

    #[cfg(test)]
    pub(crate) fn generation_start(&mut self, ticket: &Ticket) -> StoreResult<Start> {
        self.generation_reconcile_orphans()?;
        let gate = segment_gate(ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let previous = self.generation_record(ticket)?;
        if previous.phase != Phase::Reserved { return Ok(Start::Existing(status(ticket, &previous))); }
        let (history, fence) = self.generation_record_history(&previous)?;
        let mut next = previous.clone();
        if fence != previous.fence {
            next.phase = Phase::Stale;
            self.generation_replace_record(ticket, &previous, &next)?;
            return Ok(Start::Existing(status(ticket, &next)));
        }
        next.phase = Phase::Running;
        next.session = Some(runtime_session_id().to_owned());
        next.owner = Some(uuid::Uuid::new_v4().to_string());
        let tx = self.device_store_mut()?.transaction()?;
        let mut journal = read_journal(&tx)?.ok_or_else(|| invalid("expired-ticket"))?;
        if journal.record(ticket)? != &previous { return Err(StoreError::CommitBusy); }
        if journal.records.values().filter(|record| record.phase == Phase::Running || record.attempt.is_some()).count() >= MAX_ACTIVE {
            return Err(invalid("active-limit"));
        }
        if journal.records.values().any(|record| record.phase == Phase::Running
            && record.target.library_identity == next.target.library_identity
            && record.target.character_id == next.target.character_id
            && record.target.conversation_id == next.target.conversation_id) {
            return Err(invalid("target-active"));
        }
        journal.records.insert(ticket.sequence.0, next.clone());
        write_journal(&tx, &journal)?;
        tx.commit()?;
        let owner = Owner { ticket: ticket.clone(), session: runtime_session_id().to_owned(), token: next.owner.clone().unwrap() };
        Ok(Start::Started { owner, history, status: status(ticket, &next) })
    }

    fn generation_device_lock(&self) -> StoreResult<Connection> {
        let path = self.device_store()?.connection().path().filter(|path| !path.is_empty()).ok_or_else(|| invalid("device-path"))?;
        let db = crate::sqlite_open::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        db.busy_timeout(Duration::ZERO)?;
        db.execute_batch("BEGIN IMMEDIATE").map_err(|error| match error {
            rusqlite::Error::SqliteFailure(ref code, _) if matches!(code.code, rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked) => StoreError::CommitBusy,
            error => error.into(),
        })?;
        Ok(db)
    }

    fn generation_barrier(&self, owner: &Owner, attempt: &Attempt) -> StoreResult<DeviceBarrier> {
        let db = self.generation_device_lock()?;
        let journal = read_journal(&db)?.ok_or_else(|| invalid("expired-ticket"))?;
        let record = journal.record(&owner.ticket)?;
        require_owner(record, owner)?;
        if record.phase != Phase::Running || record.attempt.as_ref() != Some(attempt) { return Err(invalid("stale-owner")); }
        if record.preparing.as_ref().is_some_and(|value| value.hard_cancel) { return Err(invalid("preparing-invalidated")); }
        if super::lww::authority(&db)? != record.target.binding_authority { return Err(invalid("stale-target")); }
        let digest: String = db.query_row("SELECT digest FROM lww_intents WHERE request_id=?1", [&attempt.request_id], |row| row.get(0))?;
        if digest != attempt.intent_digest { return Err(invalid("intent-integrity")); }
        Ok(DeviceBarrier { _connection: db })
    }

    pub(crate) fn generation_inlay_root(&self, owner: &Owner, lifecycle_id: &str, dispatch_id: &str) -> StoreResult<std::path::PathBuf> {
        let record = self.generation_record(&owner.ticket)?;
        require_image_dispatch(&record, owner, lifecycle_id, dispatch_id)?;
        if self.lww_binding_authority()? != record.target.binding_authority || self.library_identity()? != record.target.library_identity {
            return Err(invalid("stale-target"));
        }
        Ok(self.repository_root().to_owned())
    }

    pub(crate) fn generation_publish_inlay(&mut self, owner: &Owner, lifecycle_id: &str, dispatch_id: &str,
        cancelled: &AtomicBool, mut prepared: PreparedInlay) -> StoreResult<i64> {
        let check = || if cancelled.load(Ordering::Acquire) { Err(invalid("execution-closed")) } else { Ok(()) };
        check()?;
        let gate = segment_gate(&owner.ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let record = self.generation_record(&owner.ticket)?;
        require_image_dispatch(&record, owner, lifecycle_id, dispatch_id)?;
        let target = &record.target;
        prepared.alias.metadata = json!({ "createdAt": prepared.created_at, "charId": target.character_id, "chatId": target.conversation_id });
        let mut retries = 0;
        loop {
            check()?;
            let (snapshot, fence) = self.generation_snapshot(target, false)?;
            if fence != record.fence || !reroll_matches(&record, &snapshot.conversation) { return Err(invalid("stale-target")); }
            if self.read_asset_alias("inlay", &prepared.alias.key, None)?.is_some() { return Err(invalid("inlay-exists")); }
            if !prepared.job.is_sealed() { prepared.job.seal(self, prepared.created_at)?; }
            let commit = WorkingSetCommit {
                expected_revision: snapshot.revision, binding_authority: Some(target.binding_authority), ..Default::default()
            };
            // The alias has its own library receipt. It must neither consume the reply checkpoint
            // nor be issued again when only completion of the device intent failed.
            let mut committed_revision = None;
            let document = crate::generation_diagnostics::commit_document();
            let result = self.waiting_for_admission(|store| {
                store.lww_commit_holding(&commit, std::slice::from_ref(&prepared.alias), &mut committed_revision,
                    None, Some(&|_| check()), |store| {
                        let db = store.generation_device_lock()?;
                        let journal = read_journal(&db)?.ok_or_else(|| invalid("expired-ticket"))?;
                        if journal.record(&owner.ticket)? != &record || super::lww::authority(&db)? != target.binding_authority {
                            return Err(invalid("stale-target"));
                        }
                        check()?;
                        Ok(DeviceBarrier { _connection: db })
                    })
            });
            crate::generation_diagnostics::commit_finished(document, commit.expected_revision, &result, committed_revision);
            if let Some(revision) = committed_revision {
                prepared.outcome = CasReleaseOutcome::Committed;
                return Ok(revision);
            }
            match result {
                Err(StoreError::RevisionConflict { .. }) if retries < MAX_REVISION_RETRIES => retries += 1,
                Err(error) => return Err(error),
                Ok(_) => return Err(invalid("receipt-missing")),
            }
        }
    }

    fn generation_resolve_attempt(&mut self, ticket: &Ticket, previous: &Record) -> StoreResult<Record> {
        self.generation_resolve_attempt_after(ticket, previous, false)
    }

    fn generation_resolve_preparation(&mut self, ticket: &Ticket, previous: &Record) -> StoreResult<Record> {
        let resolved = self.generation_resolve_attempt(ticket, previous)?;
        self.generation_finish_preparation_end(ticket, &resolved)
    }

    // A pinned failure ends Failed and a pinned stop Cancelled, under the record's fence, once no attempt is pending.
    fn generation_finish_preparation_end(&mut self, ticket: &Ticket, previous: &Record) -> StoreResult<Record> {
        let Some(phase) = previous.preparation.as_ref().and_then(Preparation::pinned_phase) else { return Ok(previous.clone()) };
        if previous.phase != Phase::Running || previous.attempt.is_some() { return Ok(previous.clone()); }
        match self.generation_snapshot(&previous.target, false) {
            Ok((_, fence)) if fence == previous.fence => {},
            Ok(_) | Err(StoreError::Validation { .. }) => return self.generation_stale_record(ticket, previous),
            Err(error) => return Err(error),
        }
        let mut next = previous.clone();
        next.phase = phase;
        self.generation_replace_record(ticket, previous, &next)?;
        Ok(next)
    }

    fn generation_resolve_attempt_after(&mut self, ticket: &Ticket, previous: &Record, known_unapplied: bool) -> StoreResult<Record> {
        let Some(attempt) = &previous.attempt else { return Ok(previous.clone()) };
        let mut known_unapplied = known_unapplied;
        // Receipts outlive a binding or library switch, so the attempt still resolves exactly; the record then ends Stale.
        let retargeted = self.lww_binding_authority()? != previous.target.binding_authority
            || self.library_identity()? != previous.target.library_identity;
        if !known_unapplied { self.lww_recover_intents()?; }
        // Removing an intent that applied nothing also clears its attempt.
        let current = self.generation_record(ticket)?;
        if current.attempt.as_ref().map(|value| &value.request_id) != Some(&attempt.request_id) { return Ok(current); }
        let receipt: Option<(String, i64)> = self.connection.query_row(
            "SELECT digest,revision FROM lww_requests WHERE request_id=?1", [&attempt.request_id], |row| Ok((row.get(0)?, row.get(1)?))).optional()?;
        let mut pending: bool = self.device_store()?.connection().query_row(
            "SELECT EXISTS(SELECT 1 FROM lww_intents WHERE request_id=?1)", [&attempt.request_id], |row| row.get(0))?;
        if let Some((digest, revision)) = &receipt {
            if digest != &attempt.intent_digest || attempt.expected_revision.checked_add(1) != Some(*revision) { return Err(invalid("receipt-integrity")); }
        }
        if pending && retargeted {
            // Only the original library can prove that discarding a quarantined intent loses no uncertain write.
            if self.library_identity()? == previous.target.library_identity {
                if let Some(intent) = self.lww_quarantined_intents()?.into_iter().find(|intent| intent.request_id == attempt.request_id && intent.discardable) {
                    let digest: String = self.device_store()?.connection().query_row(
                        "SELECT digest FROM lww_intents WHERE request_id=?1", [&attempt.request_id], |row| row.get(0))?;
                    if digest != attempt.intent_digest { return Err(invalid("intent-integrity")); }
                    if self.lww_discard_quarantined_intent(&attempt.request_id, &intent.token, self.revision()?)? && receipt.is_none() {
                        known_unapplied = true;
                    }
                    let current = self.generation_record(ticket)?;
                    if current.attempt.as_ref().map(|value| &value.request_id) != Some(&attempt.request_id) { return Ok(current); }
                    pending = self.device_store()?.connection().query_row(
                        "SELECT EXISTS(SELECT 1 FROM lww_intents WHERE request_id=?1)", [&attempt.request_id], |row| row.get(0))?;
                }
            }
            // Keep the exact attempt and its capacity obligation when proof is unavailable. Never replay to the new target.
            if pending { return if previous.phase.terminal() { Ok(previous.clone()) } else { self.generation_stale_record(ticket, previous) }; }
        }
        let mut next = previous.clone();
        if let Some((digest, revision)) = receipt {
            if digest != attempt.intent_digest || attempt.expected_revision.checked_add(1) != Some(revision) { return Err(invalid("receipt-integrity")); }
            if pending { return Err(StoreError::CommitBusy); }
            next.committed_revision = Some(revision);
            if matches!(attempt.kind, AttemptKind::ToolCalls | AttemptKind::Output { tool_calls: true, .. }) {
                next.tool_write = Some(ToolWrite::Committed(EffectReceipt {
                    request_id: attempt.request_id.clone(), digest: attempt.intent_digest.clone(), revision }));
            }
            let count = match &attempt.kind {
                AttemptKind::ToolCalls => previous.fence.count,
                AttemptKind::Output { sequence, output_hash, .. } => {
                    next.checkpoint = *sequence;
                    next.output_hash = Some(output_hash.clone());
                    if let Some(execution) = next.execution.as_mut() {
                        execution.output_receipt = Some(OutputReceipt { request_id: attempt.request_id.clone(),
                            intent_digest: attempt.intent_digest.clone(), receipt_revision: revision,
                            source_sequence: *sequence, output_hash: output_hash.clone() });
                    }
                    if output_hash == &empty_choices_hash() { history_count_before_output(previous) } else { output_index(previous) + 1 }
                }
                AttemptKind::HistoryIds => {
                    let preparation = next.preparation.as_mut().ok_or_else(|| invalid("preparation-required"))?;
                    preparation.normalization = Normalization::Settled {
                        receipt: Some((attempt.request_id.clone(), attempt.intent_digest.clone(), revision)),
                    };
                    preparation.normalized_at = Some(now_millis()?);
                    previous.initial_count
                }
                AttemptKind::Effect { effect } => {
                    let preparation = next.preparation.as_mut().ok_or_else(|| invalid("preparation-required"))?;
                    *preparation.effects.get_mut(*effect) = EffectState::Settled {
                        receipt: Some((attempt.request_id.clone(), attempt.intent_digest.clone(), revision)),
                    };
                    // The same receipt proves the prepared marker was stored with Variables.
                    if attempt.settles_memory { preparation.effects.memory = EffectState::Settled { receipt: None }; }
                    // The receipt proves the rows were written, whatever the target holds now.
                    if attempt.edited_count.is_some() { preparation.edited_count = attempt.edited_count; }
                    if attempt.supa_memory_written { preparation.supa_memory_written = true; }
                    if attempt.hypa_v2_written { preparation.hypa_v2_written = true; }
                    if attempt.hypa_v3_written { preparation.hypa_v3_written = true; }
                    if !attempt.records_written.is_empty() { preparation.records_written = attempt.records_written.clone(); }
                    attempt.edited_count.unwrap_or(previous.initial_count)
                }
            };
            next.attempt = None;
            // A reply with no choices or a failing hook that falls back to the same text can retain the message fence.
            let may_keep_messages = matches!(&attempt.kind, AttemptKind::Output { sequence, output_hash, .. }
                if output_hash == &empty_choices_hash() || (previous.staged_choices && *sequence == 2 && previous.output_hash.as_ref() == Some(output_hash)));
            let unchanged = matches!(attempt.kind, AttemptKind::Effect { .. } | AttemptKind::ToolCalls) && attempt.edited_count.is_none();
            if retargeted {
                if !next.phase.terminal() { next.phase = Phase::Stale; }
            } else {
                match self.generation_snapshot(&previous.target, false) {
                    Ok((_, fence)) if (unchanged || may_keep_messages) && fence == previous.fence => {}
                    Ok((_, fence)) if !unchanged && fence.count == count
                        && fence.messages.as_ref().is_some_and(|unit| unit.version == attempt.request_id)
                        && [&fence.character, &fence.conversation].into_iter().zip([&previous.fence.character, &previous.fence.conversation])
                            .all(|(current, prior)| current == prior || current.as_ref().is_some_and(|unit| unit.version == attempt.request_id)) => {
                        next.fence = fence;
                    }
                    Ok(_) => next.phase = Phase::Stale,
                    Err(StoreError::Validation { .. }) => next.phase = Phase::Stale,
                    Err(error) => return Err(error),
                }
            }
        } else if pending {
            return Err(StoreError::CommitBusy);
        } else {
            if !known_unapplied && (matches!(attempt.kind, AttemptKind::Effect { .. } | AttemptKind::ToolCalls)
                || self.library_identity()? != previous.target.library_identity) {
                if retargeted { return if previous.phase.terminal() { Ok(previous.clone()) } else { self.generation_stale_record(ticket, previous) }; }
                return Err(invalid("receipt-missing"));
            }
            if !retargeted && !known_unapplied && matches!(attempt.kind, AttemptKind::HistoryIds)
                && self.generation_snapshot(&previous.target, false)?.1 != previous.fence {
                return Err(invalid("receipt-missing"));
            }
            next.attempt = None;
            if retargeted && !next.phase.terminal() { next.phase = Phase::Stale; }
        }
        self.generation_replace_record(ticket, previous, &next)?;
        Ok(next)
    }

    pub(crate) fn generation_checkpoint(&mut self, owner: &Owner, checkpoint: &Checkpoint) -> StoreResult<Status> {
        self.generation_checkpoint_with(owner, checkpoint, None)
    }

    // The first output row carries the send's generation metadata. A definite revision conflict that left the
    // target unchanged retries with a new frozen request, as the TS save path resends its commit.
    pub(crate) fn generation_checkpoint_with(&mut self, owner: &Owner, checkpoint: &Checkpoint, info: Option<&OutputInfo>) -> StoreResult<Status> {
        self.generation_write_checkpoint(owner, checkpoint, None, info)
    }

    pub(crate) fn generation_begin_batch_stream(&mut self, owner: &Owner, lifecycle_id: &str, info: &OutputInfo) -> StoreResult<bool> {
        let partial = StreamPartial { sequence: 1, text: Cow::Borrowed(""), info: Cow::Borrowed(info) };
        self.generation_store_partial(owner, lifecycle_id, partial, Some(now_millis()?))
    }

    pub(crate) fn generation_save_stream_partial(&mut self, owner: &Owner, lifecycle_id: &str, sequence: u64,
        output: &ClosingOutput) -> StoreResult<bool> {
        let partial = StreamPartial { sequence, text: Cow::Borrowed(&output.text), info: Cow::Borrowed(&output.info) };
        self.generation_store_partial(owner, lifecycle_id, partial, None)
    }

    fn generation_store_partial(&mut self, owner: &Owner, lifecycle_id: &str, partial: StreamPartial<'_>,
        created_at: Option<u64>) -> StoreResult<bool> {
        if owner.session != runtime_session_id() { return Ok(false); }
        partial.validate()?;
        let ticket = &owner.ticket;
        let gate = segment_gate(ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let library = &self.connection;
        let tx = self.device_store.as_mut().map_err(|error| super::unavailable_device_store(error))?.transaction()?;
        let Some(mut journal) = read_journal(&tx)? else { return Ok(false) };
        if ticket.epoch != journal.epoch { return Ok(false); }
        let Some(record) = journal.records.get(&ticket.sequence.0) else { return Ok(false) };
        if require_owner(record, owner).is_err()
            || !stream_partial_execution(record).is_some_and(|execution| execution.lifecycle_id == lifecycle_id)
            || super::lww::authority(&tx)? != record.target.binding_authority
            || super::active_generation(library)? != record.target.library_identity
            || capture_fence(library, &record.target, record.fence.count)? != record.fence {
            return Ok(false);
        }
        let key = stream_partial_key(ticket);
        if read_stream_partial(&tx, &key)?.is_some_and(|stored| stored.sequence >= partial.sequence || stored.text == partial.text) {
            return Ok(false);
        }
        // Checkpoint the timestamp and empty output atomically so recovery observes the same row as the display.
        if let Some(time) = created_at {
            let mut next = record.clone();
            next.message_time = time;
            store_record(&tx, &mut journal, ticket.sequence.0, &next)?;
        }
        let body = serde_json::to_string(&partial)?;
        tx.execute("INSERT INTO device_settings(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![key, body])?;
        tx.commit()?;
        Ok(true)
    }

    #[cfg(test)]
    pub(crate) fn generation_stream_partial(&self, ticket: &Ticket) -> StoreResult<Option<(u64, String)>> {
        Ok(read_stream_partial(self.device_store()?.connection(), &stream_partial_key(ticket))?
            .map(|partial| (partial.sequence, partial.text.into_owned())))
    }

    #[cfg(test)]
    pub(crate) fn generation_output_commit(&mut self, owner: &Owner, checkpoint: &Checkpoint, effects: &PreparedVariablePlan, info: &OutputInfo) -> StoreResult<Status> {
        self.generation_output_commit_with_variants(owner, checkpoint, effects, info, CheckpointRows::Reply { role: MessageRole::Char, variants: Vec::new() })
    }

    #[cfg(test)]
    pub(crate) fn generation_output_commit_with_variants(&mut self, owner: &Owner, checkpoint: &Checkpoint, effects: &PreparedVariablePlan,
        info: &OutputInfo, rows: CheckpointRows) -> StoreResult<Status> {
        self.generation_output_commit_with_inlays(owner, checkpoint, effects, info, rows, &[])
    }

    /// The buffered output, with the texts of its response variants when a `multiline` result gave two or more.
    pub(crate) fn generation_output_commit_with_inlays(&mut self, owner: &Owner, checkpoint: &Checkpoint, effects: &PreparedVariablePlan,
        info: &OutputInfo, rows: CheckpointRows, inlays: &[String]) -> StoreResult<Status> {
        let sequence = if matches!(rows, CheckpointRows::FinalChoices { .. }) { 2 } else { 1 };
        if checkpoint.sequence != sequence { return Err(invalid("checkpoint-sequence")); }
        if let CheckpointRows::Reply { variants, .. } | CheckpointRows::FinalChoices { variants, .. } = &rows {
            if variants.len() == 1 || variants.iter().any(|text| text.len() > MAX_OUTPUT_BYTES) { return Err(invalid("checkpoint-limit")); }
        }
        if matches!(rows, CheckpointRows::FirstChoice { .. }) && (!effects.is_empty() || !info.tool_calls.is_empty()) {
            return Err(invalid("output-edits"));
        }
        let gate = segment_gate(&owner.ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let previous = self.generation_record(&owner.ticket)?;
        self.generation_write_checkpoint_with_variants(owner, previous, checkpoint, Some(effects), Some(info), false, rows, inlays)
    }

    fn generation_write_checkpoint(&mut self, owner: &Owner, checkpoint: &Checkpoint, effects: Option<&PreparedVariablePlan>, info: Option<&OutputInfo>) -> StoreResult<Status> {
        let gate = segment_gate(&owner.ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let previous = self.generation_record(&owner.ticket)?;
        self.generation_write_checkpoint_held(owner, previous, checkpoint, effects, info, false)
    }

    fn generation_write_checkpoint_held(&mut self, owner: &Owner, previous: Record, checkpoint: &Checkpoint,
        effects: Option<&PreparedVariablePlan>, info: Option<&OutputInfo>, closing: bool) -> StoreResult<Status> {
        self.generation_write_checkpoint_with_variants(owner, previous, checkpoint, effects, info, closing, CheckpointRows::Reply { role: MessageRole::Char, variants: Vec::new() }, &[])
    }

    #[allow(clippy::too_many_arguments)]
    fn generation_write_checkpoint_with_variants(&mut self, owner: &Owner, previous: Record, checkpoint: &Checkpoint,
        effects: Option<&PreparedVariablePlan>, info: Option<&OutputInfo>, closing: bool, output: CheckpointRows, inlays: &[String]) -> StoreResult<Status> {
        if checkpoint.text.len() > MAX_OUTPUT_BYTES || checkpoint.sequence == 0 { return Err(invalid("checkpoint-limit")); }
        require_owner(&previous, owner)?;
        let mut previous = self.generation_resolve_attempt(&owner.ticket, &previous)?;
        if !preparation_ready(&previous) { return Err(invalid("preparation-pending")); }
        let output_hash = output.hash(&checkpoint.text);
        let final_choices = matches!(output, CheckpointRows::FinalChoices { .. });
        let igp_append = previous.execution.as_ref().is_some_and(|run| run.igp_claimed);
        if igp_append && (checkpoint.sequence != primary_sequence(&previous) + 1 || effects.is_some() || info.is_some() || closing) {
            return Err(invalid("checkpoint-sequence"));
        }
        let staged_choices = final_choices || matches!(output, CheckpointRows::FirstChoice { .. })
            || (igp_append && previous.staged_choices);
        let (empty_choices, role, variants) = match &output {
            CheckpointRows::EmptyChoices => (true, MessageRole::Char, &[][..]),
            CheckpointRows::FirstChoice { role } => (false, *role, &[][..]),
            CheckpointRows::Reply { role, variants } | CheckpointRows::FinalChoices { role, variants, .. } =>
                (false, *role, variants.as_slice()),
        };
        if (empty_choices && !checkpoint.text.is_empty()) || (previous.checkpoint > 0 && previous.staged_choices != staged_choices) {
            return Err(invalid("checkpoint-sequence"));
        }
        if (empty_choices || staged_choices) && (continues(&previous) || previous.execution.is_none()
            || !previous.preparation.as_ref().is_some_and(|preparation| !preparation.streaming)) {
            return Err(invalid("checkpoint-sequence"));
        }
        if checkpoint.sequence == previous.checkpoint {
            if previous.output_hash.as_deref() != Some(output_hash.as_str()) { return Err(invalid("checkpoint-integrity")); }
            return Ok(status(&owner.ticket, &previous));
        }
        if previous.phase != Phase::Running { return Err(invalid("stale-owner")); }
        if let Some(execution) = &previous.execution {
            if execution.dispatch_id.is_none() { return Err(invalid("dispatch-required")); }
            // A decision admitted before this segment closes output; one admitted after it retains this output.
            if execution.cancel.is_some() || execution.terminal.is_some() { return Err(invalid("execution-closed")); }
        }
        if previous.output_hash.as_deref() == Some(&empty_choices_hash()) { return Err(invalid("checkpoint-sequence")); }
        if previous.checkpoint.checked_add(1) != Some(checkpoint.sequence) { return Err(invalid("checkpoint-sequence")); }
        if let CheckpointRows::FinalChoices { first, .. } = &output {
            if !matches!(self.generation_output_receipt(&previous, 1, &first.output_hash)?, ReceiptCheck::Verified(receipt) if receipt == *first) {
                return Err(invalid("output-evidence-unavailable"));
            }
        }
        let mut retries = 0;
        let keys = send_effect_unit_keys(&previous.target)?;
        loop {
            let index = output_index(&previous);
            let continuing = continues(&previous);
            let replacing = continuing || previous.checkpoint > 0;
            let (mut snapshot, fence, existing) = match self.generation_output_view(&previous, replacing) {
                Ok(snapshot) => snapshot,
                Err(StoreError::Validation { .. }) => return self.checkpoint_stale(owner, &previous, closing),
                Err(error) => return Err(error),
            };
            if fence != previous.fence || !reroll_matches(&previous, &snapshot.conversation) {
                return self.checkpoint_stale(owner, &previous, closing);
            }
            if igp_append && !existing.as_ref().and_then(|row| row["data"].as_str())
                .is_some_and(|text| checkpoint.text.starts_with(text)) {
                return self.checkpoint_stale(owner, &previous, closing);
            }
            // The final choices also write candidates, timings and effects when the selected text stayed the same.
            if !final_choices && previous.output_hash.as_deref() == Some(output_hash.as_str()) {
                let mut next = previous.clone();
                next.checkpoint = checkpoint.sequence;
                self.generation_replace_record(&owner.ticket, &previous, &next)?;
                return Ok(status(&owner.ticket, &next));
            }
            let replacing_reroll = (continuing && previous.checkpoint == 0 || final_choices || igp_append)
                && previous.preparation.as_ref().is_some_and(|preparation| preparation.reroll_attempt.is_some());
            let predecessor = if replacing_reroll {
                let Some(row) = existing.as_ref().filter(|row| send_mode::tracked_reroll_predecessor(&snapshot.conversation["rerollRecovery"], row, index))
                else { return self.checkpoint_stale(owner, &previous, closing); };
                row["chatId"].as_str().map(str::to_owned)
            } else { None };
            let mut message = if let Some(row) = existing {
                let expected = if previous.checkpoint > 0 { Some(previous.message_id.as_str()) }
                    else { previous.preparation.as_ref().and_then(|preparation| preparation.continued_message_id.as_deref()) };
                if expected.is_some_and(|id| row["chatId"].as_str() != Some(id)) { return Err(invalid("stale-output")); }
                row
            } else { json!({}) };
            if !empty_choices && (previous.checkpoint == 0 || final_choices) {
                let role = if continuing { MessageRole::Char } else { role };
                let Value::Object(fields) = json!({ "role": role, "data": checkpoint.text, "chatId": previous.message_id,
                    "saying": previous.target.character_id, "time": previous.message_time }) else { unreachable!() };
                message.as_object_mut().expect("output row is an object").extend(fields);
                if let Some(info) = info {
                    let stage1 = previous.preparation.as_ref().and_then(|value| Some(value.ready_at?.saturating_sub(value.normalized_at?))).unwrap_or(0);
                    message["generationInfo"] = json!({ "model": info.model, "generationId": previous.message_id,
                        "inputTokens": info.input_tokens, "outputTokens": info.output_tokens, "maxContext": info.max_context,
                        "stageTiming": { "stage1": stage1, "stage2": 0, "stage3": info.stage3, "stage4": info.stage4_started.map(|start| u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)).unwrap_or(0) } });
                    message["promptInfo"] = info.prompt_info.clone().unwrap_or_else(|| json!({}));
                }
                if !variants.is_empty() {
                    // Each candidate copies the row as the send appended it, before its stage timings were recorded.
                    let mut snapshot = message.clone();
                    if let Some(fields) = snapshot.as_object_mut() { fields.remove("responseVariants"); }
                    if let Some(timing) = snapshot.pointer_mut("/generationInfo/stageTiming") { timing["stage3"] = json!(0); timing["stage4"] = json!(0); }
                    let group = &previous.message_id;
                    let candidates: Vec<Value> = variants.iter().enumerate().map(|(index, text)| {
                        let mut row = snapshot.clone();
                        row["data"] = Value::String(text.clone());
                        json!({ "id": format!("{group}:{index}"), "messages": [row] })
                    }).collect();
                    message["responseVariants"] = json!({ "groupId": group, "selectedId": format!("{group}:0"), "candidates": candidates });
                }
            } else if !empty_choices {
                message["data"] = Value::String(checkpoint.text.clone());
            }
            let before_count = history_count_before_output(&previous);
            let mut start = index;
            let mut delete_count = i64::from(replacing);
            let mut rows = Vec::new();
            let mut units = None;
            if let Some(effects) = effects {
                match variable_mutation(&snapshot, None, effects, &keys, &previous.target, before_count)? {
                    EffectPlan::Settled => {}
                    EffectPlan::Stale => return self.generation_stale(&owner.ticket, &previous),
                    EffectPlan::Mutations(mutations) => units = Some(mutations),
                    EffectPlan::Edits { units: mutations, messages: ConversationMutation::ReplaceRange {
                        start: first, delete_count: replaced, messages, ..
                    }, count } if (previous.checkpoint == 0 || final_choices) && count == before_count && first + replaced == before_count => {
                        if previous.preparation.as_ref().and_then(|value| value.window)
                            .is_some_and(|window| usize::try_from(first).map_or(true, |first| first < window.start)) {
                            return Err(invalid("window-edits"));
                        }
                        start = first;
                        // The pass used the pre-output snapshot, so its suffix excludes the appended first choice.
                        delete_count = replaced + i64::from(final_choices);
                        rows = messages;
                        if continuing {
                            // The final response replaces the old tail, already included in the planned suffix.
                            rows.pop().ok_or_else(|| invalid("output-edits"))?;
                        }
                        units = (!mutations.is_empty()).then_some(mutations);
                    }
                    EffectPlan::Edits { .. } => return Err(invalid("output-edits")),
                }
            }
            if !empty_choices && previous.preparation.as_ref().is_some_and(|preparation| preparation.reroll_attempt.is_some()) {
                let absolute_index = usize::try_from(index).map_err(|_| invalid("reroll-recovery"))?;
                // Recovery compares the row with its saved copy. The LWW unit stores nested keys in canonical order.
                let canonical = risunest_sync_wire::payload_value::encode(&message).map_err(super::lww::error)?;
                message = serde_json::from_slice(&canonical)?;
                let recovery = &mut snapshot.conversation["rerollRecovery"];
                let tracked = if let Some(predecessor) = predecessor.as_deref() {
                    send_mode::replace_tracked_reroll(recovery, predecessor, &message, absolute_index)
                } else { send_mode::track_reroll(recovery, &message, absolute_index) };
                tracked.ok_or_else(|| invalid("reroll-recovery"))?;
                units.get_or_insert_with(Vec::new).push(UnitMutation::Set {
                    key: keys.reroll_recovery.clone(), value: std::mem::take(recovery),
                });
            }
            let tools = info.filter(|info| !info.tool_calls.is_empty());
            if let Some(info) = tools {
                let Some(mutation) = self.generation_tool_calls_mutation(&previous, &snapshot, &info.tool_calls)? else {
                    return self.checkpoint_stale(owner, &previous, closing);
                };
                units.get_or_insert_with(Vec::new).push(mutation);
            }
            if empty_choices {
                if let Some(timing) = rows.last_mut().and_then(|row| row.pointer_mut("/generationInfo/stageTiming")).filter(|value| value.is_object()) {
                    let info = info.ok_or_else(|| invalid("output-info"))?;
                    timing["stage3"] = json!(info.stage3);
                    timing["stage4"] = json!(info.stage4_started.map(|start| u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)).unwrap_or(0));
                }
            } else {
                rows.push(message);
            }
            // A Gallery deletion can land during output hooks. The expected revision fences these
            // reads, so a deletion racing this commit also gets checked on the next attempt.
            for key in inlays {
                if self.read_asset_alias("inlay", key, None)?.is_some_and(|entry| {
                    entry.value.object_hash.is_some() && entry.value.inlay_type.as_deref() == Some("image")
                }) { continue; }
                for name in ["inlayeddata", "inlayed", "inlay"] {
                    let marker = format!("{{{{{name}::{key}}}}}");
                    if rows.iter().any(|row| row["data"].as_str().is_some_and(|text| text.contains(&marker)))
                        || variants.iter().any(|text| text.contains(&marker)) {
                        return Err(invalid("missing-inlay"));
                    }
                }
            }
            // Even a no-op needs a fenced request and its durable receipt for recovery.
            let request_id = uuid::Uuid::new_v4().to_string();
            let commit = WorkingSetCommit {
                expected_revision: snapshot.revision, request_id: Some(request_id.clone()), binding_authority: Some(previous.target.binding_authority),
                unit_mutations: units,
                conversations: (!rows.is_empty()).then(|| vec![ConversationMutation::ReplaceRange {
                    character_id: previous.target.character_id.clone(), conversation_id: previous.target.conversation_id.clone(),
                    start, delete_count, messages: rows, conversation: None, configured_index: None,
                }]), ..Default::default()
            };
            let attempt = Attempt { request_id, intent_digest: super::lww::commit_intent_digest(&commit)?,
                kind: AttemptKind::Output { sequence: checkpoint.sequence, output_hash: output_hash.clone(), tool_calls: tools.is_some() },
                expected_revision: snapshot.revision,
                edited_count: None, settles_memory: false, supa_memory_written: false, hypa_v2_written: false, hypa_v3_written: false, records_written: Vec::new() };
            let mut issued = previous.clone();
            issued.staged_choices = staged_choices;
            issued.attempt = Some(attempt.clone());
            self.generation_replace_record(&owner.ticket, &previous, &issued)?;
            #[cfg(test)]
            BEFORE_CHECKPOINT_COMMIT.with(|hook| hook.borrow_mut().take()).map(|hook| hook());
            let (result, resolution) = self.waiting_for_admission(|store| {
                let result = store.commit_holding(&commit, |store| store.generation_barrier(owner, &attempt));
                (result, store.generation_resolve_attempt(&owner.ticket, &issued))
            });
            let resolved = resolution?;
            if resolved.checkpoint == checkpoint.sequence { return Ok(status(&owner.ticket, &resolved)); }
            // A commit that landed after the snapshot decides by the fence: a changed target ends Stale,
            // and an unchanged one takes a new frozen request at the current revision.
            if matches!(result, Err(StoreError::RevisionConflict { .. })) && resolved.phase == Phase::Running {
                match self.generation_snapshot(&resolved.target, false) {
                    Ok((_, fence)) if fence == resolved.fence => {}
                    Ok(_) | Err(StoreError::Validation { .. }) => return self.checkpoint_stale(owner, &resolved, closing),
                    Err(error) => return Err(error),
                }
                if retries < MAX_REVISION_RETRIES {
                    retries += 1;
                    previous = resolved;
                    continue;
                }
            }
            result?;
            return Err(invalid("receipt-missing"));
        }
    }

    fn checkpoint_stale(&mut self, owner: &Owner, previous: &Record, closing: bool) -> StoreResult<Status> {
        if closing { return Err(invalid("stale-target")); }
        self.generation_stale(&owner.ticket, previous)
    }

    // The per-ticket gate stays held across the partial write and the caller's decision.
    fn generation_close_output_held(&mut self, owner: &Owner, previous: Record, output: &ClosingOutput) -> StoreResult<Record> {
        require_owner(&previous, owner)?;
        let open = previous.execution.as_ref().is_some_and(|execution| {
            execution.dispatch_id.is_some() && execution.cancel.is_none() && execution.terminal.is_none()
        });
        if !open || previous.phase != Phase::Running || previous.checkpoint != 0 {
            return Ok(previous);
        }
        let previous = if previous.attempt.is_some() {
            self.generation_resolve_attempt(&owner.ticket, &previous)
                .or_else(|_| self.generation_record(&owner.ticket))?
        } else { previous };
        if previous.phase != Phase::Running || previous.checkpoint != 0 || previous.attempt.is_some() {
            return Ok(previous);
        }
        let checkpoint = Checkpoint { sequence: 1, text: output.text.to_string() };
        // On an unavailable write, retain any issued attempt and still record the requested end.
        let _ = self.generation_write_checkpoint_held(owner, previous, &checkpoint, None, Some(&output.info), true);
        let resolved = self.generation_record(&owner.ticket)?;
        require_owner(&resolved, owner)?;
        Ok(resolved)
    }

    pub(crate) fn generation_finish(&mut self, owner: &Owner, cancelled: bool) -> StoreResult<Status> {
        let gate = segment_gate(&owner.ticket)?;
        #[cfg(test)]
        if matches!(gate.try_lock(), Err(std::sync::TryLockError::WouldBlock)) {
            FINISH_WAITING_FOR_SEGMENT.with(|hook| hook.borrow_mut().take()).map(|hook| hook());
        }
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let previous = self.generation_record(&owner.ticket)?;
        require_owner(&previous, owner)?;
        if previous.preparing.is_some() { return Err(invalid("preparing-owned")); }
        if previous.execution.is_some() { return Err(invalid("execution-owned")); }
        let previous = self.generation_resolve_preparation(&owner.ticket, &previous)?;
        if previous.phase.terminal() { return Ok(status(&owner.ticket, &previous)); }
        if !cancelled && !preparation_ready(&previous) { return Err(invalid("preparation-pending")); }
        let mut next = previous.clone();
        next.phase = match self.generation_snapshot(&previous.target, false) {
            Ok((_, fence)) if fence == previous.fence => if cancelled { Phase::Cancelled } else { Phase::Completed },
            Ok(_) | Err(StoreError::Validation { .. }) => Phase::Stale,
            Err(error) => return Err(error),
        };
        self.generation_replace_record(&owner.ticket, &previous, &next)?;
        Ok(status(&owner.ticket, &next))
    }

    // An owner lost in this process settles by the foreign-recovery rule: an issued request without a decision is Interrupted.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn generation_settle_lost(&mut self, owner: &Owner) -> StoreResult<Status> {
        let gate = segment_gate(&owner.ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let previous = self.generation_record(&owner.ticket)?;
        require_owner(&previous, owner)?;
        if previous.execution.is_none() { return Err(invalid("execution-evidence-lost")); }
        let previous = self.generation_resolve_attempt(&owner.ticket, &previous)?;
        Ok(status(&owner.ticket, &self.generation_finalize_execution(&owner.ticket, &previous, Settlement::Recovery { foreign: true })?))
    }

    // Verify completed effects; terminal records without an attempt may also have skipped effects.
    pub(crate) fn generation_effects_evidence(&self, ticket: &Ticket) -> StoreResult<Option<EffectsEvidence>> {
        let record = self.generation_projection_record(ticket)?;
        if record.attempt.is_some() || record.phase == Phase::Running && matches!(record.tool_write, Some(ToolWrite::Pending)) {
            return Ok(None);
        }
        let read = self.connection.unchecked_transaction()?;
        if super::active_generation(&read)? != record.target.library_identity { return Ok(None); }
        let mut evidence = EffectsEvidence { affected_unit_keys: Vec::new(), receipts: Vec::new() };
        let Some(preparation) = &record.preparation else { return Ok(Some(evidence)); };
        let keys = send_effect_unit_keys(&record.target)?;
        if let Some(receipt) = record.execution.as_ref().and_then(|execution| execution.output_receipt.as_ref()).filter(|value| value.empty_choices()) {
            if !matches!(self.generation_output_receipt(&record, record.checkpoint, &receipt.output_hash)?, ReceiptCheck::Verified(_)) {
                return Ok(None);
            }
            evidence.receipts.push(EffectReceipt { request_id: receipt.request_id.clone(), digest: receipt.intent_digest.clone(), revision: receipt.receipt_revision });
        } else if record.checkpoint != 0 && preparation.reroll_attempt.is_some() {
            // Adoption must refresh the same reroll recovery the wrapper owns.
            evidence.affected_unit_keys.push(keys.reroll_recovery.as_str().to_owned());
        }
        let verified = |request_id: &String, hash: &String, revision: i64| -> StoreResult<bool> {
            if !canonical_uuid(request_id) || !digest(hash) || revision <= record.target.expected_revision {
                return Err(invalid("effect-receipt-integrity"));
            }
            let stored: Option<(String, i64)> = read.query_row(
                "SELECT digest,revision FROM lww_requests WHERE request_id=?1", [request_id], |row| Ok((row.get(0)?, row.get(1)?))).optional()?;
            Ok(stored.is_some_and(|(actual, at)| &actual == hash && at == revision))
        };
        if let Some(receipt) = record.tool_receipt() {
            if !verified(&receipt.request_id, &receipt.digest, receipt.revision)? { return Ok(None); }
            evidence.affected_unit_keys.push(keys.tool_calls.as_str().to_owned());
            if !record.execution.as_ref().and_then(|e| e.output_receipt.as_ref()).is_some_and(|output| output.request_id == receipt.request_id) {
                evidence.receipts.push(receipt.clone());
            }
        }
        for effect in [SendEffect::Interaction, SendEffect::Variables, SendEffect::Memory] {
            let receipt = match preparation.effects.get(effect) {
                EffectState::Settled { receipt } => receipt,
                // Terminalization cannot leave a possibly written effect without its frozen attempt.
                EffectState::Pending if record.phase.terminal() => continue,
                EffectState::Pending => return Ok(None),
            };
            let Some((request_id, digest, revision)) = receipt else { continue };
            if !verified(request_id, digest, *revision)? { return Ok(None); }
            evidence.receipts.push(EffectReceipt { request_id: request_id.clone(), digest: digest.clone(), revision: *revision });
            let mut effect_keys = keys.for_effect(effect);
            if effect == SendEffect::Variables {
                if preparation.edited_count.is_some() { effect_keys.push(&keys.messages); }
                if preparation.supa_memory_written { effect_keys.push(&keys.supa_memory_data); }
                if preparation.hypa_v2_written { effect_keys.push(&keys.hypa_v2_data); }
                if preparation.hypa_v3_written { effect_keys.push(&keys.hypa_v3_data); }
            }
            evidence.affected_unit_keys.extend(effect_keys.iter().map(|key| key.as_str().to_owned()));
            if effect == SendEffect::Variables { evidence.affected_unit_keys.extend(preparation.records_written.iter().cloned()); }
        }
        Ok(Some(evidence))
    }

    // The record unit keys a reserved send may write, which the page's guard holds beside its target.
    pub(crate) fn generation_record_units(&self, ticket: &Ticket) -> StoreResult<Vec<String>> {
        Ok(self.generation_record(ticket)?.preparation.map(|preparation| preparation.record_units).unwrap_or_default())
    }

    // Read-only origin, including terminal records retained for receipt adoption.
    pub(crate) fn generation_target(&self, ticket: &Ticket) -> StoreResult<Target> {
        Ok(self.generation_projection_record(ticket)?.target)
    }

    // Read-only: reserved, running and unresolved records within the journal's own bounds.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn generation_active(&self) -> StoreResult<Vec<ActiveGeneration>> {
        let Some(journal) = read_owned_journal(self.device_store()?.connection(), MAX_PROTECTION_JOURNAL_BYTES)? else { return Ok(Vec::new()) };
        validate_protection_journal(&journal)?;
        Ok(journal.records.iter().filter(|(_, record)| !record.phase.terminal() || record.attempt.is_some()).take(MAX_RESERVED + MAX_ACTIVE)
            .map(|(sequence, record)| ActiveGeneration {
                ticket: Ticket { epoch: journal.epoch.clone(), sequence: (*sequence).into() },
                character_id: record.target.character_id.clone(), conversation_id: record.target.conversation_id.clone(),
                phase: record.phase.clone(), library_identity: record.target.library_identity.clone(),
            }).collect())
    }

    /// Deletes a journal that does not decode, with the stream partials only it could claim. A later
    /// build's journal within the byte cap, and a read that fails in SQLite, stay in place.
    pub(super) fn generation_reset_undecodable_journal(&mut self) -> StoreResult<()> {
        let tx = self.device_store_mut()?.transaction()?;
        let stored: Option<(i64, i64, bool)> = tx.query_row(
            "SELECT rowid,length(CAST(value AS BLOB)),typeof(value)='text' FROM device_settings WHERE key=?1",
            [JOURNAL_KEY], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).optional()?;
        let Some((rowid, length, text)) = stored else { return Ok(()) };
        let (failure, digest) = if usize::try_from(length).map_or(true, |length| length > MAX_PROTECTION_JOURNAL_BYTES) {
            // No read of this build takes a body over the cap, whatever its version, so it is hashed in place.
            use sha2::Digest;
            let mut blob = tx.blob_open(rusqlite::MAIN_DB, "device_settings", "value", rowid, true)?;
            let mut hash = sha2::Sha256::new();
            let mut chunk = vec![0; 64 * 1024];
            loop {
                let read = std::io::Read::read(&mut blob, &mut chunk)?;
                if read == 0 { break; }
                hash.update(&chunk[..read]);
            }
            (invalid("protection-journal-limit"), hex::encode(hash.finalize()))
        } else {
            let body: Vec<u8> = tx.query_row("SELECT CAST(value AS BLOB) FROM device_settings WHERE rowid=?1", [rowid], |row| row.get(0))?;
            // Every reader takes the value as text, so a value stored as another type cannot be read.
            let decoded = if text { std::str::from_utf8(&body).map_err(|_| invalid("journal-format")).and_then(decode_journal) }
                else { Err(invalid("journal-format")) };
            match decoded {
                Ok(_) => return Ok(()),
                Err(error) if error == invalid("journal-newer") => return Ok(()),
                Err(error @ StoreError::Validation { .. }) => (error, risunest_sync_wire::hash(&body)),
                Err(error) => return Err(error),
            }
        };
        tx.execute("DELETE FROM device_settings WHERE key=?1 OR key GLOB ?2", params![JOURNAL_KEY, format!("{STREAM_PARTIAL_PREFIX}*")])?;
        tx.commit()?;
        crate::nlog!("warn", "native generation journal reset: {length} bytes, sha256 {digest}, {failure}");
        Ok(())
    }

    /// Drops the attempt of an earlier process's record that can no longer resolve: same library and binding,
    /// neither an intent nor a receipt for its request, and an Effect attempt or a HistoryIds attempt whose target
    /// changed or no longer reads. Nothing is settled or reissued and no library row changes; a record that has not
    /// ended ends Stale. Only the first renderer open of a process calls this, after the reset. A record that
    /// fails is logged and the next one is still checked.
    pub(super) fn generation_drop_unresolvable_attempts(&mut self) -> StoreResult<()> {
        let Some(journal) = read_journal(self.device_store()?.connection())? else { return Ok(()) };
        let (library_identity, authority) = (self.library_identity()?, self.lww_binding_authority()?);
        let mut dropped = Vec::new();
        for (sequence, record) in journal.records {
            let Some(attempt) = &record.attempt else { continue };
            if record.session.as_deref() == Some(runtime_session_id())
                || record.target.library_identity != library_identity || record.target.binding_authority != authority {
                continue;
            }
            let request = risunest_sync_wire::hash(attempt.request_id.as_bytes());
            let changed = match attempt.kind {
                AttemptKind::Effect { .. } | AttemptKind::ToolCalls => Ok(true),
                AttemptKind::HistoryIds => match self.generation_snapshot(&record.target, false) {
                    Ok((_, fence)) => Ok(fence != record.fence),
                    Err(StoreError::Validation { .. }) => Ok(true),
                    Err(error) => Err(error),
                },
                AttemptKind::Output { .. } => Ok(false),
            };
            match changed.and_then(|changed| if changed { self.generation_drop_unresolvable_attempt(sequence, &record) } else { Ok(false) }) {
                Ok(true) => dropped.push(request),
                Ok(false) => {}
                Err(error) => crate::nlog!("warn", "native generation attempt with request id sha256 {request} was not checked at the first store open: {error}"),
            }
        }
        if !dropped.is_empty() {
            crate::nlog!("warn", "native generation attempts dropped at the first store open: {}, sha256 of their request ids {}",
                dropped.len(), dropped.join(","));
        }
        Ok(())
    }

    // One device transaction per record: its intent, its receipt and the record itself are read again under the lock.
    fn generation_drop_unresolvable_attempt(&mut self, sequence: u64, previous: &Record) -> StoreResult<bool> {
        let Some(attempt) = &previous.attempt else { return Ok(false) };
        let library = &self.connection;
        let tx = self.device_store.as_mut().map_err(|error| super::unavailable_device_store(error))?.transaction()?;
        let Some(mut journal) = read_journal(&tx)? else { return Ok(false) };
        let intent: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM lww_intents WHERE request_id=?1)",
            [&attempt.request_id], |row| row.get(0))?;
        let receipt: bool = library.query_row("SELECT EXISTS(SELECT 1 FROM lww_requests WHERE request_id=?1)",
            [&attempt.request_id], |row| row.get(0))?;
        if intent || receipt || journal.records.get(&sequence) != Some(previous) { return Ok(false); }
        let mut next = previous.clone();
        next.attempt = None;
        if !next.phase.terminal() { next.phase = Phase::Stale; }
        store_record(&tx, &mut journal, sequence, &next)?;
        tx.commit()?;
        Ok(true)
    }

    pub(crate) fn generation_recover(&mut self, ticket: &Ticket) -> StoreResult<Status> {
        let gate = segment_gate(ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let previous = self.generation_record(ticket)?;
        self.generation_recover_held(ticket, &previous)
    }

    fn generation_recover_held(&mut self, ticket: &Ticket, previous: &Record) -> StoreResult<Status> {
        let mut previous = self.generation_resolve_preparation(ticket, previous)?;
        let foreign = previous.session.as_deref() != Some(runtime_session_id());
        if previous.phase == Phase::Running && previous.preparing.is_some() && foreign {
            return Ok(status(ticket, &self.generation_finish_preparing_record(ticket, &previous, true)?));
        }
        if previous.phase == Phase::Running && previous.execution.is_some() {
            if foreign && stream_partial_execution(&previous).is_some() {
                previous = self.generation_recover_stream_partial(ticket, previous)?;
            }
            return Ok(status(ticket, &self.generation_finalize_execution(ticket, &previous, Settlement::Recovery { foreign })?));
        }
        if previous.phase != Phase::Running || !foreign {
            return Ok(status(ticket, &previous));
        }
        let mut next = previous.clone();
        next.phase = Phase::Interrupted;
        self.generation_replace_record(ticket, &previous, &next)?;
        Ok(status(ticket, &next))
    }

    // Replay only the saved semantic snapshot through the normal output commit. A pending attempt
    // was resolved above, and a failed or unacknowledged write remains a recovery obligation.
    fn generation_recover_stream_partial(&mut self, ticket: &Ticket, previous: Record) -> StoreResult<Record> {
        let Some(partial) = read_stream_partial(self.device_store()?.connection(), &stream_partial_key(ticket))? else {
            return Ok(previous);
        };
        let owner = Owner { ticket: ticket.clone(),
            session: previous.session.clone().ok_or_else(|| invalid("stale-owner"))?,
            token: previous.owner.clone().ok_or_else(|| invalid("stale-owner"))?,
        };
        let checkpoint = Checkpoint { sequence: 1, text: partial.text.into_owned() };
        self.generation_write_checkpoint_held(&owner, previous, &checkpoint, None, Some(partial.info.as_ref()), false)?;
        self.generation_record(ticket)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn generation_execution(&self, ticket: &Ticket) -> StoreResult<Option<Execution>> {
        Ok(self.generation_record(ticket)?.execution)
    }

    // Compare-and-replace from ReadyOwned to Issued. Only a call that returns Issued may send a request.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn generation_claim_dispatch(&mut self, owner: &Owner, lifecycle_id: &str) -> StoreResult<DispatchClaim> {
        self.generation_claim_attempt(owner, lifecycle_id, AttemptClaim::First)
    }

    // The failed dispatch is the compare operand. A repeated or unacknowledged claim cannot issue another attempt.
    pub(crate) fn generation_claim_retry(&mut self, owner: &Owner, lifecycle_id: &str, failed_dispatch_id: &str) -> StoreResult<DispatchClaim> {
        self.generation_claim_attempt(owner, lifecycle_id, AttemptClaim::Retry(failed_dispatch_id))
    }

    // A tool round's follow-up request inside the attempt of `dispatch_id`, which is the compare operand: it neither
    // counts as an attempt nor needs the attempt to be without output.
    pub(crate) fn generation_claim_follow_up(&mut self, owner: &Owner, lifecycle_id: &str, dispatch_id: &str) -> StoreResult<DispatchClaim> {
        self.generation_claim_attempt(owner, lifecycle_id, AttemptClaim::FollowUp(dispatch_id))
    }

    fn generation_claim_attempt(&mut self, owner: &Owner, lifecycle_id: &str, claim: AttemptClaim<'_>) -> StoreResult<DispatchClaim> {
        let retry_of = match claim { AttemptClaim::First => None, AttemptClaim::Retry(id) | AttemptClaim::FollowUp(id) => Some(id) };
        let gate = segment_gate(&owner.ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let previous = self.generation_record(&owner.ticket)?;
        require_owner(&previous, owner)?;
        let execution = previous.execution.as_ref().ok_or_else(|| invalid("execution-evidence-lost"))?;
        if execution.lifecycle_id != lifecycle_id { return Err(invalid("stale-lifecycle")); }
        if execution.dispatch_id.as_deref() != retry_of {
            return Err(invalid(if retry_of.is_some() { "stale-dispatch" } else { "dispatch-claimed" }));
        }
        // Test before resolving an output attempt. Even an unacknowledged offer closes the retry path.
        if matches!(claim, AttemptClaim::Retry(_)) && (previous.attempt.is_some() || previous.checkpoint != 0
            || previous.output_hash.is_some() || execution.output_receipt.is_some()) {
            return Err(invalid("retry-output-offered"));
        }
        let previous = self.generation_resolve_attempt(&owner.ticket, &previous)?;
        let execution = previous.execution.as_ref().ok_or_else(|| invalid("execution-evidence-lost"))?;
        if previous.phase != Phase::Running || execution.cancel.is_some() || execution.terminal.is_some() {
            return Ok(DispatchClaim::Refused(status(&owner.ticket, &previous)));
        }
        if !previous.preparation.as_ref().is_some_and(|value| value.ready && matches!(value.normalization, Normalization::Settled { .. })) {
            return Err(invalid("preparation-pending"));
        }
        if [SendEffect::Interaction, SendEffect::Variables, SendEffect::Memory].into_iter().any(|effect| !effect_settled(&previous, effect)) { return Err(invalid("effects-pending")); }
        let continued_message_id = match self.generation_output_view(&previous, continues(&previous)) {
            Ok((current, fence, row)) if fence == previous.fence && reroll_matches(&previous, &current.conversation) => {
                let pinned = previous.preparation.as_ref().and_then(|preparation| preparation.continued_message_id.as_deref());
                let actual = row.as_ref().and_then(|row| row["chatId"].as_str()).filter(|id| !id.is_empty() && id.len() <= 512);
                let index = output_index(&previous);
                if pinned.is_some_and(|id| actual != Some(id) || retry_of.is_none() && index != previous.initial_count - 1)
                    || (continues(&previous) && !current.conversation["rerollRecovery"].is_null()
                        && !row.as_ref().is_some_and(|row| send_mode::tracked_reroll_predecessor(&current.conversation["rerollRecovery"], row, index))) {
                    return Ok(DispatchClaim::Refused(self.generation_stale(&owner.ticket, &previous)?));
                }
                actual.map(str::to_owned)
            }
            Ok(_) | Err(StoreError::Validation { .. }) => return Ok(DispatchClaim::Refused(self.generation_stale(&owner.ticket, &previous)?)),
            Err(error) => return Err(error),
        };
        let dispatch_id = uuid::Uuid::new_v4().to_string();
        let mut next = previous.clone();
        if let Some(preparation) = next.preparation.as_mut() { preparation.continued_message_id = continued_message_id; }
        if let Some(execution) = next.execution.as_mut() {
            // A journal written before attempt counts were recorded already issued its first dispatch.
            execution.dispatch_attempts = match claim {
                AttemptClaim::Retry(_) => execution.dispatch_attempts.max(1).checked_add(1).ok_or_else(|| invalid("dispatch-attempts"))?,
                AttemptClaim::FollowUp(_) => execution.dispatch_attempts.max(1),
                AttemptClaim::First => 1,
            };
            execution.dispatch_id = Some(dispatch_id.clone());
        }
        self.generation_replace_record(&owner.ticket, &previous, &next)?;
        Ok(DispatchClaim::Issued { dispatch_id, status: status(&owner.ticket, &next) })
    }

    // Accepted only for the exact offered sequence and hash with its retained receipt; uncommitted only once nothing is pending.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn generation_resolve_output(&mut self, owner: &Owner, sequence: u64, output_hash: &str) -> StoreResult<OutputResolution> {
        let gate = segment_gate(&owner.ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        self.generation_resolve_output_held(owner, sequence, output_hash)
    }

    pub(crate) fn generation_offer_stream_output(&mut self, owner: &Owner, checkpoint: &Checkpoint, output_hash: &str,
        effects: &PreparedVariablePlan, info: &OutputInfo) -> StoreResult<Option<OutputResolution>> {
        if checkpoint.sequence != 1 { return Err(invalid("checkpoint-sequence")); }
        let gate = segment_gate(&owner.ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let previous = self.generation_record(&owner.ticket)?;
        require_owner(&previous, owner)?;
        let previous = match self.generation_resolve_attempt(&owner.ticket, &previous) {
            Ok(record) => record,
            Err(StoreError::CommitBusy) => return Ok(Some(OutputResolution::Unresolved)),
            Err(error) => return Err(error),
        };
        // The live owner offers its terminal frame once. An earlier checkpoint can be a closing
        // preview whose decision write did not land, even when its text matches the terminal frame.
        if previous.checkpoint != 0 || previous.execution.as_ref().is_some_and(|execution| execution.cancel.is_some() || execution.terminal.is_some()) {
            return Ok(None);
        }
        let _ = self.generation_write_checkpoint_held(owner, previous, checkpoint, Some(effects), Some(info), false);
        self.generation_resolve_output_held(owner, checkpoint.sequence, output_hash).map(Some)
    }

    pub(crate) fn generation_resolve_stream_output(&mut self, owner: &Owner, sequence: u64, output_hash: &str)
        -> StoreResult<Option<OutputResolution>> {
        let gate = segment_gate(&owner.ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let previous = self.generation_record(&owner.ticket)?;
        require_owner(&previous, owner)?;
        // A lost acknowledgement may race the closing write, including a closing row with the same hash.
        if previous.execution.as_ref().is_some_and(|execution| execution.cancel.is_some()) {
            return Ok(None);
        }
        self.generation_resolve_output_held(owner, sequence, output_hash).map(Some)
    }

    fn generation_resolve_output_held(&mut self, owner: &Owner, sequence: u64, output_hash: &str) -> StoreResult<OutputResolution> {
        let previous = self.generation_record(&owner.ticket)?;
        require_owner(&previous, owner)?;
        let execution = previous.execution.as_ref().ok_or_else(|| invalid("execution-evidence-lost"))?;
        if execution.dispatch_id.is_none() { return Err(invalid("dispatch-required")); }
        let record = match self.generation_resolve_attempt(&owner.ticket, &previous) {
            Ok(record) => record,
            Err(StoreError::CommitBusy) => return Ok(OutputResolution::Unresolved),
            Err(error) => return Err(error),
        };
        if record.attempt.is_some() { return Ok(OutputResolution::Unresolved); }
        if record.checkpoint < sequence { return Ok(OutputResolution::Uncommitted); }
        if record.checkpoint > sequence { return Err(invalid("checkpoint-sequence")); }
        if record.output_hash.as_deref() != Some(output_hash) { return Err(invalid("checkpoint-integrity")); }
        if self.library_identity()? != record.target.library_identity || self.lww_binding_authority()? != record.target.binding_authority {
            return Err(invalid("stale-target"));
        }
        match self.generation_output_receipt(&record, sequence, output_hash)? {
            ReceiptCheck::Verified(receipt) => Ok(OutputResolution::Committed(receipt)),
            ReceiptCheck::Missing => Err(invalid("output-evidence-unavailable")),
            ReceiptCheck::Mismatch => Err(invalid("receipt-integrity")),
        }
    }

    // Only a write carrying tools depends on this fence. A later change conflicts with the commit's revision.
    fn generation_tool_calls_mutation(&self, record: &Record, snapshot: &StoredHistory, records: &[(String, Value)]) -> StoreResult<Option<UnitMutation>> {
        let preparation = record.preparation.as_ref().ok_or_else(|| invalid("preparation-required"))?;
        if tool_calls_fence(&self.connection, &record.target)? != preparation.tool_calls_fence { return Ok(None); }
        Ok(Some(UnitMutation::Set { key: send_effect_unit_keys(&record.target)?.tool_calls,
            value: with_tool_calls(&snapshot.conversation["toolCalls"], records) }))
    }

    // The terminal decision is pinned. Reserve the records and their attempt together, so a restart
    // can settle the exact write without issuing another tool call or manufacturing an output receipt.
    fn generation_commit_tool_calls(&mut self, owner: &Owner, mut previous: Record, records: &[(String, Value)]) -> StoreResult<Record> {
        let mut retries = 0;
        loop {
            let snapshot = match self.generation_snapshot(&previous.target, false) {
                Ok((snapshot, fence)) if fence == previous.fence && reroll_matches(&previous, &snapshot.conversation) => snapshot,
                Ok(_) | Err(StoreError::Validation { .. }) => return self.generation_stale_record(&owner.ticket, &previous),
                Err(error) => return Err(error),
            };
            let Some(mutation) = self.generation_tool_calls_mutation(&previous, &snapshot, records)? else {
                return self.generation_stale_record(&owner.ticket, &previous);
            };
            let request_id = uuid::Uuid::new_v4().to_string();
            let commit = WorkingSetCommit { expected_revision: snapshot.revision, request_id: Some(request_id.clone()),
                binding_authority: Some(previous.target.binding_authority), unit_mutations: Some(vec![mutation]), ..Default::default() };
            let attempt = Attempt { request_id, intent_digest: super::lww::commit_intent_digest(&commit)?,
                kind: AttemptKind::ToolCalls, expected_revision: snapshot.revision, edited_count: None, settles_memory: false,
                supa_memory_written: false, hypa_v2_written: false, hypa_v3_written: false, records_written: Vec::new() };
            let mut issued = previous.clone();
            issued.attempt = Some(attempt.clone());
            let journal = |tx: &Connection| replace_record_in(tx, &owner.ticket, &previous, &issued, None);
            let (result, resolution) = self.waiting_for_admission(|store| {
                let result = store.commit_holding_inner(&commit, None, Some(&journal), |store| store.generation_barrier(owner, &attempt));
                (result, store.generation_resolve_attempt(&owner.ticket, &issued))
            });
            let resolved = resolution?;
            if resolved.phase != Phase::Running || resolved.tool_receipt().is_some() { return Ok(resolved); }
            match result {
                Err(StoreError::RevisionConflict { .. }) if retries < MAX_REVISION_RETRIES => { retries += 1; previous = resolved; }
                Err(error) => return Err(error),
                Ok(_) => return Err(invalid("receipt-missing")),
            }
        }
    }

    // The first persisted decision is final. It is durable before attempt resolution so recovery can finish it.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn generation_settle_owned(&mut self, owner: &Owner, decision: TerminalDecision) -> StoreResult<Status> {
        self.generation_settle_owned_with_tools(owner, decision, &[])
    }

    pub(crate) fn generation_settle_owned_with_tools(&mut self, owner: &Owner, decision: TerminalDecision,
        records: &[(String, Value)]) -> StoreResult<Status> {
        self.generation_settle_owned_with_output(owner, decision, false, None, records)
    }

    pub(crate) fn generation_settle_stream_owned(&mut self, owner: &Owner, decision: TerminalDecision,
        closing: Option<&ClosingOutput>) -> StoreResult<Status> {
        self.generation_settle_owned_with_output(owner, decision, true, closing, &[])
    }

    fn generation_settle_owned_with_output(&mut self, owner: &Owner, decision: TerminalDecision,
        streaming: bool, closing: Option<&ClosingOutput>, records: &[(String, Value)]) -> StoreResult<Status> {
        if !valid_decision(&decision) { return Err(invalid("invalid-decision")); }
        let gate = segment_gate(&owner.ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let mut previous = self.generation_record(&owner.ticket)?;
        require_owner(&previous, owner)?;
        let execution = previous.execution.as_ref().ok_or_else(|| invalid("execution-evidence-lost"))?;
        if previous.phase.terminal() { return Ok(status(&owner.ticket, &previous)); }
        if !records.is_empty() && execution.dispatch_id.is_none() { return Err(invalid("dispatch-required")); }
        if execution.terminal.is_none() {
            let decision = match (decision, execution.cancel) {
                (_, Some(reason)) if streaming => TerminalDecision::Cancelled { reason },
                (TerminalDecision::Normal { .. }, Some(reason)) => TerminalDecision::Cancelled { reason },
                (decision, _) => decision,
            };
            if let TerminalDecision::Normal { sequence, output_hash, .. } = &decision {
                if execution.dispatch_id.is_none() { return Err(invalid("dispatch-required")); }
                if !may_complete(&previous, *sequence) { return Err(invalid("output-evidence-unavailable")); }
                // With no offer left to resolve, an unproven normal decision could never settle, so it is refused unwritten.
                if previous.attempt.is_none() && (previous.checkpoint != *sequence || previous.output_hash.as_deref() != Some(output_hash.as_str())
                    || execution.output_receipt.is_none()) {
                    return Err(invalid("output-evidence-unavailable"));
                }
            }
            if let Some(output) = closing.filter(|_| !matches!(decision, TerminalDecision::Normal { .. })) {
                previous = self.generation_close_output_held(owner, previous, output)?;
                if previous.phase.terminal() { return Ok(status(&owner.ticket, &previous)); }
            }
            let mut next = previous.clone();
            if let Some(execution) = next.execution.as_mut() {
                if let TerminalDecision::Cancelled { reason } = &decision {
                    if streaming { execution.cancel.get_or_insert(*reason); }
                }
                execution.terminal = Some(decision);
            }
            if !records.is_empty() && rowless_tools(&next) { next.tool_write = Some(ToolWrite::Pending); }
            self.generation_replace_record(&owner.ticket, &previous, &next)?;
            previous = next;
        }
        let mut previous = self.generation_resolve_attempt(&owner.ticket, &previous)?;
        if !records.is_empty() && previous.phase == Phase::Running && matches!(previous.tool_write, Some(ToolWrite::Pending)) {
            previous = self.generation_commit_tool_calls(owner, previous, records)?;
        }
        Ok(status(&owner.ticket, &self.generation_finalize_execution(&owner.ticket, &previous, Settlement::Owner)?))
    }

    fn generation_output_receipt(&self, record: &Record, sequence: u64, output_hash: &str) -> StoreResult<ReceiptCheck> {
        let Some(receipt) = record.execution.as_ref().and_then(|execution| execution.output_receipt.as_ref()) else { return Ok(ReceiptCheck::Missing) };
        if record.attempt.is_some() || sequence == 0 || record.checkpoint != sequence || record.output_hash.as_deref() != Some(output_hash)
            || receipt.output_hash != output_hash || receipt.source_sequence == 0 || receipt.source_sequence > sequence {
            return Ok(ReceiptCheck::Missing);
        }
        let actual: Option<(String, i64)> = self.connection.query_row("SELECT digest,revision FROM lww_requests WHERE request_id=?1",
            [&receipt.request_id], |row| Ok((row.get(0)?, row.get(1)?))).optional()?;
        Ok(if actual == Some((receipt.intent_digest.clone(), receipt.receipt_revision)) { ReceiptCheck::Verified(receipt.clone()) } else { ReceiptCheck::Mismatch })
    }

    // Completed needs the decision, the dispatch and the exact verified terminal output receipt to agree.
    fn generation_finalize_execution(&mut self, ticket: &Ticket, previous: &Record, settlement: Settlement) -> StoreResult<Record> {
        let execution = previous.execution.as_ref().ok_or_else(|| invalid("execution-evidence-lost"))?;
        if previous.phase != Phase::Running { return Ok(previous.clone()); }
        let foreign = matches!(settlement, Settlement::Recovery { foreign: true });
        // A proof read must not settle a rejected write before the live owner retries its retained records.
        if !foreign && matches!(previous.tool_write, Some(ToolWrite::Pending)) {
            return if matches!(settlement, Settlement::Owner) { Err(StoreError::CommitBusy) } else { Ok(previous.clone()) };
        }
        let phase = match &execution.terminal {
            Some(TerminalDecision::Normal { .. }) if execution.cancel.is_some() => Phase::Cancelled,
            Some(TerminalDecision::Normal { sequence, output_hash, .. }) => {
                // A receipt is never reconciled against another library or binding.
                if self.lww_binding_authority()? != previous.target.binding_authority || self.library_identity()? != previous.target.library_identity {
                    Phase::Stale
                } else if execution.dispatch_id.is_some() && may_complete(previous, *sequence)
                    && matches!(self.generation_output_receipt(previous, *sequence, output_hash)?, ReceiptCheck::Verified(_)) {
                    Phase::Completed
                } else {
                    match settlement {
                        Settlement::Owner => return Err(invalid("output-evidence-unavailable")),
                        Settlement::Recovery { foreign: true } => Phase::Interrupted,
                        Settlement::Recovery { foreign: false } => return Ok(previous.clone()),
                    }
                }
            }
            Some(TerminalDecision::Cancelled { .. }) => Phase::Cancelled,
            Some(TerminalDecision::Failed { .. }) => Phase::Failed,
            None if matches!(settlement, Settlement::Owner) => return Err(invalid("terminal-required")),
            None if execution.dispatch_id.is_none() && execution.cancel.is_some() => Phase::Cancelled,
            None if foreign => Phase::Interrupted,
            None => return Ok(previous.clone()),
        };
        let phase = if phase == Phase::Interrupted { phase } else {
            match self.generation_snapshot(&previous.target, false) {
                Ok((_, fence)) if fence == previous.fence => phase,
                Ok(_) | Err(StoreError::Validation { .. }) => Phase::Stale,
                Err(error) => return Err(error),
            }
        };
        let mut next = previous.clone();
        next.phase = phase;
        if matches!(next.tool_write, Some(ToolWrite::Pending)) { next.tool_write = None; }
        self.generation_replace_record(ticket, previous, &next)?;
        Ok(next)
    }

    pub(crate) fn generation_reconcile_orphans(&mut self) -> StoreResult<Vec<Status>> {
        let Some(journal) = read_journal(self.device_store()?.connection())? else { return Ok(Vec::new()) };
        let orphans: Vec<_> = journal.records.into_iter().filter(|(_, record)| {
            record.phase == Phase::Running && record.session.as_deref() != Some(runtime_session_id())
        }).map(|(sequence, record)| (Ticket { epoch: journal.epoch.clone(), sequence: sequence.into() }, record)).collect();
        let mut recovered = Vec::new();
        let mut failure = None;
        for (ticket, record) in orphans {
            match self.generation_recover(&ticket) {
                Ok(status) => recovered.push(status),
                // A record whose attempt cannot resolve stays as it is, protected, and holds back no other run.
                Err(StoreError::Validation { message }) if message == "native-generation:expired-ticket"
                    || message == "native-generation:receipt-missing" => {},
                // So does a HistoryIds attempt whose target no longer reads.
                Err(StoreError::Validation { .. }) if matches!(record.attempt.as_ref().map(|attempt| &attempt.kind), Some(AttemptKind::HistoryIds))
                    && matches!(self.generation_snapshot(&record.target, false), Err(StoreError::Validation { .. })) => {},
                Err(error) => if failure.is_none() { failure = Some(error); },
            }
        }
        if let Some(error) = failure { return Err(error); }
        Ok(recovered)
    }
}

#[cfg(test)]
#[path = "../native_generation/store_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "../native_generation/prepare_tests.rs"]
pub(crate) mod preparation_tests;
