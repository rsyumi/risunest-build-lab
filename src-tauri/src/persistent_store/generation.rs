use super::{lww::UnitMutation, named_fields::FieldRecord, ConversationMutation, ConversationWindowQuery, PersistentStore, StoreError, StoreResult,
    WorkingSetCommit};
use crate::asset_repository::{job_pins::{CasJobKind, CasJobOwner, CasObjectRole, CasReleaseOutcome, DurableCasJob}, PayloadCas};
use crate::native_generation::operation::{first_prompt_row, history_id_vacant, runtime_session_id, ActiveGeneration, Checkpoint, FollowUp, Owner, Phase, Start, Status, StoredHistory, StoredWindow, Target, Ticket};
use crate::native_generation::operation::{GenerationLease, ProjectionIdentity, OriginalIdState, OriginalRowWitness,
    NormalizationWitness, NormalizationReceipt, NormalizationEvidence, NormalizationResolution,
    ProjectionUnavailable, NormalizedResidentRow, NormalizationProjection, NormalizationMapping, NormalizationProjectionResult};
use crate::native_generation::inputs::{LocalEmbedding, OllamaIntent, PreparationError, PreparationSnapshot, PreparedHypaV3Window, SendMode};
use crate::native_generation::preparation_effects::{selected_persona_id, settled, PreparedRecord, PreparedVariablePlan, RecordUnit};
use follow::{reroll_read, Joined, RerollRows, StreamPlace};
use merge::MessageEdits;
use reply_edits::ReplyPlace;
use crate::native_generation::{cbs::HostCapture, prepare::{admit_ollama, next_statics}, send_mode::{self, RerollUse}, service::{GenerationError, ReservedInference}};
use risunest_ir::chat::MessageRole;
use risunest_sync_wire::unit::UnitKey;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, value::RawValue, Value};
use std::{borrow::Cow, collections::{BTreeMap, BTreeSet}, sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex, OnceLock, Weak}, time::{Duration, SystemTime, UNIX_EPOCH}};
use super::{active_generation, lww, query, root_store, CONVERSATION_RANGE_MAX_LIMIT};

mod follow;
mod merge;
mod history;
pub(crate) mod history_facts;
mod lua_history;
mod output;

pub(crate) use history::*;
pub(crate) use lua_history::LuaHistorySource;
#[cfg(test)]
pub(crate) use lua_history::{RowReads, ROW_READS};

mod partial_rows;
pub(super) use partial_rows::complete_rows;
pub(crate) use partial_rows::{is_partial, move_partial_row, remove_field};
#[cfg(test)]
pub(crate) use partial_rows::test_rows;
mod request_patch;
mod reply_edits;
mod reroll;
mod unresolved;
mod waits;

pub(crate) use waits::{KeptWrites, MessagesRead, Waited, WaitedMessages};

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct GenerationRequestPatch {
    pub(crate) request_id: String,
    pub(crate) expected_revision: i64,
    pub(crate) character_id: String,
    pub(crate) conversation_id: String,
    pub(crate) unit_mutations: Vec<UnitMutation>,
    pub(crate) conversations: Vec<ConversationMutation>,
}

#[derive(Debug, Default)]
struct ScriptDelta {
    changes: Vec<(String, Option<Value>)>,
    patched_rows: Vec<usize>,
}

#[derive(Debug, Default)]
pub(crate) struct GenerationScriptVariables {
    pub(crate) changes: BTreeMap<String, Option<Value>>,
    pub(crate) patched_rows: BTreeSet<usize>,
    // Retain the validated delta until this call receives a receipt for the exact request.
    issued: Option<(String, BTreeSet<ListenerUnit>, ScriptDelta)>,
    acknowledged: BTreeMap<ListenerUnit, String>,
}

// The stored envelope carries the version; a body of any other version or shape is refused, never rewritten.
pub(super) const JOURNAL_KEY: &str = "native-generation-journal-v1";
const STREAM_PARTIAL_PREFIX: &str = "native-generation-stream-partial-v1:";
const JOURNAL_VERSION: u64 = 1;
const MAX_DESCRIPTOR_BYTES: usize = 64;
const MAX_RESERVED: usize = 64;
const MAX_ACTIVE: usize = 16;
const MAX_TERMINAL: usize = 64;

const MAX_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
// The Ollama label starts with a fixed prefix, then a setting already bounded by preparation.
const MAX_STREAM_MODEL_UNITS: usize = crate::native_generation::prepare::PREPARATION_LIMITS.max_text_units
    + crate::native_generation::owner::OLLAMA_MODEL_LABEL_PREFIX.len();
// The tool loop uses the request budget for graph text.
const MAX_STREAM_GRAPH_UNITS: usize = crate::native_generation::owner::MAX_REQUEST_BYTES;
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
    static BEFORE_LUA_HISTORY: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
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

pub(crate) fn invalid(code: &str) -> StoreError {
    StoreError::Validation { message: format!("native-generation:{code}") }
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
    // The last message those edits leave to a Continue or a reroll.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    edited_tail: Option<String>,
    // The messages those edits put after the one a reroll starts from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reroll_rows: Option<RerollRows>,
    // Where the reply goes once the edits are stored among another writer's messages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    joined: Option<Joined>,
    // The text a listener's edit gives the continued message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    continued_hash: Option<String>,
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
    // Record unit keys this Variables, listener or output attempt writes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    records_written: Vec<String>,
    // This Output attempt also stores message edits that move the reply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reply_place: Option<ReplyPlace>,
    // The entries of the memory graph in the reply's plan, when this attempt writes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    graph_entries: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
enum AttemptKind {
    Output { sequence: u64, output_hash: String, #[serde(default, skip_serializing_if = "std::ops::Not::not")] tool_calls: bool },
    Listener { units: BTreeSet<ListenerUnit> },
    RequestPatch {
        units: BTreeSet<ListenerUnit>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_digest: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        graph_changed: bool,
    },
    ToolCalls,
    HistoryIds,
    Effect { effect: SendEffect },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
enum ListenerUnit { Variables, Messages, Reroll, ToolCalls }

// A conflict reading the fence after a write cannot authorize the page to replan it.
fn request_patch_resolution_error(error: StoreError) -> StoreError {
    match error {
        StoreError::RevisionConflict { .. } => StoreError::CommitBusy,
        error => error,
    }
}

#[derive(Debug)]
pub(crate) enum ListenerCommit { Closed, Applied(Option<OutputReceipt>) }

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
    note_preset: UnitKey,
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
            SendEffect::Variables => vec![&self.variables, &self.note, &self.note_preset, &self.memory],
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
        note_preset: key(&["conversation", &target.character_id, &target.conversation_id, "authorNotePreset"])?,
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

pub(super) fn record_unit_key(unit: &RecordUnit, character_id: &str, conversation_id: &str) -> StoreResult<UnitKey> {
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

fn record_subset(keys: &[String], reserved: &[String]) -> bool {
    keys.len() <= MAX_RECORD_UNITS && keys.len() <= reserved.len()
        && keys.iter().enumerate().all(|(index, key)| reserved.contains(key) && !keys[..index].contains(key))
}

fn tool_calls_mutation(keys: &SendEffectKeys, snapshot: &StoredHistory, records: &[(String, Value)]) -> UnitMutation {
    UnitMutation::Set { key: keys.tool_calls.clone(), value: with_tool_calls(&snapshot.conversation["toolCalls"], records) }
}

/// `chat.toolCalls ??= {}` and `chat.toolCalls[key] = record` for each record in order. A stored value that is not an
/// object is replaced by a fresh one.
fn with_tool_calls(stored: &Value, records: &[(String, Value)]) -> Value {
    let mut calls = match stored { Value::Object(calls) => calls.clone(), _ => serde_json::Map::new() };
    for (key, record) in records { calls.insert(key.clone(), record.clone()); }
    Value::Object(calls)
}

// `Edits` also replaces a range of the history's rows.
enum EffectPlan { Settled, Mutations(Vec<UnitMutation>), Edits { units: Vec<UnitMutation>, messages: MessageEdits }, Stale }

type RowlessWrite = (AttemptKind, Vec<UnitMutation>, Option<Vec<ConversationMutation>>);

fn effect_error(error: GenerationError) -> StoreError {
    match error { GenerationError::Store(error) => error, GenerationError::Preparation(_) => invalid("send-effects") }
}

// The chat variables, author note, summaries, record writes and message edits share a write that compares the values the
// stage read. A note or record another writer changed after that read keeps the live value, a lorebook and the memory graph take
// the new entries, a variable keeps the value written last, and the other writes still land. The effect's fence holds the messages
// unchanged until the write, `count` of them without a stored reply. `root` is the current root, which a persona write reads.
fn variable_mutation(db: &Connection, history: &StoredHistory, root: Option<&Value>, plan: &PreparedVariablePlan, keys: &SendEffectKeys,
    record: &Record, count: i64) -> StoreResult<EffectPlan> {
    if plan.is_empty() { return Ok(EffectPlan::Settled); }
    let written: BTreeSet<_> = plan.assignments.iter().map(|(name, _)| format!("${name}")).collect();
    if written.len() != plan.original.len() || written.iter().any(|key| !plan.original.contains_key(key)) { return Err(invalid("variable-plan")); }
    let note = history.conversation.get("note");
    let mut mutations = Vec::new();
    if !plan.assignments.is_empty() {
        let stored = history.conversation.get("scriptstate");
        let malformed = stored.filter(|state| !state.is_null() && !state.is_object());
        let stored_map = stored.and_then(Value::as_object);
        if stored_map.is_some() || malformed == plan.malformed_scriptstate.as_ref() {
            let before = stored_map.cloned().unwrap_or_default();
            let mut current = before.clone();
            let assigned: BTreeMap<_, _> = plan.assignments.iter().map(|(name, value)| (name, value)).collect();
            let mut changed_at = None;
            let mut kept = BTreeSet::new();
            let mut graph = None;
            for (name, value) in assigned {
                let key = format!("${name}");
                let original = plan.original.get(&key).and_then(Option::as_ref);
                if before.get(&key) == original { continue; }
                if key == "$graphmem_graph" && !plan.removed.contains(name) {
                    graph = merge::merged_graph(original, value, before.get(&key));
                    if graph.is_some() { continue; }
                }
                // Another writer changed it. Only a value the send set later replaces that one.
                let set = (!plan.removed.contains(name)).then_some(value) != original;
                if set && match plan.written_at.get(name) {
                    None => true,
                    Some(at) => match changed_at {
                        Some(changed) => *at >= changed,
                        None => *at >= *changed_at.insert(unit_written_at(db, &keys.variables)?),
                    },
                } { continue; }
                kept.insert(name);
            }
            for (name, value) in &plan.assignments {
                if !kept.contains(name) { current.insert(format!("${name}"), value.clone()); }
            }
            if let Some(graph) = graph { current.insert("$graphmem_graph".into(), graph); }
            // A variable whose last write is `undefined` is left out, as TS's next save leaves it out; the others keep their order.
            for name in &plan.removed {
                if !kept.contains(name) { current.shift_remove(&format!("${name}")); }
            }
            if malformed.is_some() || current != before {
                mutations.push(UnitMutation::Set { key: keys.variables.clone(), value: Value::Object(current) });
            }
        }
    }
    if let Some(planned) = plan.note.as_ref().filter(|planned| note == planned.original.as_ref()) {
        if note != Some(&planned.value) { mutations.push(UnitMutation::Set { key: keys.note.clone(), value: planned.value.clone() }); }
        // A script's note is the chat's own, so the chat no longer reads a preset.
        if history.conversation.get("authorNotePreset").is_some() { mutations.push(UnitMutation::Delete { key: keys.note_preset.clone() }); }
    }
    for (field, key, planned) in [
        ("lastMemory", &keys.memory, &plan.last_memory),
        ("supaMemoryData", &keys.supa_memory_data, &plan.supa_memory_data),
        ("hypaV2Data", &keys.hypa_v2_data, &plan.hypa_v2_data),
        ("hypaV3Data", &keys.hypa_v3_data, &plan.hypa_v3_data),
    ] {
        let Some(planned) = planned else { continue };
        let current = history.conversation.get(field);
        if current == planned.original.as_ref() {
            if let Some(mutation) = memory_mutation(key, current, planned.value.as_ref()) { mutations.push(mutation); }
        } else if let Some(value) = merge::merged_memory(field, planned, current) {
            mutations.push(UnitMutation::Set { key: key.clone(), value });
        }
    }
    for write in &plan.records {
        let current = match &write.unit {
            RecordUnit::Character(field) => history.character.get(*field),
            RecordUnit::LocalLore => history.conversation.get("localLore"),
            RecordUnit::Persona(id) => {
                let root = root.ok_or_else(|| invalid("variable-plan"))?;
                if selected_persona_id(root, &history.conversation) != Some(id.as_str()) { continue; }
                let persona = root["personas"].as_array().and_then(|personas| personas.iter().find(|persona| persona["id"] == id.as_str()));
                // A removed persona keeps nothing.
                let Some(persona) = persona.and_then(Value::as_object) else { continue };
                persona.get("personaPrompt")
            }
        };
        let merged;
        let write = if current == write.original.as_ref() { write } else {
            let Some(record) = settled(write, current.cloned()) else { continue };
            merged = record;
            &merged
        };
        if let Some(mutation) = record_mutation(write, &record.target.character_id, &record.target.conversation_id)? { mutations.push(mutation); }
    }
    if let Some(edits) = &plan.messages {
        let Some(messages) = merge::message_edits(db, record, edits, count)? else { return Ok(EffectPlan::Stale) };
        // Every edited message is gone.
        if !messages.ranges.is_empty() { return Ok(EffectPlan::Edits { units: mutations, messages }); }
    }
    Ok(if mutations.is_empty() { EffectPlan::Settled } else { EffectPlan::Mutations(mutations) })
}

// The stored fields a guarded write compares, by record. The target's fence and reroll record are read with any of them.
#[derive(Default)]
struct GuardedFields { root: Vec<&'static str>, character: Vec<&'static str>, conversation: Vec<&'static str> }

impl GuardedFields {
    // What `variable_mutation` reads for this plan.
    fn of(plan: &PreparedVariablePlan) -> Self {
        let mut fields = Self::default();
        for (name, written) in [("scriptstate", !plan.assignments.is_empty()), ("note", plan.note.is_some()),
            ("authorNotePreset", plan.note.is_some()), ("lastMemory", plan.last_memory.is_some()), ("supaMemoryData", plan.supa_memory_data.is_some()),
            ("hypaV2Data", plan.hypa_v2_data.is_some()), ("hypaV3Data", plan.hypa_v3_data.is_some())] {
            if written { fields.conversation.push(name); }
        }
        for record in &plan.records {
            match &record.unit {
                RecordUnit::Character(field) => fields.character.push(field),
                RecordUnit::LocalLore => fields.conversation.push("localLore"),
                RecordUnit::Persona(_) => fields.root.extend(["selectedPersona", "personas"]),
            }
        }
        fields
    }

    fn with_tool_calls(mut self, records: &[(String, Value)]) -> Self {
        if !records.is_empty() { self.conversation.push("toolCalls"); }
        self
    }
}

fn response_fields(record: &Record, plan: &PreparedVariablePlan) -> StoreResult<GuardedFields> {
    if plan.last_memory.is_some() || plan.supa_memory_data.is_some() || plan.hypa_v2_data.is_some() || plan.hypa_v3_data.is_some() {
        return Err(invalid("variable-plan"));
    }
    for write in &plan.records {
        let key = record_unit_key(&write.unit, &record.target.character_id, &record.target.conversation_id)?;
        if !record.preparation.as_ref().is_some_and(|value| value.output_record_units.iter().any(|unit| unit == key.as_str())) {
            return Err(invalid("record-unit"));
        }
    }
    Ok(GuardedFields::of(plan))
}

// When the unit was last written.
fn unit_written_at(db: &Connection, key: &UnitKey) -> StoreResult<u64> {
    let stamp: Option<String> = db.query_row("SELECT stamp FROM lww_units WHERE key=?1", [key.as_str()], |row| row.get(0)).optional()?;
    stamp.map_or(Ok(0), |stamp| super::lww::stamp_time(&stamp))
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
    fn allows_listener(&self, staged_choices: bool) -> bool {
        !self.streaming || !staged_choices && (self.mode.is_ordinary() || self.continued_message_id.is_some())
    }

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
    // Only a native reroll amendment makes the caller's patch differ from the committed intent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    request_digest: Option<String>,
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
    // The first listener or output write stores these ordered records in the chat's `toolCalls`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) tool_calls: Vec<(String, serde_json::Value)>,
    // Why each result ended, in the order of the results.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) finish: Vec<Option<String>>,
    // `generationInfo.tokenBreakdown`: the input tokens of each part of the prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) token_breakdown: Option<serde_json::Value>,
    // The stream ended without a value, so a message it continues keeps its own information.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) empty: bool,
}

#[derive(Clone)]
pub(crate) struct ClosingOutput {
    pub(crate) text: Arc<str>,
    pub(crate) info: OutputInfo,
    pub(crate) prepared_inlays: Option<Arc<[String]>>,
}

impl OutputInfo {
    // `generationInfo` as the TS route has it. A reply that is still written has no timing.
    pub(crate) fn generation_info(&self, message_id: &str, timing: Option<Value>) -> Value {
        let mut fields = json!({ "model": self.model, "generationId": message_id,
            "inputTokens": self.input_tokens, "outputTokens": self.output_tokens, "maxContext": self.max_context });
        if let Some(timing) = timing { fields["stageTiming"] = timing; }
        if let Some(tokens) = &self.token_breakdown { fields["tokenBreakdown"] = tokens.clone(); }
        fields
    }
}

fn write_output_info(message: &mut Value, record: &Record, info: &OutputInfo) {
    let stage1 = record.preparation.as_ref().and_then(|value| Some(value.ready_at?.saturating_sub(value.normalized_at?))).unwrap_or(0);
    message["generationInfo"] = info.generation_info(&record.message_id, Some(json!({ "stage1": stage1, "stage2": 0, "stage3": info.stage3,
        "stage4": info.stage4_started.map(|start| u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)).unwrap_or(0) })));
    message["promptInfo"] = info.prompt_info.clone().unwrap_or_else(|| json!({}));
}

// `index` is the place of the result among those of the reply.
fn write_finish_reason(message: &mut Value, info: &OutputInfo, index: usize) {
    let Some(reason) = info.finish.get(index).and_then(Option::as_deref).filter(|reason| !reason.is_empty()) else { return };
    let Some(fields) = message.get_mut("generationInfo").and_then(Value::as_object_mut) else { return };
    fields.insert("stopReason".into(), json!(reason));
    fields.insert("truncated".into(), json!(matches!(reason, "length" | "max_output_tokens" | "max_tokens" | "MAX_TOKENS")));
}

fn update_output_timings(message: &mut Value, info: &OutputInfo) {
    if let Some(timing) = message.pointer_mut("/generationInfo/stageTiming").filter(|value| value.is_object()) {
        timing["stage3"] = json!(info.stage3);
        timing["stage4"] = json!(info.stage4_started.map(|start| u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)).unwrap_or(0));
    }
}

#[derive(Clone)]
pub(crate) struct StreamClosing {
    pub(crate) output: Option<ClosingOutput>,
    // A tool can finish before the stream publishes any text.
    pub(crate) tool_calls: Vec<(String, Value)>,
    pub(crate) variables: Option<Arc<PreparedVariablePlan>>,
}

impl StreamClosing {
    pub(crate) fn records(&self) -> &[(String, Value)] {
        self.output.as_ref().map_or(&self.tool_calls, |output| &output.info.tool_calls)
    }
}

// Only writeMemory can publish a variable with a stream preview. Keep its first-read guard,
// including the distinction between a missing key and an explicit JSON null.
#[derive(PartialEq, Serialize, Deserialize)]
enum GraphOriginal<'a> {
    Missing,
    Stored(Cow<'a, Value>),
    MalformedState(Cow<'a, Value>),
}

#[derive(PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StreamGraph<'a> {
    value: Cow<'a, str>,
    original: GraphOriginal<'a>,
    /// When the tool wrote it. A build without this field kept what another writer had stored since.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    written_at: Option<u64>,
}

impl<'a> StreamGraph<'a> {
    fn from_plan(plan: &'a PreparedVariablePlan) -> StoreResult<Self> {
        let [(name, Value::String(value))] = plan.assignments.as_slice() else { return Err(invalid("tool-variables")); };
        if name != "graphmem_graph" || plan.original.len() != 1 || !plan.removed.is_empty() {
            return Err(invalid("tool-variables"));
        }
        let original = match (plan.original.get("$graphmem_graph"), &plan.malformed_scriptstate) {
            (Some(None), None) => GraphOriginal::Missing,
            (Some(Some(value)), None) => GraphOriginal::Stored(Cow::Borrowed(value)),
            (Some(None), Some(state)) => GraphOriginal::MalformedState(Cow::Borrowed(state)),
            _ => return Err(invalid("tool-variables")),
        };
        Ok(Self { value: Cow::Borrowed(value), original, written_at: plan.written_at.get(name).copied() })
    }

    fn into_plan(self) -> PreparedVariablePlan {
        let (original, malformed_scriptstate) = match self.original {
            GraphOriginal::Missing => (None, None),
            GraphOriginal::Stored(value) => (Some(value.into_owned()), None),
            GraphOriginal::MalformedState(state) => (None, Some(state.into_owned())),
        };
        PreparedVariablePlan {
            assignments: vec![("graphmem_graph".into(), Value::String(self.value.into_owned()))],
            original: [("$graphmem_graph".into(), original)].into(),
            written_at: [("graphmem_graph".into(), self.written_at.unwrap_or(0))].into(),
            malformed_scriptstate, ..Default::default()
        }
    }
}

#[derive(Serialize, Deserialize)]
struct StreamPartial<'a> {
    sequence: u64,
    text: Cow<'a, str>,
    info: Cow<'a, OutputInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prepared_inlays: Option<Cow<'a, [String]>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    graph: Option<StreamGraph<'a>>,
    // Only a complete buffered reply has them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    choices: Option<SavedChoices<'a>>,
}

#[derive(Serialize, Deserialize)]
struct SavedChoices<'a> {
    role: MessageRole,
    #[serde(default)]
    variants: Cow<'a, [String]>,
}

impl StreamPartial<'_> {
    fn validate(&self) -> StoreResult<()> {
        if self.choices.as_ref().is_some_and(|choices| choices.variants.len() == 1
            || choices.variants.iter().any(|text| text.len() > MAX_OUTPUT_BYTES)) {
            return Err(invalid("stream-partial-limit"));
        }
        if let Some(graph) = &self.graph {
            if graph.value.len() > MAX_STREAM_GRAPH_UNITS && graph.value.encode_utf16().count() > MAX_STREAM_GRAPH_UNITS {
                return Err(invalid("stream-partial-limit"));
            }
            if !graph.value.starts_with('[') || serde_json::from_str::<&RawValue>(&graph.value).is_err()
                || matches!(&graph.original, GraphOriginal::MalformedState(state) if state.is_null() || state.is_object()) {
                return Err(invalid("stream-partial-format"));
            }
        }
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
    // Only the summary-aware route skipped covered rows on the strength of these prompt inputs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    boundary_sources: Option<String>,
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
    // The last message a Continue or a reroll starts from. Its place says whether the reply still has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tail_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reroll_rows: Option<RerollRows>,
    // Successive streamed rounds can all own the same row. Consume the proposal on the parent ticket.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    follow_up_claimed: bool,
    // The wrapper removes the old reply before admission. Pin the attempt that owns the replacement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reroll_attempt: Option<String>,
    // The message this Continue goes on from is not a reply of the attempt. Its scripts left it last.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    continues_added: bool,
    // The record of an unfinished reroll that this send leaves alone. Pin it, so a changed record still stops the send.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    untracked_reroll: Option<String>,
    // Only a live reservation can bind its page. Stop before settlement withdraws that authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reroll_document: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    window: Option<StoredWindow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    hypa_v3_window: Option<HypaV3WindowRecord>,
    // Before dispatch, streaming covers all possible targets. Their individual choices use the original preference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stream_preference: Option<bool>,
    // A mixed fallback list can authorize buffered images as well as streaming text.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    image_output: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    streaming: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    plugin_stream_opened: bool,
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
    // After dispatch the guard holds only this subset.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    output_record_units: Vec<String>,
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

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) enum RerollAction { Commit, Release, Recover }

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) enum RerollDisposition {
    Pending,
    Issued { request_id: String, digest: String, expected_revision: i64, retained: bool },
    Projected(EffectReceipt),
    Retained(EffectReceipt),
    Released,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct RerollClaim {
    document: String,
    recovery_digest: String,
    disposition: RerollDisposition,
}

enum CheckpointWrite<'a> {
    Strict(&'a [String]),
    // A complete reply that arrived before the Stop now recorded, while its write was held up.
    Late(&'a [String]),
    Partial { closing: bool, prepared_inlays: &'a [String] },
}

#[derive(Clone)]
pub(crate) enum CheckpointRows {
    Reply { role: MessageRole, variants: Vec<String> },
    FirstChoice { first: Option<OutputReceipt>, role: MessageRole, variants: Vec<String> },
    RefreshChoice { first: OutputReceipt },
    FinalChoices { first: OutputReceipt, role: MessageRole, variants: Vec<String> },
    EmptyChoices,
}

impl CheckpointRows {
    pub(crate) fn hash(&self, text: &str) -> String {
        match self {
            Self::Reply { .. } | Self::FirstChoice { .. } | Self::RefreshChoice { .. } | Self::FinalChoices { .. } => risunest_sync_wire::hash(text.as_bytes()),
            Self::EmptyChoices => empty_choices_hash(),
        }
    }

    fn previous_choice(&self) -> Option<&OutputReceipt> {
        match self {
            Self::FirstChoice { first, .. } => first.as_ref(),
            Self::RefreshChoice { first } | Self::FinalChoices { first, .. } => Some(first),
            _ => None,
        }
    }

    fn validate_offer(&self, sequence: u64) -> StoreResult<()> {
        let expected = if matches!(self, Self::FinalChoices { .. }) { 2 } else { 1 };
        if sequence != expected { return Err(invalid("checkpoint-sequence")); }
        let variants = match self {
            Self::Reply { variants, .. } | Self::FirstChoice { variants, .. } | Self::FinalChoices { variants, .. } => variants,
            Self::EmptyChoices => return Ok(()),
            Self::RefreshChoice { .. } => return Err(invalid("checkpoint-sequence")),
        };
        if variants.len() == 1 || variants.iter().any(|text| text.len() > MAX_OUTPUT_BYTES) { return Err(invalid("checkpoint-limit")); }
        Ok(())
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
enum AttemptClaim<'a> { First, Retry(&'a str), FollowUp(&'a str), OpenStream(&'a str) }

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
    // A staged reply becomes complete at FinalChoices, before any IGP append.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    staged_choices: bool,
    output_hash: Option<String>,
    committed_revision: Option<i64>,
    // A later pass may change only one unit. Keep the most recent proof for each.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    listener_receipts: BTreeMap<ListenerUnit, EffectReceipt>,
    // A listener can write records before the first reply. Choice refreshes and IGP replace the output receipt.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    output_record_receipts: BTreeMap<String, EffectReceipt>,
    // Request replacers can save before a retryable provider failure. They do not offer output.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    request_receipts: BTreeMap<ListenerUnit, EffectReceipt>,
    // A rowless decision can still be waiting for the owner to submit its retained records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tool_write: Option<ToolWrite>,
    // Tool receipts can also cover the selected conversation's variables.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    tool_variables: bool,
    // The entries of the reply's graph plan that a write has settled. A tool still running after a Stop can add more.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    graph_entries: Option<usize>,
    #[serde(deserialize_with = "required")]
    attempt: Option<Attempt>,
    #[serde(deserialize_with = "required")]
    preparation: Option<Preparation>,
    #[serde(deserialize_with = "required")]
    execution: Option<Execution>,
    #[serde(deserialize_with = "required")]
    preparing: Option<PreparingOwnership>,
    // Projection has its own proof. Presentation and plugin writes still see the original output receipt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reroll: Option<RerollClaim>,
    // Set once an output trigger's message edits are stored. Until then the reply is the last row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reply_place: Option<ReplyPlace>,
    // Set once another writer changed the messages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    joined: Option<Joined>,
    // The text of the continued message the response goes on from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    continued_hash: Option<String>,
    // Set once the response streams a new reply. Later messages stay after it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stream_place: Option<StreamPlace>,
}

impl Record {
    // Listener edits, staged replies and final output share one snapshot of the completed tool rounds.
    fn needs_tool_calls(&self, records: &[(String, Value)]) -> bool {
        !records.is_empty() && self.tool_unit_receipt().is_none()
    }

    // The first output listener or staged choice includes the whole graph. A frozen preview
    // may still carry the earlier tool value, before a script replaced it.
    fn applied_tool_graph(&self) -> bool {
        self.listener_receipts.contains_key(&ListenerUnit::Variables) || self.staged_choices && self.checkpoint != 0
    }

    fn tool_unit_receipt(&self) -> Option<&EffectReceipt> {
        self.tool_receipt().or_else(|| self.listener_receipts.get(&ListenerUnit::ToolCalls))
    }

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
fn decode_journal(body: &str) -> StoreResult<Journal> { let _span = risunest_ir::hot!("journal.decode");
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

// A dropped dispatch may have receipts but no terminal decision. Stop can also close a
// preview before the last running tool returns, leaving another record to commit.
fn lost_tool_dispatch(record: &Record) -> bool {
    record.checkpoint == 0 && record.execution.as_ref().is_some_and(|execution| execution.dispatch_id.is_some()
        && execution.terminal.is_none())
}

fn stopped_stream(record: &Record) -> bool {
    record.preparation.as_ref().is_some_and(|preparation| preparation.streaming)
        && record.execution.as_ref().is_some_and(|execution| execution.dispatch_id.is_some()
            && matches!(execution.terminal, Some(TerminalDecision::Cancelled { .. })))
}

impl RerollClaim {
    fn pending(&self) -> bool {
        matches!(self.disposition, RerollDisposition::Pending | RerollDisposition::Issued { .. })
    }
}

fn pending_reroll(record: &Record) -> bool {
    record.reroll.as_ref().is_some_and(RerollClaim::pending)
}

// A pending presentation retains its journal slot, but does not own the target or block plugin edits.
fn occupies_active_slot(record: &Record) -> bool {
    record.phase == Phase::Running || record.attempt.is_some() || pending_reroll(record)
}

fn reroll_waiting_child(record: &Record) -> bool {
    matches!(record.execution.as_ref().and_then(|execution| execution.terminal.as_ref()),
        Some(TerminalDecision::Normal { follow_up: Some(_), .. } | TerminalDecision::Normal { resend_chat: true, .. }))
}

fn valid_reroll_claim(record: &Record, claim: &RerollClaim) -> bool {
    let Some(preparation) = &record.preparation else { return false };
    let Some(execution) = &record.execution else { return false };
    let Some(TerminalDecision::Normal { sequence, output_hash, .. }) = &execution.terminal else { return false };
    let Some(receipt) = &execution.output_receipt else { return false };
    if record.phase != Phase::Completed || record.attempt.is_some() || preparation.reroll_attempt.is_none()
        || preparation.reroll_document.is_some() || claim.document.is_empty() || !digest(&claim.recovery_digest)
        || !record.session.as_deref().is_some_and(canonical_uuid) || !record.owner.as_deref().is_some_and(canonical_uuid)
        || execution.cancel.is_some() || receipt.empty_choices() || !may_complete(record, *sequence)
        || *sequence != record.checkpoint || output_hash != &receipt.output_hash
        || record.committed_revision.is_none_or(|revision| revision < receipt.receipt_revision)
        || preparation.follow_up_claimed && claim.disposition != RerollDisposition::Released {
        return false;
    }
    match &claim.disposition {
        RerollDisposition::Pending | RerollDisposition::Released => true,
        RerollDisposition::Issued { request_id, digest: hash, expected_revision, .. } =>
            canonical_uuid(request_id) && request_id != &receipt.request_id && digest(hash)
                && *expected_revision >= receipt.receipt_revision,
        RerollDisposition::Projected(proof) | RerollDisposition::Retained(proof) =>
            canonical_uuid(&proof.request_id) && proof.request_id != receipt.request_id && digest(&proof.digest)
                && proof.request_digest.is_none() && proof.revision > receipt.receipt_revision,
    }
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
    owned_conversations(device, library, |_| true)
}

/// The conversations among them to which the generation has a commit open.
pub(crate) fn committing_conversations(device: &Connection, library: &Connection) -> StoreResult<Vec<super::lww::MessageLocator>> {
    owned_conversations(device, library, |record| record.attempt.is_some())
}

fn owned_conversations(device: &Connection, library: &Connection, include: impl Fn(&Record) -> bool) -> StoreResult<Vec<super::lww::MessageLocator>> {
    let Some(journal) = read_owned_journal(device, MAX_PROTECTION_JOURNAL_BYTES)? else { return Ok(Vec::new()) };
    validate_protection_journal(&journal)?;
    let library_identity = super::active_generation(library)?;
    if library_identity.is_empty() { return Err(invalid("protection-identity")); }
    let authority = super::lww::authority(device)?;
    Ok(journal.records.values().filter(|record| owns_target(record, &library_identity, authority) && include(record))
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
        let holds_window = |count: i64| usize::try_from(count).is_ok_and(|count| count >= window.map_or(0, |window| window.start));
        // The messages another writer left can be fewer than the window skips, and a followed window starts within them.
        let holds_edits = |count: i64| holds_window(count) || record.joined.is_some();
        if record.joined.as_ref().is_some_and(|joined| !joined.valid()) { return Err(invalid("protection-execution")); }
        if (window.is_some() && !holds_window(record.initial_count))
            || record.preparation.as_ref().is_some_and(|preparation| preparation.hypa_v3_window.is_some() && window.is_none()) {
            return Err(invalid("protection-window"));
        }
        if let Some(preparation) = &record.preparation {
            if let Some(sources) = preparation.hypa_v3_window.as_ref().and_then(|value| value.boundary_sources.as_deref()) {
                if !digest(sources) || !preparation.mode.is_ordinary() || preparation.reroll_attempt.is_some()
                    || window.is_none_or(|value| value.start == 0 && record.joined.is_none() || value.ended_at_all_before)
                    || preparation.host.as_ref().is_some_and(|host| host.summary_aware_total != usize::try_from(record.initial_count).ok()) {
                    return Err(invalid("protection-window"));
                }
            }
        }
        if record.reroll.as_ref().is_some_and(|claim| !valid_reroll_claim(record, claim)) {
            return Err(invalid("protection-reroll"));
        }
        if occupies_active_slot(record) {
            active += 1;
            if !record.session.as_deref().is_some_and(canonical_uuid) || !record.owner.as_deref().is_some_and(canonical_uuid) {
                return Err(invalid("protection-owner"));
            }
        } else if record.phase == Phase::Reserved { reserved += 1; } else { terminal += 1; }
        if record.reply_place.as_ref().is_some_and(|place| !place.valid() || record.checkpoint == 0)
            || record.continued_hash.as_deref().is_some_and(|hash| !digest(hash) || !continues(record))
            || record.stream_place.as_ref().is_some_and(|place| place.index < 0 || continues(record)
                || place.after.as_ref().is_some_and(|id| id.is_empty() || id.len() > 512)) { return Err(invalid("protection-execution")); }
        // Listener receipts predate the first output, including a staged terminal stream frame.
        let dispatched = record.execution.as_ref().is_some_and(|value| value.dispatch_id.is_some());
        let listener_allowed = dispatched && record.preparation.as_ref().is_some_and(|value| value.allows_listener(false));
        let listener_reroll = continues(record) && record.preparation.as_ref().is_some_and(|value| value.reroll_attempt.is_some());
        if let Some(attempt) = &record.attempt {
            let reserved: &[String] = match (&attempt.kind, &record.preparation) {
                (AttemptKind::Effect { effect: SendEffect::Variables }, Some(value)) => &value.record_units,
                (AttemptKind::Output { .. } | AttemptKind::Listener { .. }, Some(value)) if dispatched => &value.output_record_units,
                _ => &[],
            };
            if !canonical_uuid(&attempt.request_id) || !digest(&attempt.intent_digest) || attempt.expected_revision < 0
                || ((attempt.settles_memory || attempt.supa_memory_written || attempt.hypa_v2_written || attempt.hypa_v3_written)
                    && attempt.kind != AttemptKind::Effect { effect: SendEffect::Variables })
                || !record_subset(&attempt.records_written, reserved)
                || attempt.edited_count.is_some_and(|count| !holds_edits(count)
                    || attempt.kind != AttemptKind::Effect { effect: SendEffect::Variables })
                || attempt.edited_count.is_none() && (attempt.edited_tail.is_some() || attempt.reroll_rows.is_some() || attempt.joined.is_some())
                || attempt.reroll_rows.as_ref().is_some_and(|rows| rows.count < 0 || rows.anchor.is_empty() || rows.anchor.len() > 512)
                || attempt.joined.as_ref().is_some_and(|joined| !joined.valid())
                || attempt.continued_hash.as_deref().is_some_and(|hash| !digest(hash) || record.continued_hash.is_none())
                || attempt.reply_place.as_ref().is_some_and(|place| !place.valid() || !dispatched
                    || !matches!(attempt.kind, AttemptKind::Output { .. })) {
                return Err(invalid("protection-attempt"));
            }
            match &attempt.kind {
                AttemptKind::Output { sequence, output_hash, tool_calls } => {
                    if *sequence == 0 || !digest(output_hash) || *tool_calls && !record.execution.as_ref().is_some_and(|e| e.dispatch_id.is_some()) {
                        return Err(invalid("protection-attempt"));
                    }
                }
                AttemptKind::Listener { units } => {
                    if !listener_allowed || record.checkpoint != 0 || units.is_empty() && attempt.records_written.is_empty()
                        || units.contains(&ListenerUnit::ToolCalls) && (units.len() == 1 && attempt.records_written.is_empty()
                            || record.listener_receipts.contains_key(&ListenerUnit::ToolCalls))
                        || units.contains(&ListenerUnit::Reroll) && (!listener_reroll || !units.contains(&ListenerUnit::Messages)) {
                        return Err(invalid("protection-attempt"));
                    }
                }
                AttemptKind::RequestPatch { units, request_digest, graph_changed } => {
                    if !dispatched || record.checkpoint != 0 || units.is_empty() || units.contains(&ListenerUnit::ToolCalls)
                        || *graph_changed && !units.contains(&ListenerUnit::Variables)
                        || units.contains(&ListenerUnit::Reroll) != request_digest.is_some()
                        || request_digest.as_ref().is_some_and(|hash| !listener_reroll || !units.contains(&ListenerUnit::Messages)
                            || !digest(hash) || hash == &attempt.intent_digest) {
                        return Err(invalid("protection-attempt"));
                    }
                }
                AttemptKind::ToolCalls => {
                    if !matches!(record.tool_write, Some(ToolWrite::Pending)) && !lost_tool_dispatch(record) && !stopped_stream(record) {
                        return Err(invalid("protection-attempt"));
                    }
                }
                AttemptKind::Effect { effect } => {
                    let Some(preparation) = &record.preparation else { return Err(invalid("protection-attempt")) };
                    let phase = match effect {
                        SendEffect::Interaction => !preparation.ready && matches!(preparation.normalization, Normalization::Pending { assignments: None }),
                        SendEffect::Variables => matches!(preparation.normalization, Normalization::Settled { .. })
                            && effect_settled(record, SendEffect::Interaction) && !effect_settled(record, SendEffect::Memory)
                            && if preparation.ready { preparation.error.is_none() && record.execution.as_ref().is_some_and(|execution| execution.dispatch_id.is_none()) }
                                else { (preparation.pinned_phase().is_some() || record.preparing.as_ref().is_some_and(|value| value.completion.is_some()
                                        // Memory that was paid for is stored before the preparation has an end.
                                        || attempt.settles_memory && attempt.edited_count.is_none() && attempt.records_written.is_empty()))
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
                || preparation.mode.is_continue() && preparation.continued_message_id.is_none())
                || preparation.untracked_reroll.as_ref().is_some_and(|value| !digest(value) || preparation.reroll_attempt.is_some())
                || preparation.reroll_document.as_ref().is_some_and(|document| document.is_empty() || preparation.reroll_attempt.is_none()) {
                return Err(invalid("protection-preparation"));
            }
            if preparation.tail_id.as_ref().is_some_and(|id| id.is_empty() || id.len() > 512
                    || !preparation.mode.is_continue() && preparation.reroll_attempt.is_none())
                || preparation.reroll_rows.as_ref().is_some_and(|rows| rows.count < 0 || rows.anchor.is_empty() || rows.anchor.len() > 512
                    || preparation.reroll_attempt.is_none())
                || preparation.continued_message_id.as_ref().is_some_and(|id| !preparation.mode.is_continue() || id.is_empty() || id.len() > 512)
                || preparation.streaming && dispatched && preparation.mode.is_continue() && preparation.continued_message_id.is_none()
                || preparation.plugin_stream_opened && (!preparation.streaming || !dispatched) {
                return Err(invalid("protection-preparation"));
            }
            if let Normalization::Pending { assignments: Some(assignments) } = &preparation.normalization {
                let start = window.map_or(0, |window| window.start);
                let count = history_count_before_output(record);
                let recorded_rows = usize::try_from(count).ok().and_then(|count| count.checked_sub(start)).ok_or_else(|| invalid("protection-attempt"))?;
                if assignments.is_empty() || assignments.len() > recorded_rows { return Err(invalid("protection-attempt")); }
                let mut previous = None;
                for assignment in assignments {
                    if assignment.index < start || assignment.index as u64 >= count as u64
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
            // Edits, summary and preparation record writes must be backed by a Variables receipt.
            if preparation.edited_count.is_some_and(|count| !holds_edits(count))
                || ((preparation.edited_count.is_some() || preparation.supa_memory_written
                    || preparation.hypa_v2_written || preparation.hypa_v3_written || !preparation.records_written.is_empty())
                    && !matches!(preparation.effects.variables, EffectState::Settled { receipt: Some(_) }))
                || !record_subset(&preparation.records_written, &preparation.record_units) {
                return Err(invalid("protection-effects"));
            }
            if preparation.record_units.len() > MAX_RECORD_UNITS
                || !record_subset(&preparation.output_record_units, &preparation.record_units)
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
        let valid_receipt = |receipt: &EffectReceipt| canonical_uuid(&receipt.request_id) && digest(&receipt.digest)
            && receipt.revision > target.expected_revision && record.committed_revision.is_some_and(|revision| receipt.revision <= revision);
        for (unit, receipt) in &record.request_receipts {
            // A later patch can supersede just one of the units in a mixed write.
            let covers = |key| record.request_receipts.get(&key).is_some_and(|other| other == receipt || other.revision > receipt.revision);
            if !dispatched || !valid_receipt(receipt) || *unit == ListenerUnit::ToolCalls
                || *unit == ListenerUnit::Reroll && receipt.request_digest.is_none()
                || receipt.request_digest.as_ref().is_some_and(|hash| !listener_reroll || !digest(hash) || hash == &receipt.digest
                    || !covers(ListenerUnit::Messages) || !covers(ListenerUnit::Reroll)) {
                return Err(invalid("protection-execution"));
            }
        }
        for (key, receipt) in &record.output_record_receipts {
            let covered = match record.execution.as_ref().and_then(|e| e.output_receipt.as_ref()) {
                None => listener_allowed && record.checkpoint == 0,
                Some(output) if output.request_id == receipt.request_id =>
                    output.intent_digest == receipt.digest && output.receipt_revision == receipt.revision,
                Some(output) => receipt.revision < output.receipt_revision,
            };
            if !dispatched || !valid_receipt(receipt) || receipt.request_digest.is_some()
                || !covered || !record.preparation.as_ref().is_some_and(|value| value.output_record_units.contains(key)) {
                return Err(invalid("protection-effects"));
            }
        }
        for (unit, receipt) in &record.listener_receipts {
            if !listener_allowed || !valid_receipt(receipt) || receipt.request_digest.is_some()
                || *unit == ListenerUnit::ToolCalls && (record.listener_receipts.len() == 1 && record.output_record_receipts.is_empty()
                    || record.tool_write.is_some())
                || *unit == ListenerUnit::Reroll && (!listener_reroll || !record.listener_receipts.contains_key(&ListenerUnit::Messages)) {
                return Err(invalid("protection-execution"));
            }
        }
        if matches!(record.tool_write, Some(ToolWrite::Pending)) && !rowless_tools(record) { return Err(invalid("protection-execution")); }
        if let Some(receipt) = record.tool_receipt() {
            if receipt.request_digest.is_some() || !canonical_uuid(&receipt.request_id) || !digest(&receipt.digest) || receipt.revision <= target.expected_revision
                || !rowless_tools(record) && !lost_tool_dispatch(record) && !record.execution.as_ref().is_some_and(|e| e.output_receipt.is_some()) {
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
                    || (matches!(decision, TerminalDecision::Normal { .. }) && execution.dispatch_id.is_none())) {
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
        self.prune_except(None);
    }

    fn prune_except(&mut self, keep: Option<u64>) {
        for (maximum, reserved) in [(MAX_RESERVED, true), (MAX_TERMINAL, false)] {
            let eligible: Vec<_> = self.records.iter().filter(|(_, record)| {
                !occupies_active_slot(record) && if reserved { record.phase == Phase::Reserved } else { record.phase.terminal() }
            }).map(|(sequence, _)| *sequence).collect();
            for sequence in eligible.iter().filter(|sequence| Some(**sequence) != keep).take(eligible.len().saturating_sub(maximum)) {
                self.records.remove(sequence);
            }
        }
    }
}

// The byte cap applies in SQL before the body is materialized.
fn read_journal_limited(db: &Connection, max_bytes: usize) -> StoreResult<Option<Journal>> { let _span = risunest_ir::hot!("journal.read");
    let body: Option<Option<String>> = db.query_row(
        "SELECT CASE WHEN length(CAST(value AS BLOB))<=?2 THEN value ELSE NULL END FROM device_settings WHERE key=?1",
        params![JOURNAL_KEY, i64::try_from(max_bytes).unwrap_or(i64::MAX)], |row| row.get(0)).optional()?;
    body.map(|body| decode_journal(&body.ok_or_else(|| invalid("protection-journal-limit"))?)).transpose()
}

fn read_journal(db: &Connection) -> StoreResult<Option<Journal>> {
    read_journal_limited(db, MAX_PROTECTION_JOURNAL_BYTES)
}

/// Every text the journal holds, which includes the request IDs its records still verify, whatever
/// build wrote it. A body that is not JSON names none, and one over the byte cap gives `None`.
pub(super) fn journal_names(db: &Connection) -> StoreResult<Option<std::collections::HashSet<String>>> {
    fn collect(value: Value, names: &mut std::collections::HashSet<String>) {
        match value {
            Value::String(text) => { names.insert(text); }
            Value::Array(values) => values.into_iter().for_each(|value| collect(value, names)),
            Value::Object(values) => values.into_iter().for_each(|(_, value)| collect(value, names)),
            _ => {}
        }
    }
    let body: Option<Option<Vec<u8>>> = db.query_row(
        "SELECT CASE WHEN length(CAST(value AS BLOB))<=?2 THEN CAST(value AS BLOB) END FROM device_settings WHERE key=?1",
        params![JOURNAL_KEY, MAX_PROTECTION_JOURNAL_BYTES as i64], |row| row.get(0)).optional()?;
    let mut names = std::collections::HashSet::new();
    match body {
        None => {}
        Some(None) => return Ok(None),
        Some(Some(body)) => if let Ok(value) = serde_json::from_slice(&body) { collect(value, &mut names); },
    }
    Ok(Some(names))
}

// The runs this build owns: a later build's journal holds none of them.
fn read_owned_journal(db: &Connection, max_bytes: usize) -> StoreResult<Option<Journal>> {
    match read_journal_limited(db, max_bytes) {
        Err(error) if error == invalid("journal-newer") => Ok(None),
        result => result,
    }
}

// Stores `next` at `sequence` with the terminal cleanup, then the pruned journal.
fn store_record(tx: &Connection, journal: &mut Journal, sequence: u64, next: &Record) -> StoreResult<()> { let _span = risunest_ir::hot!("journal.store-record");
    let mut stored = next.clone();
    let ended = stored.phase.terminal() && stored.attempt.is_none();
    // A stored reply replaces the text saved while its write was held up, and later writes only extend it.
    let replaced = stored.checkpoint != 0 && stored.attempt.is_none() && journal.records.get(&sequence).is_some_and(|previous|
        previous.committed_revision != stored.committed_revision && previous.attempt.as_ref().is_some_and(|attempt|
            matches!(attempt.kind, AttemptKind::Output { .. } | AttemptKind::Listener { .. })));
    if ended {
        if let Some(Preparation { normalization: Normalization::Pending { assignments }, .. }) = &mut stored.preparation {
            *assignments = None;
        }
    }
    journal.records.insert(sequence, stored);
    // The oldest send can settle after a full terminal history. Preserve its acknowledgement.
    journal.prune_except(Some(sequence));
    // The journal validates first, so a refused write deletes nothing.
    write_journal(tx, journal)?;
    if ended || replaced {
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

fn write_journal(db: &Connection, journal: &Journal) -> StoreResult<()> { let _span = risunest_ir::hot!("journal.write");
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

fn write_stream_partial(db: &Connection, key: &str, partial: &StreamPartial<'_>) -> StoreResult<()> {
    let body = serde_json::to_string(partial)?;
    if body.len() > MAX_STREAM_PARTIAL_BYTES { return Err(invalid("stream-partial-limit")); }
    db.execute("INSERT INTO device_settings(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![key, body])?;
    Ok(())
}

// A Stop or preview can freeze the old plan before the patch receipt resolves under the ticket gate.
fn retired_graph(db: &Connection, ticket: &Ticket, record: &Record, graph: &PreparedVariablePlan) -> bool {
    !record.request_receipts.is_empty() && record.execution.as_ref().is_some_and(|execution|
        crate::native_generation::owner::retired_graph(db.path().unwrap_or_default(), ticket, &execution.lifecycle_id, graph))
}

fn pending_dispatch(record: &Record) -> Option<&Execution> {
    record.execution.as_ref().filter(|execution| {
        record.phase == Phase::Running && record.attempt.is_none() && record.checkpoint == 0
            && execution.dispatch_id.is_some() && execution.cancel.is_none() && execution.terminal.is_none()
            && execution.output_receipt.is_none()
    })
}

// A Stop, a failure or a refused output write can already be recorded.
fn rowless_dispatch(record: &Record) -> Option<&Execution> {
    record.execution.as_ref().filter(|execution| record.phase == Phase::Running && record.checkpoint == 0 && execution.dispatch_id.is_some())
}

// A complete reply can also wait to join its stored first choice.
fn awaits_choices(record: &Record) -> bool {
    record.phase == Phase::Running && record.staged_choices && record.checkpoint == 1
}

fn stream_partial_execution(record: &Record) -> Option<&Execution> {
    pending_dispatch(record).filter(|_| record.preparation.as_ref().is_some_and(|preparation| preparation.streaming))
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
        streaming: record.preparation.as_ref().is_some_and(|value| value.streaming),
        defer_streaming_display: record.preparation.as_ref().is_some_and(|value| value.defer_streaming_display),
        message_time: record.message_time }
}

fn history_count_before_output(record: &Record) -> i64 {
    if let Some(joined) = &record.joined { return joined.count - i64::from(!continues(record) && reply_stored(record)); }
    record.preparation.as_ref().and_then(|preparation| preparation.edited_count).unwrap_or(record.initial_count)
}

fn reply_stored(record: &Record) -> bool {
    record.checkpoint != 0 && record.output_hash.as_deref() != Some(&empty_choices_hash())
}

// How many messages the conversation has once this send's reply is stored.
fn history_count_with_output(record: &Record) -> i64 {
    if record.joined.is_none() { return output_index(record) + 1; }
    history_count_before_output(record) + i64::from(!continues(record))
}

fn continues(record: &Record) -> bool {
    record.preparation.as_ref().is_some_and(|preparation| preparation.mode.is_continue())
}

// A streamed Continue edits data in place. The request UUID still belongs to the ticket.
fn streamed_tail(record: &Record) -> Option<&str> {
    record.preparation.as_ref().filter(|preparation| preparation.streaming)
        .and_then(|preparation| preparation.continued_message_id.as_deref())
}

fn output_message_id(record: &Record) -> &str { streamed_tail(record).unwrap_or(&record.message_id) }

// A continuation claims the last row of the history the send prepared, including any start edits. An output trigger can
// then move the reply. Without a row it is at the end, where no message is.
fn output_index(record: &Record) -> i64 {
    if let Some(place) = &record.reply_place { return place.index.unwrap_or(place.count); }
    record.joined.as_ref().map(|joined| joined.index)
        .unwrap_or_else(|| history_count_before_output(record) - i64::from(continues(record)))
}

fn primary_sequence(record: &Record) -> u64 { if record.staged_choices { 2 } else { 1 } }

fn may_complete(record: &Record, sequence: u64) -> bool {
    !record.staged_choices || sequence == 2
        || (sequence == 3 && record.execution.as_ref().is_some_and(|run| run.igp_claimed))
}

fn same_generation_target(left: &Target, right: &Target) -> bool {
    left.character_id == right.character_id && left.conversation_id == right.conversation_id
        && left.library_identity == right.library_identity && left.binding_authority == right.binding_authority
}

fn reroll_mutation(db: &Connection, record: &Record, conversation: &mut Value, keys: &SendEffectKeys, message: &mut Value, index: i64,
    written: Option<&Value>) -> StoreResult<UnitMutation> {
    let absolute_index = usize::try_from(index).map_err(|_| invalid("reroll-recovery"))?;
    // Recovery compares the row with its saved copy. The LWW unit stores nested keys in canonical order.
    let canonical = risunest_sync_wire::payload_value::encode(message).map_err(super::lww::error)?;
    *message = serde_json::from_slice(&canonical)?;
    let recovery = &mut conversation["rerollRecovery"];
    // Another writer can have moved the place since the attempt recorded it.
    if send_mode::awaits_first_reroll_output(recovery) {
        if let Some(start) = reroll::reroll_start(db, record, recovery, index)? { recovery["startIndex"] = Value::from(start); }
    }
    send_mode::track_reroll(recovery, written, message, absolute_index).ok_or_else(|| invalid("reroll-recovery"))?;
    Ok(UnitMutation::Set { key: keys.reroll_recovery.clone(), value: std::mem::take(recovery) })
}

fn reroll_digest(recovery: &Value) -> StoreResult<String> {
    Ok(risunest_sync_wire::hash(&risunest_sync_wire::payload_value::encode(recovery).map_err(super::lww::error)?))
}

fn reroll_matches(record: &Record, conversation: &Value) -> bool {
    record.preparation.as_ref().is_none_or(|preparation| match preparation.reroll_attempt.as_deref() {
        Some(attempt) => send_mode::generating_reroll(conversation) == Some(attempt),
        None => {
            let recovery = &conversation["rerollRecovery"];
            // Before dispatch only a verified automatic Continue has a pinned tail.
            recovery.is_null() || recovery["phase"] == "prepared"
                && (!preparation.mode.is_continue() || preparation.continued_message_id.is_some())
                || preparation.untracked_reroll.is_some() && reroll_digest(recovery).ok() == preparation.untracked_reroll
        }
    })
}

// The ID a Continue or a reroll finds the last message by.
fn tail_message_id(messages: &[Value]) -> Option<String> {
    messages.last()?["chatId"].as_str().filter(|id| !id.is_empty() && id.len() <= 512).map(str::to_owned)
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

/// What another connection writes to or keeps for its commit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StoreHolder { Device, Library }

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

fn existing_history_ids(messages: &[Value]) -> BTreeSet<String> {
    messages.iter().filter_map(|row| row["chatId"].as_str().map(str::to_owned)).collect()
}

fn fresh_history_id(ids: &mut BTreeSet<String>) -> String {
    loop {
        let id = uuid::Uuid::new_v4().to_string();
        if ids.insert(id.clone()) { return id; }
    }
}

// The index excludes existing string IDs, including the empty strings that only the
// prompt fills when it reaches them. Non-string, non-null IDs belong to the original row.
fn visit_vacant_history_indices(db: &Connection, target: &Target, count: usize,
    mut visitor: impl FnMut(usize) -> StoreResult<()>) -> StoreResult<()> {
    let mut statement = db.prepare_cached(
        "SELECT message_index FROM messages WHERE generation=?1 AND character_id=?2 AND conversation_id=?3
         AND message_id IS NULL AND coalesce(json_type(value, '$.chatId'), 'null') = 'null'
         AND json_type(value) = 'object' ORDER BY message_index")?;
    let mut rows = statement.query(params![target.library_identity, target.character_id, target.conversation_id])?;
    while let Some(row) = rows.next()? {
        let index = usize::try_from(row.get::<_, i64>(0)?).map_err(|_| invalid("history-gap"))?;
        if index >= count { return Err(invalid("history-gap")); }
        visitor(index)?;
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

fn capture_fence(db: &Connection, target: &Target, count: i64) -> StoreResult<Fence> { let _span = risunest_ir::span!("generation.capture_fence");
    Ok(Fence {
        character: unit_fence(db, &["exists", "character", &target.character_id])?,
        conversation: unit_fence(db, &["exists", "conversation", &target.character_id, &target.conversation_id])?,
        messages: unit_fence(db, &["messages", &target.character_id, &target.conversation_id])?, count,
    })
}

/// `vacant` are the messages without an ID, `known` the IDs of the others that the caller read.
fn normalization_commit(record: &Record, vacant: Vec<(usize, Value)>, known: &BTreeSet<String>, assignments: &[IdAssignment],
    expected_revision: i64, request_id: &str) -> StoreResult<WorkingSetCommit> {
    let target = &record.target;
    let mut ids = BTreeSet::from([record.message_id.as_str()]);
    if !assignments.iter().map(|entry| entry.index).eq(vacant.iter().map(|(index, _)| *index))
        || assignments.iter().any(|assignment| !canonical_uuid(&assignment.id) || known.contains(&assignment.id) || !ids.insert(assignment.id.as_str())) {
        return Err(invalid("assignment-integrity"));
    }
    let mut ranges: Vec<(usize, Vec<Value>)> = Vec::new();
    for (assignment, (_, mut row)) in assignments.iter().zip(vacant) {
        if row_hash(&row)? != assignment.original_hash { return Err(invalid("assignment-integrity")); }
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
            start: start as i64, delete_count: messages.len() as i64, messages, conversation: None, configured_index: None, patch: None,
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
    receipt_matches(db, &receipt.request_id, &receipt.intent_digest, receipt.receipt_revision)
}

fn read_receipt(db: &Connection, request_id: &str) -> StoreResult<Option<(String, i64)>> {
    Ok(db.query_row("SELECT digest,revision FROM lww_requests WHERE request_id=?1",
        [request_id], |row| Ok((row.get(0)?, row.get(1)?))).optional()?)
}

fn receipt_matches(db: &Connection, request_id: &str, hash: &str, revision: i64) -> StoreResult<bool> {
    Ok(read_receipt(db, request_id)?.is_some_and(|(digest, at)| digest == hash && at == revision))
}

fn projection_count(db: &Connection, target: &Target) -> StoreResult<Option<i64>> {
    Ok(db.query_row("SELECT message_count FROM conversations WHERE generation=?1 AND character_id=?2 AND conversation_id=?3",
        params![target.library_identity, target.character_id, target.conversation_id], |row| row.get(0)).optional()?)
}

fn unavailable(reason: ProjectionUnavailable) -> NormalizationMapping { NormalizationMapping::Unavailable(reason) }

#[derive(Clone, Copy)]
struct ProjectionLimits { history_bytes: usize, resident_rows: usize }

const PROJECTION_LIMITS: ProjectionLimits = ProjectionLimits {
    history_bytes: RECORDED_HISTORY_BYTES, resident_rows: MAX_PROJECTION_ROWS,
};

impl PersistentStore {
    fn generation_projection_record(&self, ticket: &Ticket) -> StoreResult<Record> {
        let journal = read_journal(self.device_store()?.connection())?.ok_or_else(|| invalid("expired-ticket"))?;
        validate_protection_journal(&journal)?;
        Ok(journal.record(ticket)?.clone())
    }

    fn generation_projection_rows(&self, target: &Target, lease: &GenerationLease, start: usize, count: usize,
        max_bytes: usize) -> StoreResult<Result<Vec<Value>, ProjectionUnavailable>> {
        if self.read_view(&lease.token)?.1.revision != lease.revision { return Ok(Err(ProjectionUnavailable::HistoryChanged)); }
        let Some(end) = start.checked_add(count) else { return Ok(Err(ProjectionUnavailable::Limit)) };
        match self.generation_message_range(&target.character_id, &target.conversation_id, &lease.token, start..end, max_bytes) {
            Ok(rows) => Ok(Ok(rows)),
            Err(error) if error == invalid("history-limit") => Ok(Err(ProjectionUnavailable::Limit)),
            Err(error) if error == invalid("history-gap") => Ok(Err(ProjectionUnavailable::HistoryChanged)),
            Err(error) => Err(error),
        }
    }

    fn generation_projection_witness_rows(&self, target: &Target, lease: &GenerationLease, indices: impl IntoIterator<Item = usize>,
        mut max_bytes: usize) -> StoreResult<Result<Vec<OriginalRowWitness>, ProjectionUnavailable>> {
        let mut witnesses = Vec::new();
        for index in indices {
            let rows = match self.generation_projection_rows(target, lease, index, 1, max_bytes)? {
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
        let (db, read) = self.read_view(&original.token)?;
        if read.revision != original.revision || original.revision != record.target.expected_revision { return Err(invalid("projection-stale-lease")); }
        let identity = projection_identity(db)?;
        if identity != projection_identity(&self.connection)? || identity.generation != record.target.library_identity
            || self.lww_binding_authority()? != record.target.binding_authority { return Err(invalid("projection-identity")); }
        let count = projection_count(db, &record.target)?.ok_or_else(|| invalid("projection-history"))?;
        if count != record.initial_count || count < 0 { return Err(invalid("projection-history")); }
        let count = usize::try_from(count).map_err(|_| invalid("projection-limit"))?;
        if indices.iter().any(|index| *index >= count) || indices.windows(2).any(|pair| pair[0] >= pair[1]) { return Err(invalid("projection-witness")); }
        let projection_error = |reason| invalid(if reason == ProjectionUnavailable::Limit { "projection-limit" } else { "projection-history" });
        let rows = self.generation_projection_witness_rows(&record.target, original, indices.iter().copied(), limits.history_bytes)?
            .map_err(projection_error)?;
        if identity != projection_identity(&self.connection)? || self.lww_binding_authority()? != record.target.binding_authority { return Err(invalid("projection-identity")); }
        Ok(NormalizationWitness { ticket: ticket.clone(), target: record.target, identity,
            original_revision: original.revision, original_count: count, rows })
    }

    pub(crate) fn generation_resolve_normalization(&mut self, ticket: &Ticket) -> StoreResult<NormalizationResolution> {
        let previous = self.generation_projection_record(ticket)?;
        if self.library_identity()? != previous.target.library_identity || self.lww_binding_authority()? != previous.target.binding_authority {
            return Ok(NormalizationResolution { status: status(ticket, &previous), evidence: normalization_evidence(&previous)? });
        }
        match self.generation_recover(ticket) {
            // What is stored can be read while the rest still waits for a process.
            Err(_) if self.generation_left_open(ticket)? || self.generation_given_up(ticket)? => {}
            recovered => { recovered?; }
        }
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
        let (old_db, old_read) = self.read_view(&original.token)?;
        let (new_db, new_read) = self.read_view(&current.token)?;
        if old_read.revision != original.revision || original.revision != record.target.expected_revision || new_read.revision != current.revision
            || current.revision < original.revision { return Ok(unavailable(U::StaleLease)); }
        let identity = projection_identity(old_db)?;
        if identity != witness.identity || identity != projection_identity(new_db)? || identity != projection_identity(&self.connection)?
            || identity.generation != record.target.library_identity || self.lww_binding_authority()? != record.target.binding_authority { return Ok(unavailable(U::IdentityChanged)); }
        let window = record.preparation.as_ref().and_then(|value| value.window);
        let start = window.map_or(0, |window| window.start);
        let Some(loaded_rows) = witness.original_count.checked_sub(start) else { return Ok(unavailable(U::InvalidWitness)); };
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
                let expected = match self.generation_projection_witness_rows(&record.target, original,
                    suffix_witnesses().map(|row| row.original_index), limits.history_bytes)? {
                    Ok(rows) => rows, Err(reason) => return Ok(unavailable(reason)),
                };
                if !suffix_witnesses().eq(expected.iter()) { return Ok(unavailable(U::InvalidWitness)); }
                return Ok(NormalizationMapping::NoIdEffects);
            }
            NormalizationEvidence::Recorded(receipt) => receipt.clone(),
            _ => return Ok(unavailable(U::Pending)),
        };
        if current.revision < receipt.receipt_revision { return Ok(unavailable(U::StaleLease)); }
        if !normalization_receipt_matches(new_db, &receipt)? { return Ok(unavailable(U::ReceiptIntegrity)); }
        *evidence = NormalizationEvidence::Verified(receipt.clone());
        // The rows no longer line up with the ones the send read.
        if record.reply_place.is_some() || record.joined.is_some() { return Ok(unavailable(U::HistoryChanged)); }
        let count = record.initial_count;
        let replaced = (record.checkpoint > 0 && continues(record)).then(|| output_index(record));
        let Some(current_count) = projection_count(new_db, &record.target)? else { return Ok(unavailable(U::HistoryChanged)) };
        if count < 0 || projection_count(old_db, &record.target)? != Some(count) { return Ok(unavailable(U::HistoryChanged)); }
        let current_fence = capture_fence(new_db, &record.target, current_count)?;
        if current_fence != record.fence || current_fence.character.is_none() || current_fence.conversation.is_none() { return Ok(unavailable(U::MessageFenceChanged)); }
        let Some(message_fence) = &current_fence.messages else { return Ok(unavailable(U::MessageFenceChanged)) };
        for patch in record.request_receipts.values().chain(record.output_record_receipts.values()) {
            if current.revision < patch.revision { return Ok(unavailable(U::StaleLease)); }
            if !receipt_matches(new_db, &patch.request_id, &patch.digest, patch.revision)? { return Ok(unavailable(U::ReceiptIntegrity)); }
        }
        let message_patch = record.request_receipts.get(&ListenerUnit::Messages);
        let latest_effect = record.preparation.as_ref().and_then(|preparation| [SendEffect::Variables, SendEffect::Memory].into_iter()
            .filter_map(|effect| match preparation.effects.get(effect) {
                EffectState::Settled { receipt: Some((_, _, revision)) } => Some(*revision),
                _ => None,
            }).max()).max(record.tool_receipt().map(|receipt| receipt.revision))
            .max(record.listener_receipts.values().chain(record.request_receipts.values())
                .chain(record.output_record_receipts.values()).map(|receipt| receipt.revision).max());
        if record.checkpoint == 0 {
            let version = message_patch.map_or(&receipt.request_id, |patch| &patch.request_id);
            if &message_fence.version != version || current_count != count
                || record.committed_revision != Some(latest_effect.unwrap_or(receipt.receipt_revision)) { return Ok(unavailable(U::MessageFenceChanged)); }
        } else {
            let Some(revision) = record.committed_revision else { return Ok(unavailable(U::ReceiptIntegrity)) };
            if current.revision < revision { return Ok(unavailable(U::StaleLease)); }
            if current_count != count.checked_add(i64::from(replaced.is_none())).ok_or_else(|| invalid("history-limit"))?
                || !canonical_uuid(&message_fence.version) || revision <= receipt.receipt_revision { return Ok(unavailable(U::MessageFenceChanged)); }
            // A streamed Continue may leave the normalized or plugin-patched tail unchanged.
            let retained = message_fence.version == receipt.request_id
                || message_patch.is_some_and(|patch| patch.request_id == message_fence.version);
            if retained && streamed_tail(record).is_none() { return Ok(unavailable(U::MessageFenceChanged)); }
            let output = record.execution.as_ref().and_then(|run| run.output_receipt.as_ref());
            let output_wrote_records = output.is_some_and(|receipt| record.output_record_receipts.values()
                .any(|write| write.request_id == receipt.request_id));
            let request_id = if retained || record.staged_choices || output_wrote_records {
                let Some(output) = output else { return Ok(unavailable(U::ReceiptIntegrity)); };
                &output.request_id
            } else { &message_fence.version };
            let Some((hash, actual)) = read_receipt(new_db, request_id)? else { return Ok(unavailable(U::ReceiptIntegrity)); };
            if !digest(&hash) || output.is_some_and(|output| &output.request_id != request_id
                || output.intent_digest != hash || output.receipt_revision != actual) {
                return Ok(unavailable(U::ReceiptIntegrity));
            }
            if actual != revision {
                // A tool that returned after Stop has its own receipt, newer than the frozen message.
                let Some(tools) = record.tool_receipt().filter(|tools| tools.revision == revision && actual < revision)
                    else { return Ok(unavailable(U::ReceiptIntegrity)); };
                if !stopped_stream(record) || output.is_none()
                    || !receipt_matches(new_db, &tools.request_id, &tools.digest, tools.revision)? {
                    return Ok(unavailable(U::ReceiptIntegrity));
                }
            }
            let slot = usize::try_from(output_index(record)).map_err(|_| invalid("history-limit"))?;
            let output = match self.generation_projection_rows(&record.target, current, slot, 1, MAX_OUTPUT_BYTES + 4096)? {
                Ok(rows) => rows, Err(reason) => return Ok(unavailable(reason)),
            };
            if output[0]["chatId"].as_str() != Some(output_message_id(record))
                || output[0]["data"].as_str().map(|text| risunest_sync_wire::hash(text.as_bytes())) != record.output_hash { return Ok(unavailable(U::HistoryChanged)); }
        }
        // A send that read its history in pages compares it in pages.
        let step = if window.is_none() { MAX_PROJECTION_ROWS } else { loaded_rows.max(1) };
        let (mut known, mut assigned) = (BTreeSet::new(), BTreeSet::from([record.message_id.clone()]));
        let (mut assignments, mut vacant) = (Vec::new(), Vec::new());
        let mut witnesses = suffix_witnesses().peekable();
        let end = start + loaded_rows;
        for first in (start..end).step_by(step) {
            let count = step.min(end - first);
            let old = match self.generation_projection_rows(&record.target, original, first, count, limits.history_bytes)? {
                Ok(rows) => rows, Err(reason) => return Ok(unavailable(reason)),
            };
            let new = match self.generation_projection_rows(&record.target, current, first, count, limits.history_bytes)? {
                Ok(rows) => rows, Err(reason) => return Ok(unavailable(reason)),
            };
            while let Some(row) = witnesses.next_if(|row| row.original_index < first + count) {
                if row.row_hash != row_hash(&old[row.original_index - first])? || row.id_state != original_id_state(&old[row.original_index - first]) { return Ok(unavailable(U::InvalidWitness)); }
            }
            known.extend(existing_history_ids(&old));
            for (index, (old, new)) in old.into_iter().zip(&new).enumerate() {
                let absolute = first + index;
                let replaced = replaced == Some(absolute as i64);
                let mut expected = old.clone();
                if history_id_vacant(&old, window.is_some()) {
                    let id = if replaced {
                        record.preparation.as_ref().and_then(|preparation| preparation.continued_message_id.as_deref())
                    } else { new["chatId"].as_str() };
                    let Some(id) = id else { return Ok(unavailable(U::HistoryChanged)) };
                    if !canonical_uuid(id) || !assigned.insert(id.to_owned()) { return Ok(unavailable(U::HistoryChanged)); }
                    let Some(object) = expected.as_object_mut() else { return Ok(unavailable(U::HistoryChanged)) };
                    object.insert("chatId".into(), json!(id));
                    assignments.push(IdAssignment { index: absolute, original_hash: row_hash(&old)?, id: id.into() });
                    vacant.push((absolute, old));
                }
                if !replaced && expected != *new && (message_patch.is_none() || !request_patch::metadata_only(&expected, new)) {
                    return Ok(unavailable(U::HistoryChanged));
                }
            }
        }
        if !assigned.is_disjoint(&known) { return Ok(unavailable(U::HistoryChanged)); }
        if assignments.is_empty() { return Ok(unavailable(U::ReceiptIntegrity)); }
        let commit = normalization_commit(record, vacant, &known, &assignments, receipt.receipt_revision.checked_sub(1).ok_or_else(|| invalid("receipt-integrity"))?, &receipt.request_id)?;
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

    fn generation_record(&self, ticket: &Ticket) -> StoreResult<Record> { let _span = risunest_ir::span!("generation.generation_record");
        let journal = read_journal(self.device_store()?.connection())?.ok_or_else(|| invalid("expired-ticket"))?;
        Ok(journal.record(ticket)?.clone())
    }

    fn generation_replace_record(&mut self, ticket: &Ticket, previous: &Record, next: &Record) -> StoreResult<()> {
        self.generation_replace_record_checked(ticket, previous, next, None)
    }

    fn generation_replace_record_checked(&mut self, ticket: &Ticket, previous: &Record, next: &Record,
        external_hard: Option<&AtomicBool>) -> StoreResult<()> { let _span = risunest_ir::span!("generation.generation_replace_record_checked");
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

    #[cfg(test)]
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

    fn generation_reserve_record(&mut self, target: Target, fence: Fence, preparation: Option<Preparation>, parent_ticket: Option<&Ticket>) -> StoreResult<Ticket> { let _span = risunest_ir::span!("generation.generation_reserve_record");
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|_| invalid("invalid-clock"))?.as_millis();
        let now = u64::try_from(now).map_err(|_| invalid("invalid-clock"))?;
        let tx = self.device_store_mut()?.transaction()?;
        let mut journal = read_journal(&tx)?.unwrap_or_else(Journal::new);
        if let Some(parent_ticket) = parent_ticket {
            let parent = journal.record(parent_ticket)?;
            if parent.reroll.as_ref().is_some_and(|claim| claim.disposition != RerollDisposition::Pending) {
                return Err(invalid("auto-continue-parent"));
            }
            // A later manual Continue can also have claimed this tail without committing a replacement.
            if journal.records.iter().any(|(sequence, record)| *sequence > parent_ticket.sequence.0
                && same_generation_target(&record.target, &target)
                && record.preparation.as_ref().and_then(|value| value.continued_message_id.as_deref()) == Some(output_message_id(parent))) {
                return Err(invalid("auto-continue-parent"));
            }
            let parent = journal.records.get_mut(&parent_ticket.sequence.0).and_then(|record| record.preparation.as_mut())
                .ok_or_else(|| invalid("auto-continue-parent"))?;
            if parent.follow_up_claimed { return Err(invalid("auto-continue-parent")); }
            parent.follow_up_claimed = true;
        }
        // Continue names its parent. A trigger resend starts an ordinary round on the same attempt.
        let attempt = preparation.as_ref().and_then(|value| value.reroll_attempt.as_ref());
        for (sequence, record) in &mut journal.records {
            let Some(claim) = &mut record.reroll else { continue };
            if !claim.pending() { continue; }
            let same_binding = record.target.binding_authority == target.binding_authority
                && record.target.library_identity == target.library_identity;
            if same_binding && !same_generation_target(&record.target, &target) { continue; }
            if !same_binding && super::lww::authority(&tx)? != target.binding_authority { return Err(invalid("stale-target")); }
            if matches!(claim.disposition, RerollDisposition::Issued { .. }) {
                if same_binding { return Err(StoreError::CommitBusy); }
                continue;
            }
            if same_binding && (preparation.is_none() || attempt == record.preparation.as_ref().and_then(|value| value.reroll_attempt.as_ref())) {
                let child = match parent_ticket {
                    Some(parent) => parent.sequence.0 == *sequence,
                    None => attempt.is_some() && matches!(record.execution.as_ref().and_then(|run| run.terminal.as_ref()),
                        Some(TerminalDecision::Normal { resend_chat: true, .. })),
                };
                if !child { return Err(invalid("target-active")); }
            }
            claim.disposition = RerollDisposition::Released;
        }
        journal.high_water = journal.high_water.checked_add(1).ok_or_else(|| invalid("ticket-overflow"))?;
        let ticket = Ticket { epoch: journal.epoch.clone(), sequence: journal.high_water.into() };
        journal.records.insert(journal.high_water, Record {
            target, phase: Phase::Reserved, session: None, owner: None, message_id: uuid::Uuid::new_v4().to_string(),
            message_time: now, initial_count: fence.count, fence, checkpoint: 0, staged_choices: false, output_hash: None,
            committed_revision: None, listener_receipts: BTreeMap::new(), request_receipts: BTreeMap::new(), output_record_receipts: BTreeMap::new(),
            tool_write: None, tool_variables: false, graph_entries: None, attempt: None, preparation, execution: None, preparing: None, reroll: None, continued_hash: None, stream_place: None,
            reply_place: None, joined: None,
        });
        journal.prune();
        prune_stream_partials(&tx, &journal)?;
        write_journal(&tx, &journal)?;
        tx.commit()?;
        Ok(ticket)
    }

    pub(crate) fn generation_bind_reroll(&mut self, ticket: &Ticket, document: &str) -> StoreResult<()> { let _span = risunest_ir::span!("generation.generation_bind_reroll");
        let previous = self.generation_record(ticket)?;
        let Some(preparation) = previous.preparation.as_ref().filter(|value| value.reroll_attempt.is_some()) else { return Ok(()) };
        if previous.phase != Phase::Reserved || document.is_empty() { return Err(invalid("reroll-document")); }
        if let Some(bound) = &preparation.reroll_document {
            return if bound == document { Ok(()) } else { Err(invalid("reroll-document")) };
        }
        let mut next = previous.clone();
        next.preparation.as_mut().unwrap().reroll_document = Some(document.to_owned());
        self.generation_replace_record(ticket, &previous, &next)
    }

    /// Takes back a reservation whose page never received its ticket, so the reply it continued can be continued again.
    pub(crate) fn generation_withdraw_reservation(&mut self, ticket: &Ticket, parent: Option<&Ticket>) -> StoreResult<()> {
        let tx = self.device_store_mut()?.transaction()?;
        let mut journal = read_journal(&tx)?.ok_or_else(|| invalid("expired-ticket"))?;
        if journal.record(ticket)?.phase != Phase::Reserved { return Err(invalid("stale-ticket")); }
        journal.records.remove(&ticket.sequence.0);
        if let Some(parent) = parent.and_then(|parent| journal.records.get_mut(&parent.sequence.0)) {
            if let Some(preparation) = &mut parent.preparation { preparation.follow_up_claimed = false; }
            // Only a pending claim could reserve this child.
            if let Some(claim) = &mut parent.reroll { claim.disposition = RerollDisposition::Pending; }
        }
        write_journal(&tx, &journal)?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn generation_reroll_pending(&self, ticket: &Ticket) -> StoreResult<bool> {
        Ok(pending_reroll(&self.generation_record(ticket)?))
    }

    pub(crate) fn generation_reroll_detached(&self, ticket: &Ticket, document: &str) -> StoreResult<bool> {
        let record = self.generation_record(ticket)?;
        Ok(pending_reroll(&record) && (record.session.as_deref() != Some(runtime_session_id())
            || !document.is_empty() && record.reroll.as_ref().is_some_and(|claim| claim.document != document)))
    }

    pub(crate) fn generation_reserve_ollama(&mut self, intent: &OllamaIntent, parent_ticket: Option<&Ticket>) -> Result<(Ticket, bool, ReservedInference, bool, bool, bool, Vec<String>), GenerationError> {
        self.generation_reserve_ollama_limited(intent, parent_ticket, MAX_HISTORY_BYTES).map_err(|error| match error {
            GenerationError::Store(error) if error == invalid("journal-newer") => PreparationError::Unsupported("generationJournalVersion".into()).into(),
            error => error,
        })
    }

    /// The complete conversation as it now stands, for a view of `ticket` that renders its request with it.
    pub(crate) fn generation_view_snapshot(&mut self, ticket: &Ticket) -> Result<PreparationSnapshot, GenerationError> { let _span = risunest_ir::span!("generation.generation_view_snapshot");
        let record = self.generation_record(ticket)?;
        let preparation = record.preparation.as_ref().ok_or_else(|| invalid("preparation-required"))?;
        let intent = OllamaIntent { target: record.target.clone(), effective_preset_id: preparation.preset_id.clone(),
            mode: preparation.mode, host: preparation.host.clone(), history_window: None };
        self.generation_history_on_lease(&record.target, |store, lease| {
            let (mut snapshot, fence) = store.generation_preparation_with_fence(&intent, lease, HistoryRead::Metadata, MAX_HISTORY_BYTES)?;
            store.generation_paged_history(&mut snapshot, &record.target, HistoryRead::Complete, &fence, MAX_HISTORY_BYTES, lease)
                .map_err(|error| match error { GenerationError::Store(error) => error, GenerationError::Preparation(_) => invalid("stale-target") })?;
            Ok(snapshot)
        }).map_err(|error| history_error(error.into()))
    }

    // Only the live command owns the one-shot claim. Recheck its committed reply and settings
    // on a short lease before each handoff, without holding the store across a network request.
    pub(crate) fn generation_image_chat(&mut self, ticket: &Ticket, include_chat: bool) -> StoreResult<Option<(PreparationSnapshot, String)>> {
        let record = self.generation_record(ticket)?;
        let Some(preparation) = record.preparation.as_ref() else { return Ok(None) };
        let Some(execution) = record.execution.as_ref() else { return Ok(None) };
        let Some(TerminalDecision::Normal { sequence, output_hash, resend_chat: false, .. }) = &execution.terminal else { return Ok(None) };
        if record.phase != Phase::Completed || record.session.as_deref() != Some(runtime_session_id())
            || preparation.stopped || preparation.follow_up_claimed || execution.cancel.is_some() || execution.dispatch_id.is_none() {
            return Ok(None);
        }
        let ReceiptCheck::Verified(receipt) = self.generation_output_receipt(&record, *sequence, output_hash)? else { return Ok(None) };
        if receipt.empty_choices() { return Ok(None); }
        let Some(record) = self.generation_followed(&record)? else { return Ok(None) };
        let preparation = record.preparation.as_ref().ok_or_else(|| invalid("preparation-required"))?;
        let target = &record.target;
        let intent = OllamaIntent { target: target.clone(), effective_preset_id: preparation.preset_id.clone(),
            mode: preparation.mode, host: preparation.host.clone(), history_window: None };
        let result = self.generation_history_on_lease(target, |store, lease| {
            let (mut snapshot, fence) = store.generation_preparation_with_fence(&intent, lease, HistoryRead::Metadata,
                MAX_HISTORY_BYTES)?;
            let slot = output_index(&record);
            let joined = record.joined.is_some();
            if fence != record.fence || !(0..fence.count).contains(&slot) || record.reply_place.is_none() && !joined && slot != fence.count - 1
                || !reroll_matches(&record, &snapshot.history.conversation) {
                return Ok(None);
            }
            let row = store.generation_output_row(target, slot, lease)?;
            if row["chatId"].as_str() != Some(output_message_id(&record))
                || row["data"].as_str().is_none_or(|text| text.len() > MAX_OUTPUT_BYTES
                    || risunest_sync_wire::hash(text.as_bytes()) != *output_hash)
                || preparation.reroll_attempt.is_some()
                    && !send_mode::tracks_reroll_output(&snapshot.history.conversation["rerollRecovery"], &row) {
                return Err(invalid("stale-output"));
            }
            snapshot.streaming = Some(preparation.streaming);
            snapshot.defer_streaming_display = Some(preparation.defer_streaming_display);
            let (db, read) = store.read_view(lease)?;
            if !include_chat { return Ok(Some((snapshot, String::new()))); }
            let start = preparation.window.map_or(0, |window| window.start as i64);
            if start < 0 || start > slot { return Ok(None); }
            let mut end = fence.count;
            let mut lines = Vec::new();
            let mut bytes = 0usize;
            let mut reached_user = false;
            super::query::visit_message_rows_reverse(db, &read.generation, &target.character_id, &target.conversation_id,
                start..end, |index, row| -> StoreResult<bool> {
                    end -= 1;
                    if index != end { return Err(invalid("history-gap")); }
                    // The reply has its own byte limit.
                    if index != slot {
                        bytes = bytes.checked_add(partial_rows::row_size(&row, false)?).ok_or_else(|| invalid("history-limit"))?;
                        if bytes > RECORDED_HISTORY_BYTES { return Err(invalid("history-limit")); }
                    }
                    reached_user = row["role"] != "char";
                    let role = if reached_user { "user" } else { "character" };
                    let text = match &row["data"] {
                        Value::String(text) => text.replace('\n', " "),
                        Value::Bool(value) => value.to_string(),
                        Value::Number(number) => number.as_f64().map_or_else(String::new, |n| ryu_js::Buffer::new().format(n).to_owned()),
                        Value::Null | Value::Array(_) | Value::Object(_) => String::new(),
                    };
                    lines.push(format!("{role}: {text} \n"));
                    Ok(!reached_user)
                })?;
            if !reached_user && end != start { return Ok(None); }
            lines.reverse();
            Ok(Some((snapshot, lines.concat())))
        });
        match result {
            Err(StoreError::Validation { .. }) => Ok(None),
            other => other,
        }
    }

    /// The message the Continue takes, and whether it is one that an output trigger of the reroll put there.
    fn generation_follow_up_parent(&mut self, ticket: &Ticket, intent: &OllamaIntent,
        snapshot: &PreparationSnapshot, fence: &Fence) -> StoreResult<(String, bool)> {
        let refused = || invalid("auto-continue-parent");
        let parent = self.generation_record(ticket)?;
        let parent = self.generation_followed(&parent)?.ok_or_else(refused)?;
        let joined = parent.joined.is_some();
        let SendMode::Continue { used_continue_tokens } = intent.mode else { return Err(refused()); };
        let Some(TerminalDecision::Normal { sequence, output_hash, follow_up: Some(FollowUp::Continue { used_continue_tokens: used, .. }), .. }) =
            parent.execution.as_ref().and_then(|execution| execution.terminal.as_ref()) else { return Err(refused()); };
        // The next Continue takes the last message, which an output trigger may have added after the reply.
        let (slot, last) = (output_index(&parent), fence.count - 1);
        let Some(mut row) = usize::try_from(slot).ok().filter(|slot| *slot < snapshot.history.total())
            .and_then(|slot| snapshot.history.stored_row(slot).ok()) else { return Err(refused()); };
        complete_rows(&self.connection, &parent.target.library_identity, &parent.target.character_id, &parent.target.conversation_id,
            std::slice::from_mut(&mut row))?;
        let tail = snapshot.history.messages.last().and_then(|row| row["chatId"].as_str()).filter(|id| !id.is_empty());
        let reroll = &snapshot.history.conversation["rerollRecovery"];
        if parent.phase != Phase::Completed || *used != used_continue_tokens || !same_generation_target(&intent.target, &parent.target)
            || parent.preparation.as_ref().is_none_or(|preparation| preparation.follow_up_claimed)
            || parent.fence != *fence || parent.reply_place.is_none() && !joined && slot != last || row["chatId"].as_str() != Some(output_message_id(&parent))
            || !joined && row["data"].as_str().map(|text| risunest_sync_wire::hash(text.as_bytes())).as_ref() != Some(output_hash)
            || !reroll_matches(&parent, &snapshot.history.conversation)
            || parent.preparation.as_ref().is_some_and(|p| p.reroll_attempt.is_some()) && !parent.rerolls(reroll, &row)
            || !matches!(self.generation_output_receipt(&parent, *sequence, output_hash)?, ReceiptCheck::Verified(_)) {
            return Err(refused());
        }
        let tail = tail.ok_or_else(refused)?;
        let added = parent.reply_place.as_ref().is_some_and(|place| place.added.iter().any(|id| id == tail));
        let continued = tail == output_message_id(&parent) && parent.preparation.as_ref().is_some_and(|value| value.continues_added);
        Ok((tail.to_owned(), added || continued))
    }

    /// Reserves with at most `max_bytes` of stored history.
    pub(crate) fn generation_reserve_ollama_limited(&mut self, intent: &OllamaIntent, parent_ticket: Option<&Ticket>, max_bytes: usize)
        -> Result<(Ticket, bool, ReservedInference, bool, bool, bool, Vec<String>), GenerationError> { let _span = risunest_ir::span!("generation.generation_reserve_ollama_limited");
        let (snapshot, fence, hypa_v3_window) = self.generation_reservation_snapshot(intent, max_bytes).map_err(history_error)?;
        let (continued_message_id, continues_added) = parent_ticket
            .map(|ticket| self.generation_follow_up_parent(ticket, intent, &snapshot, &fence)).transpose()?.unzip();
        let reroll = send_mode::admit(&snapshot, intent.mode, continued_message_id.is_some())?;
        let (reroll_attempt, untracked_reroll) = match reroll {
            Some(RerollUse::Tracked(attempt)) => (Some(attempt.to_owned()), None),
            Some(RerollUse::Untracked(recovery)) => (None, Some(reroll_digest(recovery)?)),
            None => (None, None),
        };
        // A tracked Continue replaces exactly the output it was admitted for.
        let continued_message_id = continued_message_id.or_else(|| {
            let tail = snapshot.history.messages.last().filter(|_| intent.mode.is_continue() && reroll_attempt.is_some())?;
            tail["chatId"].as_str().map(str::to_owned)
        });
        let tail_id = tail_message_id(&snapshot.history.messages).filter(|_| intent.mode.is_continue() || reroll_attempt.is_some());
        let admission = admit_ollama(&snapshot)?;
        let preference = snapshot.raw_streaming();
        let batching = snapshot.raw_batching();
        let image_output = admission.streaming && snapshot.gemini_image_output();
        let record_keys = |units: &[RecordUnit]| units.iter().map(|unit| {
            record_unit_key(unit, &intent.target.character_id, &intent.target.conversation_id).map(|key| key.as_str().to_owned())
        }).collect::<StoreResult<Vec<_>>>();
        let ticket = self.generation_reserve_record(intent.target.clone(), fence, Some(Preparation {
            preset_id: intent.effective_preset_id.clone(), mode: intent.mode, continued_message_id, tail_id, reroll_rows: None, reroll_attempt, untracked_reroll,
            continues_added: continues_added == Some(true),
            window: snapshot.history.window.filter(|_| !snapshot.history.paged_default()),
            follow_up_claimed: false, reroll_document: None, plugin_stream_opened: false,
            hypa_v3_window, streaming: admission.streaming, anthropic_batch: batching,
            stream_preference: (admission.streaming != preference).then_some(preference), image_output,
            defer_streaming_display: admission.streaming && snapshot.streaming_display_deferred(),
            normalization: Normalization::Pending { assignments: None },
            ready: false, error: None, effects: SendEffects::pending(), normalized_at: None, ready_at: None,
            host: intent.host.clone().map(|mut host| {
                host.local_mini_lm = admission.local_embedding.is_some();
                host.local_distil_bart = admission.local_distil_bart;
                host.finish_local_embedding_on_stop = admission.local_embedding == Some(LocalEmbedding::FinishOnStop);
                host.page_calls = admission.page_calls;
                host
            }), edited_count: None, supa_memory_written: false, hypa_v2_written: false, hypa_v3_written: false, stopped: false,
            record_units: record_keys(&admission.record_units)?, records_written: Vec::new(),
            output_record_units: record_keys(&admission.output_record_units)?,
        }), parent_ticket)?;
        let inference = ReservedInference { local_embedding: admission.local_embedding, local_summary: admission.local_distil_bart };
        Ok((ticket, admission.all_streaming, inference, admission.page_calls, admission.remote_mcp,
            admission.preparation_only_bans, admission.ban_characterset))
    }

    // Previews use complete history or the explicit window, even when supplied a selected chat's total.
    #[cfg(test)]
    pub(crate) fn generation_preview_snapshot(&mut self, intent: &OllamaIntent, body: bool) -> Result<PreparationSnapshot, GenerationError> {
        self.generation_preview_snapshot_guarded(intent, body, || Ok(()))
    }

    /// `live` ends the scan of a long chat once nobody waits for the preview.
    pub(crate) fn generation_preview_snapshot_guarded(&mut self, intent: &OllamaIntent, body: bool, live: impl Fn() -> StoreResult<()>)
        -> Result<PreparationSnapshot, GenerationError> {
        let (mut snapshot, _, _) = self.generation_send_snapshot(intent, MAX_HISTORY_BYTES, None).map_err(history_error)?;
        send_mode::continue_target(&snapshot, intent.mode)?;
        // A preview keeps the request's streaming mode but never displays an intermediate reply.
        snapshot.defer_streaming_display = Some(true);
        let admission = crate::native_generation::prepare::admit_preview(&snapshot, body)?;
        if let Some(host) = &mut snapshot.host {
            host.local_mini_lm = admission.local_embedding.is_some();
            host.finish_local_embedding_on_stop = admission.local_embedding == Some(LocalEmbedding::FinishOnStop);
        }
        let windowed = snapshot.history.window.is_some() && !snapshot.history.paged_default();
        let mut ids = existing_history_ids(&snapshot.history.messages);
        for row in &mut snapshot.history.messages {
            if history_id_vacant(row, windowed) {
                row["chatId"] = Value::String(fresh_history_id(&mut ids));
            }
        }
        let offset = snapshot.history.offset();
        if let Some(source) = snapshot.history.lua_history.as_mut().filter(|source| source.paged_default()) {
            let mut older = BTreeMap::new();
            source.with_history_db(|db| visit_vacant_history_indices(db, &intent.target, usize::MAX, |index| {
                live()?;
                if index < offset { older.insert(index, fresh_history_id(&mut ids)); }
                Ok(())
            }))?;
            source.set_preview_ids(older);
        }
        snapshot.streaming = Some(snapshot.raw_streaming());
        Ok(snapshot)
    }

    // The service registers this exact owner/lifecycle before this Reserved-only acknowledgement.
    pub(crate) fn generation_begin_preparing(&mut self, owner: &Owner, lifecycle_id: &str) -> StoreResult<Start> {
        self.generation_begin_preparing_limited(owner, lifecycle_id, MAX_PROTECTION_JOURNAL_BYTES)
    }

    fn generation_begin_preparing_limited(&mut self, owner: &Owner, lifecycle_id: &str, max_bytes: usize) -> StoreResult<Start> { let _span = risunest_ir::span!("generation.generation_begin_preparing_limited");
        if owner.session != runtime_session_id() || !canonical_uuid(&owner.token) || !canonical_uuid(lifecycle_id) {
            return Err(invalid("preparing-owner"));
        }
        self.generation_reconcile_orphans()?;
        let ticket = &owner.ticket;
        let gate = segment_gate(ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let mut previous = self.generation_record(ticket)?;
        if previous.phase != Phase::Reserved { return Ok(Start::Existing(status(ticket, &previous))); }
        if previous.preparation.is_none() { return Err(invalid("preparation-required")); }
        // Normalization reads the recorded history under this fence before the first effect.
        let history = self.generation_read_followed(ticket, &mut previous, |store, record| store.generation_snapshot(&record.target, false))?;
        let Some(history) = history else { return Ok(Start::Existing(self.generation_stale(ticket, &previous)?)) };
        let mut next = previous.clone();
        next.phase = Phase::Running;
        next.session = Some(owner.session.clone());
        next.owner = Some(owner.token.clone());
        next.preparing = Some(PreparingOwnership { lifecycle_id: lifecycle_id.into(), cancel: None, hard_cancel: false, completion: None });
        let tx = self.device_store_mut()?.transaction()?;
        let mut journal = read_journal(&tx)?.ok_or_else(|| invalid("expired-ticket"))?;
        if journal.record(ticket)? != &previous { return Err(StoreError::CommitBusy); }
        if journal.records.values().filter(|record| occupies_active_slot(record)).count() >= MAX_ACTIVE {
            return Err(invalid("active-limit"));
        }
        if journal.records.values().any(|record| (record.phase == Phase::Running
            || pending_reroll(record) && record.target.binding_authority == next.target.binding_authority)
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
    #[cfg(test)]
    pub(crate) fn generation_complete_preparing(&mut self, owner: &Owner, lifecycle_id: &str,
        outcome: PreparingOutcome<'_>, plan: &PreparedVariablePlan) -> StoreResult<Status> {
        self.generation_complete_preparing_inner(owner, lifecycle_id, outcome, plan, None)
    }

    pub(crate) fn generation_complete_preparing_guarded(&mut self, owner: &Owner, lifecycle_id: &str,
        outcome: PreparingOutcome<'_>, plan: &PreparedVariablePlan, external_hard: &AtomicBool) -> StoreResult<Status> {
        self.generation_complete_preparing_inner(owner, lifecycle_id, outcome, plan, Some(external_hard))
    }

    fn generation_complete_preparing_inner(&mut self, owner: &Owner, lifecycle_id: &str,
        outcome: PreparingOutcome<'_>, plan: &PreparedVariablePlan, external_hard: Option<&AtomicBool>) -> StoreResult<Status> { let _span = risunest_ir::span!("generation.generation_complete_preparing_inner");
        let gate = segment_gate(&owner.ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let previous = self.generation_record(&owner.ticket)?;
        require_preparing(&previous, owner, lifecycle_id)?;
        let mut previous = self.generation_resolve_attempt(&owner.ticket, &previous)?;
        if previous.phase != Phase::Running { return Ok(status(&owner.ticket, &previous)); }
        let preparing = require_preparing(&previous, owner, lifecycle_id)?;
        if preparing.hard_cancel {
            return Ok(status(&owner.ticket, &self.generation_finish_preparing_record(&owner.ticket, &previous, false)?));
        }
        let preparation = previous.preparation.as_ref().ok_or_else(|| invalid("preparation-required"))?;
        if !matches!(preparation.normalization, Normalization::Settled { .. }) || !effect_settled(&previous, SendEffect::Interaction) {
            let PreparingOutcome::Failed(error) = outcome else { return Err(invalid("normalization-pending")) };
            if !plan.is_empty() { return Err(invalid("normalization-pending")); }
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
        // A failure is reported as itself, wherever the reply would have gone.
        if effect_settled(&previous, SendEffect::Variables) && !matches!(end, Some(PreparationEnd::Failed(_)))
            && !self.generation_keeps_place(&owner.ticket, &mut previous)? {
            return self.generation_stale(&owner.ticket, &previous);
        }
        // Repeated acknowledgement must agree even when the prefix already committed.
        let mut checked = previous.clone();
        if let Some(end) = end { pin_preparation_end(&mut checked, end)?; }
        if let Some(completion) = &completion { pin_preparing_completion(&mut checked, completion)?; }
        let record = if effect_settled(&previous, SendEffect::Variables) {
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
            let selection = (!plan.is_empty()).then_some(plan.selected_preset_id.as_deref());
            self.generation_commit_effect(owner, previous, SendEffect::Variables, end, completion.as_ref(), selection, true, external_hard,
                false, &plan.prepared_inlays, &GuardedFields::of(plan), &mut |db, history, root, record| variable_mutation(db, history, Some(root), plan, &keys, record, record.fence.count).map_err(Into::into)).map_err(effect_error)?
        };
        Ok(status(&owner.ticket, &self.generation_finish_preparing_record(&owner.ticket, &record, false)?))
    }

    #[cfg(test)]
    pub(crate) fn generation_promote_preparing(&mut self, owner: &Owner, lifecycle_id: &str) -> StoreResult<Status> {
        self.generation_promote_preparing_inner(owner, lifecycle_id, None)
    }

    pub(crate) fn generation_promote_preparing_guarded(&mut self, owner: &Owner, lifecycle_id: &str,
        external_hard: &AtomicBool) -> StoreResult<Status> {
        self.generation_promote_preparing_inner(owner, lifecycle_id, Some(external_hard))
    }

    fn generation_promote_preparing_inner(&mut self, owner: &Owner, lifecycle_id: &str,
        external_hard: Option<&AtomicBool>) -> StoreResult<Status> { let _span = risunest_ir::span!("generation.generation_promote_preparing_inner");
        let gate = segment_gate(&owner.ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let previous = self.generation_record(&owner.ticket)?;
        require_owner(&previous, owner)?;
        if owner.session != runtime_session_id() { return Err(invalid("stale-owner")); }
        if previous.execution.as_ref().is_some_and(|execution| execution.lifecycle_id == lifecycle_id) {
            return Ok(status(&owner.ticket, &previous));
        }
        require_preparing(&previous, owner, lifecycle_id)?;
        let mut previous = self.generation_resolve_attempt(&owner.ticket, &previous)?;
        if previous.phase != Phase::Running { return Ok(status(&owner.ticket, &previous)); }
        let preparing = require_preparing(&previous, owner, lifecycle_id)?;
        if preparing.hard_cancel || preparing.cancel.is_some() || previous.preparation.as_ref().and_then(Preparation::pinned_phase).is_some() {
            return Ok(status(&owner.ticket, &self.generation_finish_preparing_record(&owner.ticket, &previous, false)?));
        }
        if preparing.completion != Some(PreparingCompletion::Ready)
            || ![SendEffect::Interaction, SendEffect::Variables, SendEffect::Memory].into_iter().all(|effect| effect_settled(&previous, effect)) {
            return Err(invalid("preparation-pending"));
        }
        if !self.generation_keeps_place(&owner.ticket, &mut previous)? { return self.generation_stale(&owner.ticket, &previous); }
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

    /// Stores memory a run paid for whose preparation ends without its own Variables write. A hard cancel and a reply
    /// without a place do not refuse this one. Unless the preparation is `ending`, only a lost place needs it.
    pub(crate) fn generation_keep_paid_memory(&mut self, owner: &Owner, lifecycle_id: &str, plan: &PreparedVariablePlan, ending: bool) -> StoreResult<()> {
        let gate = segment_gate(&owner.ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let previous = self.generation_record(&owner.ticket)?;
        require_preparing(&previous, owner, lifecycle_id)?;
        let mut previous = self.generation_resolve_attempt(&owner.ticket, &previous)?;
        if previous.phase != Phase::Running || !effect_settled(&previous, SendEffect::Interaction) || effect_settled(&previous, SendEffect::Variables)
            || !previous.preparation.as_ref().is_some_and(|preparation| matches!(preparation.normalization, Normalization::Settled { .. })) {
            return Ok(());
        }
        if !ending && self.generation_keeps_place(&owner.ticket, &mut previous)? { return Ok(()); }
        if self.generation_blocking_receive()?.is_some() { return Err(StoreError::CommitBusy); }
        let keys = send_effect_unit_keys(&previous.target)?;
        self.generation_commit_effect(owner, previous, SendEffect::Variables, None, None, None, true, None, true,
            &[], &GuardedFields::of(plan), &mut |db, history, root, record| variable_mutation(db, history, Some(root), plan, &keys, record, record.fence.count).map_err(Into::into)).map_err(effect_error)?;
        Ok(())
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
        let mut previous = self.generation_finish_preparation_end(&owner.ticket, &previous)?;
        if previous.phase != Phase::Running { return Ok(status(&owner.ticket, &previous)); }
        let phase = if self.generation_keeps_place(&owner.ticket, &mut previous)? { Phase::Interrupted } else { Phase::Stale };
        let mut next = previous.clone();
        next.phase = phase;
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
        let mut previous = previous.clone();
        if phase != Phase::Failed && !self.generation_keeps_place(ticket, &mut previous)? { return self.generation_stale_record(ticket, &previous); }
        let mut next = previous.clone();
        next.phase = phase;
        if let Some(preparation) = next.preparation.as_mut() {
            preparation.host = None;
        }
        self.generation_replace_record(ticket, &previous, &next)?;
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
        let mut previous = self.generation_resolve_preparation(ticket, &previous)?;
        if previous.phase == Phase::Reserved {
            drop(segment);
            return self.generation_start_preparation(ticket);
        }
        if previous.preparing.is_some() || previous.phase != Phase::Running || previous.session.as_deref() != Some(runtime_session_id())
            || previous.preparation.as_ref().unwrap().ready {
            return Ok(Start::Existing(status(ticket, &previous)));
        }
        let history = self.generation_read_followed(ticket, &mut previous, |store, record| store.generation_record_history(record))?;
        let Some(history) = history else { return Ok(Start::Existing(self.generation_stale(ticket, &previous)?)) };
        let owner = Owner { ticket: ticket.clone(), session: runtime_session_id().to_owned(),
            token: previous.owner.clone().ok_or_else(|| invalid("stale-owner"))? };
        Ok(Start::Started { owner, history, status: status(ticket, &previous) })
    }

    fn generation_preparation_for_record(&mut self, record: &Record, history_for_card: Option<fn(&Value) -> bool>, followed: Option<&str>)
        -> StoreResult<(PreparationSnapshot, Fence)> { let _span = risunest_ir::span!("generation.generation_preparation_for_record");
        use crate::native_generation::service::{hypa_v3_boundary_settings, hypa_v3_boundary_sources, hypa_v3_window_settings,
            plan_hypa_v3_boundary};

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
            let paged = preparation.window.is_none();
            // A new card rule can require the recorded window. Check the card on the same lease as its rows.
            let initial = if history_for_card.is_some() || paged { HistoryRead::Metadata } else { history };
            let (root, preset) = if preparation.ready { self.generation_response_records(&intent, followed, &lease)? }
                else { self.generation_bound_provider_records(&intent, &lease)? };
            let (mut snapshot, fence) = self.generation_preparation_with_records(&intent, &lease, initial,
                RECORDED_HISTORY_BYTES, root, preset)?;
            let reads = fence == record.fence && history_for_card.is_none_or(|needs_history| needs_history(&snapshot.history.character));
            if reads && history_for_card.is_some() && !paged {
                let whole = self.lists_stored_rows(&snapshot);
                snapshot.history.messages = self.generation_rows_at_lease(&intent.target, history, &fence, whole,
                    RECORDED_HISTORY_BYTES, &lease)?;
                snapshot.history.window = history.window();
            }
            // The route was reserved with the checks for this delivery mode. Later setting edits apply to the next send.
            snapshot.streaming = Some(preparation.stream_preference.unwrap_or(preparation.streaming));
            snapshot.defer_streaming_display = Some(preparation.defer_streaming_display);
            if snapshot.raw_batching() != preparation.anthropic_batch {
                snapshot.root["claudeBatching"] = Value::Bool(preparation.anthropic_batch);
            }
            if !preparation.ready && preparation.streaming && !preparation.image_output && snapshot.gemini_image_output() {
                return Err(invalid("stale-target"));
            }
            if !reroll_matches(record, &snapshot.history.conversation) { return Err(invalid("stale-target")); }
            if let Some(window) = hypa_v3_window.filter(|_| fence == record.fence) {
                let total = usize::try_from(fence.count).map_err(|_| invalid("history-gap"))?;
                let settings = if let Some(sources) = &window.boundary_sources {
                    if snapshot.host.as_ref().and_then(|host| host.summary_aware_total) != Some(total)
                        || snapshot.history.total() != total || snapshot.history.messages.iter().any(|row| history_id_vacant(row, true))
                        || hypa_v3_boundary_sources(&snapshot).map_err(|_| invalid("stale-target"))? != *sources {
                        return Err(invalid("stale-target"));
                    }
                    hypa_v3_boundary_settings(&snapshot)
                } else { hypa_v3_window_settings(&snapshot) }
                    .map_err(|_| invalid("stale-target"))?.ok_or_else(|| invalid("stale-target"))?;
                if settings.preserve_orphaned_memory != window.preserve_orphaned_memory
                    || settings.query_chat_count.to_bits() != window.query_chat_count_bits
                    || settings.max_context.to_bits() != window.max_context_bits {
                    return Err(invalid("stale-target"));
                }
                if window.boundary_sources.is_none() {
                    let memos = self.generation_hypa_v3_memos(&record.target, &lease, total)?;
                    snapshot.hypa_v3_window = Some(PreparedHypaV3Window { greeting: memos.greeting(), effective_memos: memos.into_effective_memos(), boundary_memo: None });
                } else if matches!(preparation.normalization, Normalization::Settled { .. }) {
                    // The message fence preserves the parser and ID proof. Only prompt assembly needs the memo list.
                    let memos = self.generation_hypa_v3_memos(&record.target, &lease, total)?;
                    let (start, prepared) = plan_hypa_v3_boundary(&snapshot, memos, settings)
                        .map_err(|_| invalid("stale-target"))?.ok_or_else(|| invalid("stale-target"))?;
                    if start != snapshot.history.offset() { return Err(invalid("stale-target")); }
                    snapshot.hypa_v3_window = Some(prepared);
                }
            }
            let reserved = if record.execution.as_ref().is_some_and(|execution| execution.dispatch_id.is_some()) {
                &preparation.output_record_units
            } else { &preparation.record_units };
            let record_units = reserved.iter().map(|key| record_unit(key, &record.target).ok_or_else(|| invalid("record-unit")))
                .collect::<StoreResult<_>>()?;
            snapshot.record_units = Some(record_units);
            if reads && paged {
                self.generation_paged_history(&mut snapshot, &intent.target, history, &fence, RECORDED_HISTORY_BYTES, &lease)
                    .map_err(|error| match error { GenerationError::Store(error) => error, GenerationError::Preparation(_) => invalid("stale-target") })?;
            } else if reads {
                self.generation_attach_history(&mut snapshot.history, &intent.target.character_id, &intent.target.conversation_id, &lease, true)?;
            }
            Ok((snapshot, fence))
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

    // The current preparation view under the record's fence, with a history the store can read back whole. Admission ran at the reservation: the Interaction commit after it writes only root `statics`
    // and the character's `lastInteraction`, which admission does not read.
    fn generation_admitted_snapshot(&mut self, ticket: &Ticket, previous: &mut Record) -> Result<Result<PreparationSnapshot, Status>, GenerationError> { let _span = risunest_ir::span!("generation.generation_admitted_snapshot");
        let snapshot = self.generation_read_followed(ticket, previous, |store, record| store.generation_preparation_for_record(record, None, None))?;
        Ok(match snapshot { Some(snapshot) => Ok(snapshot), None => Err(self.generation_stale(ticket, previous)?) })
    }

    // The named fields of the root, character and conversation at one current revision, without history.
    fn generation_effect_view(&mut self, target: &Target, preset_id: Option<&str>, fields: &GuardedFields)
        -> StoreResult<(StoredHistory, Value, Fence, Option<String>)>
    { let _span = risunest_ir::span!("generation.generation_effect_view");
        let lease = self.generation_current_lease(target)?;
        let result = self.generation_fields_at_lease(target, &fields.character, &fields.conversation, &lease)
            .and_then(|(history, fence)| {
                let names: Vec<_> = fields.root.iter().copied().chain(preset_id.map(|_| "botPresetsId")).collect();
                let root = Value::Object(self.read_named_fields(FieldRecord::Root, &names, Some(&lease))?.unwrap_or_default());
                let selected = if let Some(preset_id) = preset_id {
                    self.read_named_fields(FieldRecord::Preset(preset_id), &[], Some(&lease))?.ok_or_else(|| invalid("missing-preset"))?;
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
        paid: bool, prepared_inlays: &[String], fields: &GuardedFields,
        plan: &mut dyn FnMut(&Connection, &StoredHistory, &Value, &Record) -> Result<EffectPlan, GenerationError>) -> Result<Record, GenerationError> { let _span = risunest_ir::span!("generation.generation_commit_effect");
        let mut retries = 0;
        loop {
            if !paid && previous.preparing.as_ref().is_some_and(|value| value.hard_cancel) {
                return Ok(self.generation_finish_preparing_record(&owner.ticket, &previous, false)?);
            }
            let view = |store: &mut Self, record: &Record| {
                let preset = expected_selection.map(|_| record.preparation.as_ref().ok_or_else(|| invalid("preparation-required")))
                    .transpose()?.map(|preparation| preparation.preset_id.as_str());
                store.generation_effect_view(&record.target, preset, fields)
            };
            let (history, root) = if paid {
                match view(self, &previous) {
                    Ok((history, root, ..)) => (history, root),
                    // The settlement that follows answers for the target of a paid write.
                    Err(StoreError::Validation { .. }) => return Ok(previous),
                    Err(error) => return Err(error.into()),
                }
            } else {
                let read = self.generation_read_followed(&owner.ticket, &mut previous, |store, record| {
                    let (history, root, fence, selected) = view(store, record)?;
                    if !reroll_matches(record, &history.conversation) || expected_selection.is_some_and(|expected| selected.as_deref() != expected) {
                        return Err(invalid("stale-target"));
                    }
                    Ok(((history, root), fence))
                })?;
                match read { Some(read) => read, None => return Ok(self.generation_stale_record(&owner.ticket, &previous)?) }
            };
            let (mut edited_tail, mut reroll_rows, mut joined) = (None, None, None);
            let mutations = match plan(&self.connection, &history, &root, &previous)? {
                EffectPlan::Stale | EffectPlan::Settled if paid => return Ok(previous),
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
                EffectPlan::Edits { units, messages: MessageEdits { ranges, count, tail, rows, joined: place } } => {
                    (edited_tail, reroll_rows, joined) = (tail, rows, place);
                    if let Some(window) = previous.preparation.as_ref().and_then(|value| value.window).filter(|_| joined.is_none()) {
                        if !ranges.iter().all(|change| matches!(change, ConversationMutation::ReplaceRange { start, .. }
                            if usize::try_from(*start).is_ok_and(|start| start >= window.start)))
                            || !usize::try_from(count).is_ok_and(|count| count >= window.start) {
                            return Err(invalid("window-edits").into());
                        }
                    }
                    self.validate_generation_inlays(prepared_inlays, &ranges)?;
                    ((!units.is_empty()).then_some(units), Some((ranges, count)))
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
                    let own = [&keys.variables, &keys.note, &keys.note_preset, &keys.memory, &keys.supa_memory_data, &keys.hypa_v2_data, &keys.hypa_v3_data];
                    units.iter().map(UnitMutation::key).filter(|key| !own.contains(key)).map(|key| key.as_str().to_owned()).collect()
                }
                None => Vec::new(),
            };
            let request_id = uuid::Uuid::new_v4().to_string();
            let edited_count = messages.as_ref().map(|(_, count)| *count);
            let commit = WorkingSetCommit { expected_revision: history.revision, request_id: Some(request_id.clone()),
                binding_authority: Some(previous.target.binding_authority), unit_mutations: mutations,
                conversations: messages.map(|(ranges, _)| ranges), ..Default::default() };
            let attempt = Attempt { request_id, intent_digest: super::lww::commit_intent_digest(&commit)?,
                expected_revision: commit.expected_revision, kind: AttemptKind::Effect { effect }, edited_count, edited_tail, reroll_rows, joined, continued_hash: None,
                settles_memory, supa_memory_written, hypa_v2_written, hypa_v3_written, records_written, reply_place: None, graph_entries: None };
            let mut issued = previous.clone();
            if let Some(end) = end { pin_preparation_end(&mut issued, end)?; }
            if let Some(completion) = completion { pin_preparing_completion(&mut issued, completion)?; }
            let pinned = issued.clone();
            issued.attempt = Some(attempt.clone());
            let entered = std::cell::Cell::new(false);
            let hold = |store: &Self| {
                let barrier = store.generation_barrier_for(owner, &attempt, paid)?;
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
    fn generation_send_interaction(&mut self, owner: &Owner, previous: Record, external_hard: Option<&AtomicBool>) -> Result<Record, GenerationError> { let _span = risunest_ir::span!("generation.generation_send_interaction");
        let now = now_millis()?;
        let keys = send_effect_unit_keys(&previous.target)?;
        let fields = GuardedFields { root: vec!["statics"], ..Default::default() };
        self.generation_commit_effect(owner, previous, SendEffect::Interaction, None, None, None, false, external_hard, false, &[], &fields, &mut |_, _, root, _| {
            let value = next_statics(root)?;
            Ok(EffectPlan::Mutations(vec![UnitMutation::Set { key: keys.statics.clone(), value },
                UnitMutation::Set { key: keys.interaction.clone(), value: json!(now) }]))
        })
    }

    pub(crate) fn generation_send_variables(&mut self, owner: &Owner, lifecycle_id: &str, plan: &PreparedVariablePlan) -> StoreResult<Status> { let _span = risunest_ir::span!("generation.generation_send_variables");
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
        let record = self.generation_commit_effect(owner, previous, SendEffect::Variables, None, None, selection, plan.last_memory.is_some(), None,
            false, &plan.prepared_inlays, &GuardedFields::of(plan), &mut |db, history, root, record| variable_mutation(db, history, Some(root), plan, &keys, record, record.fence.count).map_err(Into::into)).map_err(effect_error)?;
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
        let record = self.generation_commit_effect(owner, previous, SendEffect::Variables, Some(end), None, Some(plan.selected_preset_id.as_deref()), plan.last_memory.is_some(), None,
            false, &plan.prepared_inlays, &GuardedFields::of(plan), &mut |db, history, root, record| variable_mutation(db, history, Some(root), plan, &keys, record, record.fence.count).map_err(Into::into)).map_err(effect_error)?;
        Ok(status(&owner.ticket, &self.generation_finish_preparation_end(&owner.ticket, &record)?))
    }

    // Settles the marker when the Variables write did not store it. The absence of an effect preserves the marker.
    pub(crate) fn generation_send_memory(&mut self, owner: &Owner, lifecycle_id: &str, last_memory: Option<Option<&Value>>) -> StoreResult<Status> { let _span = risunest_ir::span!("generation.generation_send_memory");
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
        let fields = GuardedFields { conversation: vec!["lastMemory"], ..Default::default() };
        let record = self.generation_commit_effect(owner, previous, SendEffect::Memory, None, None, None, false, None, false, &[], &fields, &mut |_, history, _, _| {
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
        external_hard: Option<&AtomicBool>) -> Result<Status, GenerationError> { let _span = risunest_ir::span!("generation.generation_ensure_history_ids_inner");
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
        // TS counts the send and stamps the interaction time once, before it normalizes history IDs.
        if interaction {
            // Validate before the write, but release this view before reading the new revision.
            if let Err(status) = self.generation_admitted_snapshot(&owner.ticket, &mut previous)? { return Ok(status); }
            previous = self.generation_send_interaction(owner, previous, external_hard)?;
            if previous.phase != Phase::Running { return Ok(status(&owner.ticket, &previous)); }
        }
        let mut retries = 0;
        let (total, tail, ids, vacant, revision) = loop {
            let history = match self.generation_admitted_snapshot(&owner.ticket, &mut previous)? {
                Ok(snapshot) => snapshot.history,
                Err(status) => return Ok(status),
            };
            let (total, tail, ids) = (history.total(), tail_message_id(&history.messages), existing_history_ids(&history.messages));
            let revision = history.revision;
            // Another writer can move the revision between the two reads.
            match self.generation_vacant_rows(&previous.target, history) {
                Ok(vacant) => break (total, tail, ids, vacant, revision),
                Err(StoreError::RevisionConflict { .. }) if retries < MAX_REVISION_RETRIES => retries += 1,
                Err(error) => return Err(error.into()),
            }
        };
        let preparation = previous.preparation.as_ref().ok_or_else(|| invalid("preparation-required"))?;
        let assignments = match &preparation.normalization {
            Normalization::Pending { assignments: Some(assignments) } => assignments.clone(),
            Normalization::Pending { assignments: None } => {
                let mut assigned = ids.clone();
                assigned.insert(previous.message_id.clone());
                let assignments = vacant.iter().map(|(index, row)| Ok(IdAssignment { index: *index, original_hash: row_hash(row)?,
                    id: fresh_history_id(&mut assigned) })).collect::<StoreResult<Vec<_>>>()?;
                let tail = match assignments.last() {
                    Some(last) if last.index + 1 == total => Some(last.id.clone()),
                    _ => tail,
                };
                let mut planned = previous.clone();
                let followed = planned.joined.is_some();
                let plan = planned.preparation.as_mut().unwrap();
                if plan.mode.is_continue() || plan.reroll_attempt.is_some() {
                    // An automatic Continue takes the message that is last now.
                    if followed && plan.reroll_attempt.is_none() && plan.continued_message_id.is_some() { plan.continued_message_id = tail.clone(); }
                    plan.tail_id = tail;
                }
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
        let commit = normalization_commit(&previous, vacant, &ids, &assignments, revision, &request_id)?;
        let attempt = Attempt { request_id, expected_revision: commit.expected_revision,
            intent_digest: super::lww::commit_intent_digest(&commit)?, kind: AttemptKind::HistoryIds, edited_count: None, edited_tail: None, reroll_rows: None, joined: None, continued_hash: None, settles_memory: false, supa_memory_written: false, hypa_v2_written: false, hypa_v3_written: false, records_written: Vec::new(), reply_place: None, graph_entries: None };
        let mut issued = previous.clone();
        issued.attempt = Some(attempt.clone());
        let hold = |store: &Self| store.generation_barrier(owner, &attempt);
        // The attempt is stored with its intent, so a refusal before the reservation leaves neither.
        let journal = |tx: &Connection| replace_record_in(tx, &owner.ticket, &previous, &issued, external_hard);
        let check = || require_preparing_admission(external_hard);
        let result = self.commit_holding_inner(&commit, external_hard.is_some().then_some(&check as &dyn Fn() -> StoreResult<()>),
            Some(&journal), hold);
        drop(commit);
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

    pub(crate) fn generation_owned_preparation_snapshot(&mut self, owner: &Owner) -> StoreResult<Option<PreparationSnapshot>> { let _span = risunest_ir::span!("generation.generation_owned_preparation_snapshot");
        Ok(self.generation_owned_response_snapshot(owner)?.map(|(snapshot, _)| snapshot))
    }

    // Claim only the final primary receipt. An auxiliary request is never replayed.
    pub(crate) fn generation_claim_igp(&mut self, owner: &Owner, primary: &OutputReceipt) -> StoreResult<bool> {
        let gate = segment_gate(&owner.ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let mut previous = self.generation_record(&owner.ticket)?;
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
        let claimed = self.generation_read_followed(&owner.ticket, &mut previous, |store, record| {
            let (snapshot, fence, row, _) = store.generation_output_view(record, reroll, &GuardedFields::default())?;
            Ok((reroll_matches(record, &snapshot.conversation) && (!reroll || row.as_ref().is_some_and(|row|
                send_mode::tracks_reroll_output(&snapshot.conversation["rerollRecovery"], row))), fence))
        })?;
        if claimed != Some(true) {
            self.generation_stale(&owner.ticket, &previous)?;
            return Ok(false);
        }
        let mut next = previous.clone();
        next.execution.as_mut().unwrap().igp_claimed = true;
        self.generation_replace_record(&owner.ticket, &previous, &next)?;
        Ok(true)
    }

    pub(crate) fn generation_append_igp(&mut self, owner: &Owner, checkpoint: &Checkpoint, inlays: &[String]) -> StoreResult<Status> {
        let gate = segment_gate(&owner.ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let previous = self.generation_record(&owner.ticket)?;
        require_owner(&previous, owner)?;
        if checkpoint.sequence != primary_sequence(&previous) + 1
            || !previous.execution.as_ref().is_some_and(|run| run.igp_claimed) {
            return Err(invalid("checkpoint-sequence"));
        }
        let rows = CheckpointRows::Reply { role: MessageRole::Char, variants: Vec::new() };
        self.generation_write_checkpoint_with_variants(owner, previous, checkpoint, None, None, rows, CheckpointWrite::Strict(inlays))
    }

    // Tool calls read settings and variables without paging the conversation's messages into every request.
    pub(crate) fn generation_owned_tool_snapshot(&mut self, owner: &Owner) -> StoreResult<Option<PreparationSnapshot>> {
        Ok(self.generation_owned_response_snapshot_with_history(owner, Some(|_| false), None)?.map(|(snapshot, _)| snapshot))
    }

    pub(crate) fn generation_owned_response_snapshot(&mut self, owner: &Owner) -> StoreResult<Option<(PreparationSnapshot, u64)>> {
        self.generation_owned_response_snapshot_with_history(owner, None, None)
    }

    /// What the response is processed over. A Continue goes on from the text its first read finds.
    /// `followed` is the GUI selection the send was issued with, when the send used it.
    pub(crate) fn generation_live_response_snapshot(&mut self, owner: &Owner, followed: Option<&str>)
        -> StoreResult<Option<(PreparationSnapshot, u64)>> {
        self.generation_response_snapshot(owner, None, followed, true)
    }

    pub(crate) fn generation_owned_response_snapshot_with_history(&mut self, owner: &Owner, history_for_card: Option<fn(&Value) -> bool>,
        followed: Option<&str>) -> StoreResult<Option<(PreparationSnapshot, u64)>> {
        self.generation_response_snapshot(owner, history_for_card, followed, false)
    }

    fn generation_response_snapshot(&mut self, owner: &Owner, history_for_card: Option<fn(&Value) -> bool>,
        followed: Option<&str>, received: bool) -> StoreResult<Option<(PreparationSnapshot, u64)>> { let _span = risunest_ir::span!("generation.generation_response_snapshot");
        let gate = segment_gate(&owner.ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let previous = self.generation_record(&owner.ticket)?;
        require_owner(&previous, owner)?;
        let mut previous = self.generation_resolve_preparation(&owner.ticket, &previous)?;
        if previous.phase != Phase::Running || previous.preparing.as_ref().is_some_and(|value| value.hard_cancel || value.completion.is_some()) {
            return Ok(None);
        }
        if !previous.preparation.as_ref().is_some_and(|value| matches!(value.normalization, Normalization::Settled { .. })) {
            return Err(invalid("normalization-pending"));
        }
        let snapshot = self.generation_read_followed(&owner.ticket, &mut previous, |store, record|
            store.generation_preparation_for_record(record, history_for_card, followed))?;
        let Some(snapshot) = snapshot else {
            self.generation_stale(&owner.ticket, &previous)?;
            return Ok(None);
        };
        let last = snapshot.history.messages.last().and_then(merge::message_id);
        if let Some(next) = received.then(|| previous.streams_after(last)).flatten() {
            self.generation_replace_record(&owner.ticket, &previous, &next)?;
        } else if received && continues(&previous) && previous.checkpoint == 0 {
            if let Some(row) = snapshot.history.messages.last() {
                if !previous.keeps_text(row) {
                    self.generation_stale(&owner.ticket, &previous)?;
                    return Ok(None);
                }
                if previous.continued_hash.is_none() {
                    let mut next = previous.clone();
                    next.continued_hash = Some(follow::text_hash(row));
                    self.generation_replace_record(&owner.ticket, &previous, &next)?;
                }
            }
        }
        Ok(Some((snapshot, previous.message_time)))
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
        let mut previous = self.generation_resolve_preparation(&owner.ticket, &previous)?;
        if previous.phase != Phase::Running { return Ok(status(&owner.ticket, &previous)); }
        if !matches!(end, Some(PreparationEnd::Failed(_))) && !self.generation_keeps_place(&owner.ticket, &mut previous)? {
            return self.generation_stale(&owner.ticket, &previous);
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

    #[cfg(test)]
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
        self.generation_cancel_held(ticket, reason, closing)
    }

    /// Records the cancel unless the request has left or the send has ended. A dispatch claim takes the same gate, so
    /// no request leaves once this has recorded it.
    pub(crate) fn generation_cancel_unsent(&mut self, ticket: &Ticket, reason: CancelReason) -> StoreResult<bool> {
        let gate = segment_gate(ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let record = self.generation_record(ticket)?;
        if record.phase.terminal() || record.execution.as_ref().is_some_and(|execution| execution.dispatch_id.is_some()) { return Ok(false); }
        self.generation_cancel_held(ticket, reason, None)?;
        Ok(true)
    }

    fn generation_cancel_held(&mut self, ticket: &Ticket, reason: CancelReason, closing: Option<&(Owner, StreamClosing)>) -> StoreResult<Status> {
        let mut previous = self.generation_record(ticket)?;
        // A new document may ask to cancel before reading the status of a dead stream.
        // Settle its previous process's published output and decisions first.
        let streamed_dispatch = previous.phase == Phase::Running
            && previous.preparation.as_ref().is_some_and(|preparation| preparation.streaming)
            && previous.execution.as_ref().is_some_and(|execution| execution.dispatch_id.is_some());
        if closing.is_none() && streamed_dispatch && previous.session.as_deref() != Some(runtime_session_id()) {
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
        // A Stop can race a durable Normal decision before the owner finalizes its phase.
        if reason == CancelReason::User && previous.phase == Phase::Running
            && previous.execution.as_ref().is_some_and(|run| matches!(run.terminal, Some(TerminalDecision::Normal { .. })))
            && previous.preparation.as_ref().is_some_and(|value| value.reroll_document.is_some()) {
            let mut next = previous.clone();
            next.preparation.as_mut().unwrap().reroll_document = None;
            self.generation_replace_record(ticket, &previous, &next)?;
            previous = next;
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
            if let Some(preparation) = &mut next.preparation { preparation.reroll_document = None; }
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
                        previous = self.generation_close_output_with_effects_held(owner, previous, output, stream.variables.as_deref())?;
                    }
                }
                if previous.phase.terminal() { return Ok(status(ticket, &previous)); }
                let mut next = previous.clone();
                if let Some(execution) = next.execution.as_mut() {
                    execution.cancel = Some(reason);
                    // A claim can be durable before the live stream changes. Only the first
                    // dispatch can rely on an explicit closing without a recorded stream.
                    if streamed_dispatch || (closing.is_some() && execution.dispatch_attempts <= 1) {
                        execution.terminal = Some(TerminalDecision::Cancelled { reason });
                    }
                }
                self.generation_replace_record(ticket, &previous, &next)?;
                previous = next;
            }
            let mut previous = self.generation_resolve_attempt(ticket, &previous)?;
            if let Some((owner, stream)) = closing {
                // A second Stop may have frozen an older snapshot. Only the owner can extend the acknowledged write.
                // During a receive the Stop is recorded alone, and the owner writes the rest when it settles.
                if previous.phase == Phase::Running && previous.checkpoint == 0 && stopped_stream(&previous)
                    && previous.tool_unit_receipt().is_none() && (!stream.records().is_empty() || stream.variables.is_some())
                    && self.generation_blocking_receive()?.is_none() {
                    if &owner.ticket != ticket { return Err(invalid("stale-owner")); }
                    require_owner(&previous, owner)?;
                    previous = self.generation_commit_tool_calls(owner, previous, stream.records(), stream.variables.as_deref())?;
                }
            }
            return Ok(status(ticket, &previous));
        }
        let mut previous = self.generation_resolve_attempt(ticket, &previous)?;
        if previous.phase.terminal() { return Ok(status(ticket, &previous)); }
        if !self.generation_keeps_place(ticket, &mut previous)? { return self.generation_stale(ticket, &previous); }
        let mut next = previous.clone();
        next.phase = if previous.phase == Phase::Running && previous.session.as_deref() != Some(runtime_session_id()) { Phase::Interrupted } else { Phase::Cancelled };
        self.generation_replace_record(ticket, &previous, &next)?;
        Ok(status(ticket, &next))
    }

    pub(crate) fn generation_status(&self, ticket: &Ticket) -> StoreResult<Status> { let _span = risunest_ir::span!("generation.generation_status");
        Ok(status(ticket, &self.generation_record(ticket)?))
    }

    #[cfg(test)]
    pub(crate) fn generation_start(&mut self, ticket: &Ticket) -> StoreResult<Start> {
        self.generation_reconcile_orphans()?;
        let gate = segment_gate(ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let mut previous = self.generation_record(ticket)?;
        if previous.phase != Phase::Reserved { return Ok(Start::Existing(status(ticket, &previous))); }
        let history = self.generation_read_followed(ticket, &mut previous, |store, record| store.generation_record_history(record))?;
        let Some(history) = history else { return Ok(Start::Existing(self.generation_stale(ticket, &previous)?)) };
        let mut next = previous.clone();
        next.phase = Phase::Running;
        next.session = Some(runtime_session_id().to_owned());
        next.owner = Some(uuid::Uuid::new_v4().to_string());
        let tx = self.device_store_mut()?.transaction()?;
        let mut journal = read_journal(&tx)?.ok_or_else(|| invalid("expired-ticket"))?;
        if journal.record(ticket)? != &previous { return Err(StoreError::CommitBusy); }
        if journal.records.values().filter(|record| occupies_active_slot(record)).count() >= MAX_ACTIVE {
            return Err(invalid("active-limit"));
        }
        if journal.records.values().any(|record| (record.phase == Phase::Running
            || pending_reroll(record) && record.target.binding_authority == next.target.binding_authority)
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

    /// The receive that refuses every other commit until its last step. A plain read, since each step takes
    /// admission without waiting.
    pub(crate) fn generation_blocking_receive(&self) -> StoreResult<Option<String>> { let _span = risunest_ir::span!("generation.generation_blocking_receive");
        Ok(super::receive_batches::read_coordinator(self.device_store()?.connection())?
            .and_then(|state| state.active_producer).map(|receive| receive.nonce))
    }

    /// What another connection still holds of this store after `wait`, so that a commit would have to wait for it.
    pub(crate) fn generation_store_holder(&self, wait: Duration) -> StoreResult<Option<StoreHolder>> {
        let started = std::time::Instant::now();
        let left = || wait.saturating_sub(started.elapsed());
        if self.generation_device_held(wait)? { return Ok(Some(StoreHolder::Device)); }
        let mut admission = super::lww::AdmissionWait { deadline: left(), first_pause: Duration::from_millis(1), max_pause: Duration::from_millis(10) }.start();
        while super::lww::IntentAdmissionGuard::try_acquire(self.device_store()?.connection(), &self.connection)?.is_none() {
            if !admission.pause() { return Ok(Some(StoreHolder::Library)); }
        }
        Ok(super::has_other_writer(&self.connection, left())?.then_some(StoreHolder::Library))
    }

    /// Whether another connection still writes to the device store after `wait`.
    pub(crate) fn generation_device_held(&self, wait: Duration) -> StoreResult<bool> {
        super::has_other_writer(self.device_store()?.connection(), wait)
    }

    fn generation_device_lock(&self) -> StoreResult<Connection> {
        let path = self.device_store()?.connection().path().filter(|path| !path.is_empty()).ok_or_else(|| invalid("device-path"))?;
        let db = crate::sqlite_open::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        // A receive that stages its page holds the device store without the admission of commits.
        db.busy_timeout(Duration::from_secs(5))?;
        db.execute_batch("BEGIN IMMEDIATE").map_err(|error| StoreError::from(error).or_busy())?;
        Ok(db)
    }

    fn generation_barrier(&self, owner: &Owner, attempt: &Attempt) -> StoreResult<DeviceBarrier> {
        self.generation_barrier_for(owner, attempt, false)
    }

    fn generation_barrier_for(&self, owner: &Owner, attempt: &Attempt, paid: bool) -> StoreResult<DeviceBarrier> { let _span = risunest_ir::span!("generation.generation_barrier_for");
        let db = self.generation_device_lock()?;
        let journal = read_journal(&db)?.ok_or_else(|| invalid("expired-ticket"))?;
        let record = journal.record(&owner.ticket)?;
        require_owner(record, owner)?;
        if record.phase != Phase::Running || record.attempt.as_ref() != Some(attempt) { return Err(invalid("stale-owner")); }
        if !paid && record.preparing.as_ref().is_some_and(|value| value.hard_cancel) { return Err(invalid("preparing-invalidated")); }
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
        let mut record = self.generation_record(&owner.ticket)?;
        require_image_dispatch(&record, owner, lifecycle_id, dispatch_id)?;
        let target = &record.target.clone();
        prepared.alias.metadata = json!({ "createdAt": prepared.created_at, "charId": target.character_id, "chatId": target.conversation_id });
        let mut retries = 0;
        loop {
            check()?;
            let snapshot = self.generation_read_followed(&owner.ticket, &mut record, |store, record| {
                let (snapshot, fence) = store.generation_snapshot(&record.target, false)?;
                if !reroll_matches(record, &snapshot.conversation) { return Err(invalid("stale-target")); }
                Ok((snapshot, fence))
            })?.ok_or_else(|| invalid("stale-target"))?;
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
        let mut previous = previous.clone();
        if phase != Phase::Failed && !self.generation_keeps_place(ticket, &mut previous)? { return self.generation_stale_record(ticket, &previous); }
        let mut next = previous.clone();
        next.phase = phase;
        self.generation_replace_record(ticket, &previous, &next)?;
        Ok(next)
    }

    fn generation_resolve_attempt_after(&mut self, ticket: &Ticket, previous: &Record, known_unapplied: bool) -> StoreResult<Record> {
        match self.generation_settle_attempt(ticket, previous, known_unapplied) {
            Err(error) if unresolved::refused(&error) => self.generation_end_unresolved(ticket, &error),
            settled => settled,
        }
    }

    fn generation_settle_attempt(&mut self, ticket: &Ticket, previous: &Record, known_unapplied: bool) -> StoreResult<Record> { let _span = risunest_ir::span!("generation.generation_settle_attempt");
        let Some(attempt) = &previous.attempt else { return Ok(previous.clone()) };
        let mut known_unapplied = known_unapplied;
        // Receipts outlive a binding or library switch, so the attempt still resolves exactly; the record then ends Stale.
        let retargeted = self.lww_binding_authority()? != previous.target.binding_authority
            || self.library_identity()? != previous.target.library_identity;
        if !known_unapplied { self.lww_recover_intents()?; }
        // Removing an intent that applied nothing also clears its attempt.
        let current = self.generation_record(ticket)?;
        if current.attempt.as_ref().map(|value| &value.request_id) != Some(&attempt.request_id) { return Ok(current); }
        let receipt = read_receipt(&self.connection, &attempt.request_id)?;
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
        let retire_graph = receipt.is_some() && matches!(attempt.kind, AttemptKind::RequestPatch { graph_changed: true, .. });
        if let Some((digest, revision)) = receipt {
            if digest != attempt.intent_digest || attempt.expected_revision.checked_add(1) != Some(revision) { return Err(invalid("receipt-integrity")); }
            if pending { return Err(StoreError::CommitBusy); }
            next.committed_revision = Some(revision);
            if attempt.graph_entries.is_some() {
                next.graph_entries = attempt.graph_entries;
                if matches!(attempt.kind, AttemptKind::ToolCalls) { next.tool_variables = true; }
            }
            if matches!(attempt.kind, AttemptKind::Listener { .. } | AttemptKind::Output { .. }) {
                for key in &attempt.records_written {
                    next.output_record_receipts.insert(key.clone(), EffectReceipt {
                        request_id: attempt.request_id.clone(), digest: attempt.intent_digest.clone(), revision, request_digest: None });
                }
            }
            if matches!(attempt.kind, AttemptKind::ToolCalls | AttemptKind::Output { tool_calls: true, .. }) {
                next.listener_receipts.remove(&ListenerUnit::ToolCalls);
                next.tool_write = Some(ToolWrite::Committed(EffectReceipt {
                    request_id: attempt.request_id.clone(), digest: attempt.intent_digest.clone(), revision, request_digest: None }));
            }
            let mut joined = Joined { index: output_index(previous), count: previous.fence.count };
            let count = match &attempt.kind {
                AttemptKind::Listener { units } | AttemptKind::RequestPatch { units, .. } => {
                    // Cancellation may have reserved a rowless write while this attempt was unresolved.
                    if units.contains(&ListenerUnit::ToolCalls) { next.tool_write = None; }
                    let (receipts, request_digest) = if let AttemptKind::RequestPatch { request_digest, .. } = &attempt.kind {
                        (&mut next.request_receipts, request_digest.clone())
                    } else { (&mut next.listener_receipts, None) };
                    for unit in units {
                        receipts.insert(*unit, EffectReceipt {
                            request_id: attempt.request_id.clone(), digest: attempt.intent_digest.clone(), revision, request_digest: request_digest.clone() });
                    }
                    previous.fence.count
                }
                AttemptKind::ToolCalls => previous.fence.count,
                AttemptKind::Output { sequence, output_hash, .. } => {
                    next.checkpoint = *sequence;
                    next.output_hash = Some(output_hash.clone());
                    if let Some(execution) = next.execution.as_mut() {
                        execution.output_receipt = Some(OutputReceipt { request_id: attempt.request_id.clone(),
                            intent_digest: attempt.intent_digest.clone(), receipt_revision: revision,
                            source_sequence: *sequence, output_hash: output_hash.clone() });
                    }
                    if attempt.reply_place.is_some() { next.reply_place = attempt.reply_place.clone(); }
                    let count = match &attempt.reply_place {
                        Some(place) => place.count,
                        None if output_hash == &empty_choices_hash() => history_count_before_output(previous),
                        None => match &previous.reply_place { Some(place) => place.count, None => history_count_with_output(previous) },
                    };
                    joined = Joined { index: output_index(&next).min(count), count };
                    count
                }
                AttemptKind::HistoryIds => {
                    let preparation = next.preparation.as_mut().ok_or_else(|| invalid("preparation-required"))?;
                    preparation.normalization = Normalization::Settled {
                        receipt: Some((attempt.request_id.clone(), attempt.intent_digest.clone(), revision)),
                    };
                    preparation.normalized_at = Some(now_millis()?);
                    history_count_before_output(previous)
                }
                AttemptKind::Effect { effect } => {
                    let preparation = next.preparation.as_mut().ok_or_else(|| invalid("preparation-required"))?;
                    *preparation.effects.get_mut(*effect) = EffectState::Settled {
                        receipt: Some((attempt.request_id.clone(), attempt.intent_digest.clone(), revision)),
                    };
                    // The same receipt proves the prepared marker was stored with Variables.
                    if attempt.settles_memory { preparation.effects.memory = EffectState::Settled { receipt: None }; }
                    // The receipt proves the rows were written, whatever the target holds now.
                    if attempt.edited_count.is_some() {
                        preparation.edited_count = attempt.edited_count;
                        if preparation.tail_id.is_some() || attempt.edited_tail.is_some() { preparation.tail_id = attempt.edited_tail.clone(); }
                        preparation.reroll_rows = attempt.reroll_rows.clone();
                        // A pinned Continue goes on from the message that its own edits left last.
                        if let Some(tail) = attempt.edited_tail.as_ref().filter(|tail| preparation.continued_message_id.as_ref().is_some_and(|id| id != *tail)) {
                            preparation.continued_message_id = Some(tail.clone());
                            preparation.continues_added = preparation.reroll_attempt.is_some();
                        }
                    }
                    if let Some(place) = &attempt.joined { joined = place.clone(); }
                    if attempt.supa_memory_written { preparation.supa_memory_written = true; }
                    if attempt.hypa_v2_written { preparation.hypa_v2_written = true; }
                    if attempt.hypa_v3_written { preparation.hypa_v3_written = true; }
                    if !attempt.records_written.is_empty() { preparation.records_written = attempt.records_written.clone(); }
                    attempt.edited_count.unwrap_or_else(|| history_count_before_output(previous))
                }
            };
            next.attempt = None;
            if attempt.continued_hash.is_some() { next.continued_hash = attempt.continued_hash.clone(); }
            if previous.joined.is_some() { next.join(joined); }
            // A write can publish effects under a new receipt without changing the message.
            let may_keep_messages = matches!(&attempt.kind, AttemptKind::Output { output_hash, .. }
                if output_hash == &empty_choices_hash() || streamed_tail(previous).is_some()
                    || previous.output_hash.as_ref() == Some(output_hash));
            let unchanged = matches!(attempt.kind, AttemptKind::Effect { .. } | AttemptKind::ToolCalls) && attempt.edited_count.is_none()
                || matches!(&attempt.kind, AttemptKind::Listener { units } | AttemptKind::RequestPatch { units, .. }
                    if !units.contains(&ListenerUnit::Messages));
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
                    // Another writer changed the messages after this commit, which its receipt proves.
                    Ok((_, fence)) => {
                        for (known, current) in [(&mut next.fence.character, fence.character), (&mut next.fence.conversation, fence.conversation)] {
                            if current.as_ref().is_some_and(|unit| unit.version == attempt.request_id) { *known = current; }
                        }
                        match self.generation_followed(&next)? {
                            Some(followed) => next = followed,
                            None => next.phase = Phase::Stale,
                        }
                    }
                    Err(StoreError::Validation { .. }) => next.phase = Phase::Stale,
                    Err(error) => return Err(error),
                }
                // An output trigger that removes the reply ends the send as any other lost target does.
                if attempt.reply_place.as_ref().is_some_and(|place| place.index.is_none()) { next.phase = Phase::Stale; }
            }
        } else if pending {
            return Err(StoreError::CommitBusy);
        } else {
            if !known_unapplied && (matches!(attempt.kind, AttemptKind::Effect { .. } | AttemptKind::ToolCalls
                | AttemptKind::Listener { .. } | AttemptKind::RequestPatch { .. })
                || self.library_identity()? != previous.target.library_identity) {
                if retargeted { return if previous.phase.terminal() { Ok(previous.clone()) } else { self.generation_stale_record(ticket, previous) }; }
                return Err(invalid("receipt-missing"));
            }
            if !retargeted && !known_unapplied && matches!(attempt.kind, AttemptKind::HistoryIds) {
                match self.generation_snapshot(&previous.target, false) {
                    Ok((_, fence)) if fence == previous.fence => {}
                    Ok(_) | Err(StoreError::Validation { .. }) => return Err(invalid("receipt-missing")),
                    Err(error) => return Err(error),
                }
            }
            next.attempt = None;
            if retargeted && !next.phase.terminal() { next.phase = Phase::Stale; }
        }
        if retire_graph && next.phase == Phase::Running {
            let execution = next.execution.as_ref().ok_or_else(|| invalid("execution-evidence-lost"))?;
            let device = self.device_store_mut()?;
            let tx = device.transaction()?;
            replace_record_in(&tx, ticket, previous, &next, None)?;
            // Publish the receipt and remove only the superseded graph in the same transaction.
            let key = stream_partial_key(ticket);
            if let Some(mut partial) = read_stream_partial(&tx, &key)? {
                if partial.graph.take().is_some() { write_stream_partial(&tx, &key, &partial)?; }
            }
            tx.commit()?;
            crate::native_generation::owner::retire_request_graph(device.connection().path().unwrap_or_default(), ticket, &execution.lifecycle_id);
        } else {
            self.generation_replace_record(ticket, previous, &next)?;
        }
        Ok(next)
    }

    pub(crate) fn generation_request_patch(&mut self, owner: &Owner, patch: GenerationRequestPatch) -> StoreResult<i64> {
        self.generation_request_patch_inner(owner, patch, None)
    }

    pub(crate) fn generation_script_patch(&mut self, owner: &Owner, patch: GenerationRequestPatch,
        script: &mut GenerationScriptVariables) -> StoreResult<i64> {
        let id = patch.request_id.clone();
        let revision = self.generation_request_patch_inner(owner, patch, Some(script))?;
        // A mixed request can still own the message receipt after a newer variable write.
        if script.acknowledged.values().any(|saved| *saved == id) { return Ok(revision); }
        let (_, units, delta) = script.issued.take_if(|(issued, ..)| *issued == id).ok_or_else(|| invalid("request-patch"))?;
        for unit in units { script.acknowledged.insert(unit, id.clone()); }
        script.changes.extend(delta.changes);
        script.patched_rows.extend(delta.patched_rows);
        Ok(revision)
    }

    fn generation_request_patch_inner(&mut self, owner: &Owner, patch: GenerationRequestPatch,
        script: Option<&mut GenerationScriptVariables>) -> StoreResult<i64> {
        if owner.session != runtime_session_id() { return Err(invalid("stale-owner")); }
        if !canonical_uuid(&patch.request_id) || (patch.unit_mutations.is_empty() && patch.conversations.is_empty()) {
            return Err(invalid("request-patch"));
        }
        let ticket = &owner.ticket;
        let gate = segment_gate(ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let mut previous = self.generation_record(ticket)?;
        require_owner(&previous, owner)?;
        if patch.character_id != previous.target.character_id || patch.conversation_id != previous.target.conversation_id {
            return Err(invalid("stale-target"));
        }
        if let Some(attempt) = &previous.attempt {
            if !matches!(attempt.kind, AttemptKind::RequestPatch { .. }) { return Err(StoreError::CommitBusy); }
            previous = self.generation_resolve_attempt(ticket, &previous).map_err(request_patch_resolution_error)?;
        }
        if pending_dispatch(&previous).is_none() { return Err(invalid("execution-closed")); }
        // Dispatch pinned the continued ID under the history fence checked below.
        if script.is_some() && !previous.preparation.as_ref().is_some_and(|p| p.streaming && (p.mode.is_ordinary()
            || p.mode.is_continue() && p.continued_message_id.is_some()
                && (previous.joined.is_some() || output_index(&previous) == previous.fence.count - 1))) {
            return Err(invalid("request-patch"));
        }
        if !owns_target(&previous, &self.library_identity()?, self.lww_binding_authority()?) {
            return Err(invalid("stale-target"));
        }
        let mut commit = WorkingSetCommit {
            request_id: Some(patch.request_id), expected_revision: patch.expected_revision,
            binding_authority: Some(previous.target.binding_authority),
            unit_mutations: (!patch.unit_mutations.is_empty()).then_some(patch.unit_mutations),
            conversations: (!patch.conversations.is_empty()).then_some(patch.conversations),
            ..Default::default()
        };
        // A lost acknowledgement must resolve before testing the revision the write itself advanced.
        if let Some(revision) = self.generation_request_patch_replay(&previous, &commit)? { return Ok(revision); }
        if !self.generation_keeps_place(ticket, &mut previous)? {
            self.generation_stale(ticket, &previous)?;
            return Err(invalid("stale-target"));
        }
        let mut delta = ScriptDelta::default();
        let prepared = self.generation_history_on_lease(&previous.target, |store, lease| {
            let mut snapshot = match store.generation_fields_at_lease(&previous.target, &[], &["scriptstate"], lease) {
                Ok((snapshot, fence)) if fence == previous.fence && reroll_matches(&previous, &snapshot.conversation) => snapshot,
                Ok(_) | Err(StoreError::Validation { .. }) => return Ok(None),
                Err(error) => return Err(error),
            };
            if snapshot.revision != commit.expected_revision {
                return Err(StoreError::RevisionConflict { expected: commit.expected_revision, actual: snapshot.revision });
            }
            let (db, _) = store.read_view(lease)?;
            let request_patch::Validated { mut units, changed_tail, graph_changed } = request_patch::validate(db, &previous.target, &commit,
                &snapshot.conversation, previous.fence.count, if continues(&previous) { output_index(&previous) } else { previous.fence.count - 1 },
                script.is_some().then_some(&mut delta))?;
            if let Some((range, at, tail)) = changed_tail.as_ref().filter(|_| script.is_some() && continues(&previous)) {
                // A patch to an earlier row can also refresh its selected variant on the reserved tail.
                let Some(ConversationMutation::ReplaceRange { messages, .. }) = commit.conversations.as_ref().and_then(|edits| edits.get(*range))
                    else { return Err(invalid("request-patch")); };
                let (Some(old), Some(new)) = (tail.as_object(), messages.get(*at).and_then(Value::as_object))
                    else { return Err(invalid("request-patch")); };
                if old.len() != new.len() || old.iter().any(|(key, value)| key != "responseVariants" && new.get(key) != Some(value)) {
                    return Err(invalid("request-patch"));
                }
            }
            let Some((range, at, tail)) = changed_tail.filter(|_| units.contains(&ListenerUnit::Messages) && continues(&previous)
                && previous.preparation.as_ref().is_some_and(|value| value.reroll_attempt.is_some()))
            else { return Ok(Some((units, None, graph_changed))); };

            let index = output_index(&previous);
            let id = previous.preparation.as_ref().and_then(|value| value.continued_message_id.as_deref());
            if previous.joined.is_none() && index != previous.fence.count - 1 || id != tail["chatId"].as_str()
                || !previous.rerolls(&snapshot.conversation["rerollRecovery"], &tail) {
                return Ok(None);
            }
            // Preserve the caller's exact intent before canonicalizing the row and adding the native mirror.
            let request_digest = super::lww::commit_intent_digest(&commit)?;
            let Some(ConversationMutation::ReplaceRange { messages, .. }) = commit.conversations.as_mut().and_then(|edits| edits.get_mut(range))
                else { return Err(invalid("request-patch")); };
            let next = messages.get_mut(at).ok_or_else(|| invalid("request-patch"))?;
            let keys = send_effect_unit_keys(&previous.target)?;
            let recovery = reroll_mutation(db, &previous, &mut snapshot.conversation, &keys, next, index, Some(&tail))?;
            commit.unit_mutations.get_or_insert_with(Vec::new).push(recovery);
            units.insert(ListenerUnit::Reroll);
            Ok(Some((units, Some(request_digest), graph_changed)))
        })?;
        let Some((units, request_digest, graph_changed)) = prepared else {
            self.generation_stale(ticket, &previous)?;
            return Err(invalid("stale-target"));
        };
        if let Some(script) = script {
            script.issued = Some((commit.request_id.clone().ok_or_else(|| invalid("request-id"))?, units.clone(), delta));
        }
        self.generation_commit_request_patch(owner, previous, commit, units, request_digest, graph_changed)
    }

    #[cfg(test)]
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
        let mut previous = self.generation_resolve_preparation(&owner.ticket, &previous)?;
        if previous.phase.terminal() { return Ok(status(&owner.ticket, &previous)); }
        if !cancelled && !preparation_ready(&previous) { return Err(invalid("preparation-pending")); }
        let kept = self.generation_keeps_place(&owner.ticket, &mut previous)?;
        let mut next = previous.clone();
        next.phase = if !kept { Phase::Stale } else if cancelled { Phase::Cancelled } else { Phase::Completed };
        self.generation_replace_record(&owner.ticket, &previous, &next)?;
        Ok(status(&owner.ticket, &next))
    }

    // An owner lost in this process settles by the foreign-recovery rule: an issued request without a decision is Interrupted.
    pub(crate) fn generation_settle_lost(&mut self, owner: &Owner) -> StoreResult<Status> {
        self.generation_settle_lost_with_tools(owner, &[])
    }

    pub(crate) fn generation_settle_lost_with_tools(&mut self, owner: &Owner, records: &[(String, Value)]) -> StoreResult<Status> {
        self.generation_settle_lost_tool_effects(owner, records, None)
    }

    pub(crate) fn generation_settle_lost_tool_effects(&mut self, owner: &Owner, records: &[(String, Value)],
        variables: Option<&PreparedVariablePlan>) -> StoreResult<Status> {
        let gate = segment_gate(&owner.ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let previous = self.generation_record(&owner.ticket)?;
        require_owner(&previous, owner)?;
        if previous.execution.is_none() { return Err(invalid("execution-evidence-lost")); }
        let mut previous = self.generation_resolve_attempt(&owner.ticket, &previous)?;
        if previous.phase == Phase::Running && (!records.is_empty() || variables.is_some())
            && (lost_tool_dispatch(&previous) || stopped_stream(&previous) || matches!(previous.tool_write, Some(ToolWrite::Pending))) {
            if stream_partial_execution(&previous).is_some() {
                previous = self.generation_recover_stream_partial(&owner.ticket, previous, records, variables)?;
            }
            if previous.phase == Phase::Running && (previous.checkpoint == 0 || stopped_stream(&previous)) {
                previous = self.generation_commit_tool_calls(owner, previous, records, variables)?;
            }
        }
        Ok(status(&owner.ticket, &self.generation_finalize_execution(&owner.ticket, &previous, Settlement::Recovery { foreign: true })?))
    }

    // Verify the effects stored so far. A preparation still has effects to come, and an ended send may have skipped some.
    pub(crate) fn generation_effects_evidence(&self, ticket: &Ticket) -> StoreResult<Option<EffectsEvidence>> { let _span = risunest_ir::span!("generation.generation_effects_evidence");
        let record = self.generation_projection_record(ticket)?;
        let open = record.attempt.is_some() || record.phase == Phase::Running && matches!(record.tool_write, Some(ToolWrite::Pending));
        if open && !self.generation_given_up(ticket)? { return Ok(None); }
        let read = self.connection.unchecked_transaction()?;
        if super::active_generation(&read)? != record.target.library_identity { return Ok(None); }
        let mut evidence = EffectsEvidence { affected_unit_keys: Vec::new(), receipts: Vec::new() };
        let Some(preparation) = &record.preparation else { return Ok(Some(evidence)); };
        let keys = send_effect_unit_keys(&record.target)?;
        if let Some(receipt) = record.execution.as_ref().and_then(|execution| execution.output_receipt.as_ref()).filter(|value| value.empty_choices()) {
            if !matches!(self.generation_output_receipt(&record, record.checkpoint, &receipt.output_hash)?, ReceiptCheck::Verified(_)) {
                return Ok(None);
            }
            evidence.receipts.push(EffectReceipt { request_id: receipt.request_id.clone(), digest: receipt.intent_digest.clone(), revision: receipt.receipt_revision, request_digest: None });
        } else if record.checkpoint != 0 && preparation.reroll_attempt.is_some() {
            // Adoption must refresh the same reroll recovery the wrapper owns.
            evidence.affected_unit_keys.push(keys.reroll_recovery.as_str().to_owned());
        }
        let verified = |request_id: &String, hash: &String, revision: i64| -> StoreResult<bool> {
            if !canonical_uuid(request_id) || !digest(hash) || revision <= record.target.expected_revision {
                return Err(invalid("effect-receipt-integrity"));
            }
            receipt_matches(&read, request_id, hash, revision)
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
                // Nothing was written: a write in progress has its frozen attempt.
                EffectState::Pending => continue,
            };
            let Some((request_id, digest, revision)) = receipt else { continue };
            if !verified(request_id, digest, *revision)? { return Ok(None); }
            evidence.receipts.push(EffectReceipt { request_id: request_id.clone(), digest: digest.clone(), revision: *revision, request_digest: None });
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
        for (unit, receipt) in record.listener_receipts.iter().chain(&record.request_receipts) {
            if !evidence.receipts.contains(receipt) {
                if !verified(&receipt.request_id, &receipt.digest, receipt.revision)? { return Ok(None); }
                evidence.receipts.push(receipt.clone());
            }
            let key = match unit {
                ListenerUnit::Variables => &keys.variables,
                ListenerUnit::Messages => &keys.messages,
                ListenerUnit::Reroll => &keys.reroll_recovery,
                ListenerUnit::ToolCalls => &keys.tool_calls,
            };
            if !evidence.affected_unit_keys.iter().any(|affected| affected == key.as_str()) {
                evidence.affected_unit_keys.push(key.as_str().to_owned());
            }
        }
        if record.tool_variables && record.tool_receipt().is_some() && !evidence.affected_unit_keys.iter().any(|key| key == keys.variables.as_str()) {
            evidence.affected_unit_keys.push(keys.variables.as_str().to_owned());
        }
        for (key, receipt) in &record.output_record_receipts {
            if !evidence.receipts.contains(receipt) {
                if !verified(&receipt.request_id, &receipt.digest, receipt.revision)? { return Ok(None); }
                // The latest output receipt travels separately.
                if !record.execution.as_ref().and_then(|e| e.output_receipt.as_ref()).is_some_and(|output| output.request_id == receipt.request_id) {
                    evidence.receipts.push(receipt.clone());
                }
            }
            if !evidence.affected_unit_keys.contains(key) { evidence.affected_unit_keys.push(key.clone()); }
        }
        Ok(Some(evidence))
    }

    // The record unit keys a reserved send may write, which the page's guard holds beside its target.
    pub(crate) fn generation_record_units(&self, ticket: &Ticket) -> StoreResult<Vec<String>> { let _span = risunest_ir::span!("generation.generation_record_units");
        Ok(self.generation_record(ticket)?.preparation.map(|preparation| preparation.record_units).unwrap_or_default())
    }

    pub(crate) fn generation_output_record_units(&self, ticket: &Ticket) -> StoreResult<Vec<String>> {
        Ok(self.generation_record(ticket)?.preparation.map(|preparation| preparation.output_record_units).unwrap_or_default())
    }

    // Read-only origin, including terminal records retained for receipt adoption.
    pub(crate) fn generation_target(&self, ticket: &Ticket) -> StoreResult<Target> {
        Ok(self.generation_projection_record(ticket)?.target)
    }

    /// The sends for which `has_protected_target` protects the character.
    pub(crate) fn generation_tickets_protecting(&self, character_id: &str) -> StoreResult<Vec<Ticket>> {
        let Some(journal) = read_owned_journal(self.device_store()?.connection(), MAX_PROTECTION_JOURNAL_BYTES)? else { return Ok(Vec::new()) };
        let (library_identity, authority) = (self.library_identity()?, self.lww_binding_authority()?);
        Ok(journal.records.iter()
            .filter(|(_, record)| owns_target(record, &library_identity, authority) && record.target.character_id == character_id)
            .map(|(sequence, _)| Ticket { epoch: journal.epoch.clone(), sequence: (*sequence).into() }).collect())
    }

    // Read-only: reserved, running and unresolved records within the journal's own bounds.
    pub(crate) fn generation_active(&self) -> StoreResult<Vec<ActiveGeneration>> {
        let Some(journal) = read_owned_journal(self.device_store()?.connection(), MAX_PROTECTION_JOURNAL_BYTES)? else { return Ok(Vec::new()) };
        validate_protection_journal(&journal)?;
        Ok(journal.records.iter().filter(|(_, record)| record.phase == Phase::Reserved || occupies_active_slot(record))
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
                AttemptKind::Effect { .. } | AttemptKind::ToolCalls | AttemptKind::Listener { .. } | AttemptKind::RequestPatch { .. } => Ok(true),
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
        let tx = self.device_store.as_mut().map_err(|error| error.clone())?.transaction()?;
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

    /// Recovers a record of this process that no job goes on with, as the next process would.
    pub(crate) fn generation_recover_ownerless(&mut self, ticket: &Ticket) -> StoreResult<Status> {
        let gate = segment_gate(ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let previous = self.generation_record(ticket)?;
        let recovered = self.generation_recover_ended(ticket, &previous);
        if recovered.is_err() {
            // Its commit is not set aside any more, so every later look tries again, as for a record of an ended process.
            let previous = self.generation_record(ticket)?;
            if previous.session.as_deref() == Some(runtime_session_id()) {
                let mut next = previous.clone();
                next.session = Some(uuid::Uuid::new_v4().to_string());
                self.generation_replace_record(ticket, &previous, &next)?;
            }
        }
        recovered
    }

    fn generation_recover_held(&mut self, ticket: &Ticket, previous: &Record) -> StoreResult<Status> {
        if previous.session.as_deref() == Some(runtime_session_id()) { return self.generation_recover_record(ticket, previous, false); }
        self.generation_recover_ended(ticket, previous)
    }

    fn generation_recover_ended(&mut self, ticket: &Ticket, previous: &Record) -> StoreResult<Status> {
        let previous = self.generation_retry_set_aside(ticket, previous)?;
        match self.generation_recover_record(ticket, &previous, true) {
            Err(error) if unresolved::unresolvable(&error) => Ok(status(ticket, &self.generation_end_unresolved(ticket, &error)?)),
            Err(error) if previous.attempt.is_none() => {
                // The saved text stays for the next look, so no other write has to wait for the commit that could not store it.
                if let Some(attempt) = self.generation_record(ticket)?.attempt { self.lww_delete_unapplied(&attempt.request_id)?; }
                Err(error)
            }
            recovered => recovered,
        }
    }

    // `foreign` is a record that no owner goes on with.
    fn generation_recover_record(&mut self, ticket: &Ticket, previous: &Record, foreign: bool) -> StoreResult<Status> {
        let mut previous = self.generation_resolve_preparation(ticket, previous)?;
        if previous.phase == Phase::Running && previous.preparing.is_some() && foreign {
            return Ok(status(ticket, &self.generation_finish_preparing_record(ticket, &previous, true)?));
        }
        if previous.phase == Phase::Running && previous.execution.is_some() {
            if foreign && (rowless_dispatch(&previous).is_some() || awaits_choices(&previous)) {
                previous = self.generation_recover_stream_partial(ticket, previous, &[], None)?;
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
    // A recorded end closed this output before its text could be written.
    fn generation_recover_stream_partial(&mut self, ticket: &Ticket, previous: Record, records: &[(String, Value)],
        variables: Option<&PreparedVariablePlan>) -> StoreResult<Record> {
        let first = previous.execution.as_ref().filter(|_| awaits_choices(&previous)).and_then(|run| run.output_receipt.clone());
        let Some(mut partial) = read_stream_partial(self.device_store()?.connection(), &stream_partial_key(ticket))?
            .filter(|partial| previous.checkpoint == 0 || first.is_some() && partial.choices.is_some()) else {
            return Ok(previous);
        };
        let owner = Owner { ticket: ticket.clone(),
            session: previous.session.clone().ok_or_else(|| invalid("stale-owner"))?,
            token: previous.owner.clone().ok_or_else(|| invalid("stale-owner"))?,
        };
        if !records.is_empty() { partial.info.to_mut().tool_calls = records.to_vec(); }
        let saved = partial.graph.map(StreamGraph::into_plan);
        let (role, variants) = partial.choices.map_or((MessageRole::Char, Vec::new()), |choices| (choices.role, choices.variants.into_owned()));
        let stored = first.is_some();
        let rows = match first {
            Some(first) => CheckpointRows::FinalChoices { first, role, variants },
            None => CheckpointRows::Reply { role, variants },
        };
        let checkpoint = Checkpoint { sequence: previous.checkpoint + 1, text: partial.text.into_owned() };
        let closing = previous.execution.as_ref().is_some_and(|run| run.cancel.is_some() || run.terminal.is_some());
        // An end before any text stores no row, as it does in the process that sent the request.
        if closing && checkpoint.text.is_empty() { return Ok(previous); }
        match self.generation_write_checkpoint_with_variants(&owner, previous, &checkpoint, variables.or(saved.as_ref()), Some(partial.info.as_ref()),
            rows, CheckpointWrite::Partial { closing, prepared_inlays: partial.prepared_inlays.as_deref().unwrap_or_default() }) {
            Err(StoreError::Validation { .. }) if closing || stored => {}
            written => { written?; }
        }
        self.generation_record(ticket)
    }

    pub(crate) fn generation_execution(&self, ticket: &Ticket) -> StoreResult<Option<Execution>> {
        Ok(self.generation_record(ticket)?.execution)
    }

    #[cfg(test)]
    pub(crate) fn generation_claim_dispatch(&mut self, owner: &Owner, lifecycle_id: &str) -> StoreResult<DispatchClaim> {
        self.generation_claim_attempt(owner, lifecycle_id, AttemptClaim::First, None, None)
    }

    #[cfg(test)]
    pub(crate) fn generation_claim_target(&mut self, owner: &Owner, lifecycle_id: &str, previous: Option<&str>,
        streaming: bool, batch: bool) -> StoreResult<DispatchClaim> {
        self.generation_claim_target_with_card(owner, lifecycle_id, previous, streaming, batch, |_| false).map(|(claim, _)| claim)
    }

    // Pin delivery in the same replacement as the dispatch. A fallback is a retry of the last acknowledged request.
    // `check` sees only the card's `triggerscript`.
    pub(crate) fn generation_claim_target_with_card(&mut self, owner: &Owner, lifecycle_id: &str, previous: Option<&str>,
        streaming: bool, batch: bool, check: fn(&Value) -> bool) -> StoreResult<(DispatchClaim, bool)> {
        let claim = previous.map_or(AttemptClaim::First, AttemptClaim::Retry);
        let mut matched = false;
        let claim = self.generation_claim_attempt(owner, lifecycle_id, claim, Some((streaming, batch)), Some(&mut |card| matched = check(card)))?;
        Ok((claim, matched))
    }

    // A plugin chooses its delivery when it replies. Opening the stream does not issue another request.
    pub(crate) fn generation_mark_stream(&mut self, owner: &Owner, lifecycle_id: &str, dispatch_id: &str) -> StoreResult<bool> {
        let opened = self.generation_claim_attempt(owner, lifecycle_id, AttemptClaim::OpenStream(dispatch_id), Some((true, false)), None)?;
        Ok(matches!(opened, DispatchClaim::Issued { .. }))
    }

    // The failed dispatch is the compare operand. A repeated or unacknowledged claim cannot issue another attempt.
    pub(crate) fn generation_claim_retry(&mut self, owner: &Owner, lifecycle_id: &str, failed_dispatch_id: &str) -> StoreResult<DispatchClaim> {
        self.generation_claim_attempt(owner, lifecycle_id, AttemptClaim::Retry(failed_dispatch_id), None, None)
    }

    // A tool round's follow-up request inside the attempt of `dispatch_id`, which is the compare operand: it neither
    // counts as an attempt nor needs the attempt to be without output.
    pub(crate) fn generation_claim_follow_up(&mut self, owner: &Owner, lifecycle_id: &str, dispatch_id: &str) -> StoreResult<DispatchClaim> {
        self.generation_claim_attempt(owner, lifecycle_id, AttemptClaim::FollowUp(dispatch_id), None, None)
    }

    fn generation_claim_attempt(&mut self, owner: &Owner, lifecycle_id: &str, claim: AttemptClaim<'_>,
        delivery: Option<(bool, bool)>, inspect: Option<&mut dyn FnMut(&Value)>) -> StoreResult<DispatchClaim> {
        let retry_of = match claim {
            AttemptClaim::First => None,
            AttemptClaim::Retry(id) | AttemptClaim::FollowUp(id) | AttemptClaim::OpenStream(id) => Some(id),
        };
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
        if previous.preparation.as_ref().is_some_and(|value| value.plugin_stream_opened) {
            return Err(invalid("retry-output-offered"));
        }
        if matches!(claim, AttemptClaim::Retry(_) | AttemptClaim::OpenStream(_)) {
            let partial = previous.preparation.as_ref().is_some_and(|p| p.streaming) && self.device_store()?.connection().query_row(
                "SELECT EXISTS(SELECT 1 FROM device_settings WHERE key=?1)", [stream_partial_key(&owner.ticket)], |row| row.get::<_, bool>(0))?;
            if partial || previous.attempt.as_ref().is_some_and(|attempt| !matches!(attempt.kind, AttemptKind::RequestPatch { .. }))
                || previous.checkpoint != 0 || previous.output_hash.is_some() || execution.output_receipt.is_some()
                || !previous.listener_receipts.is_empty() || !previous.output_record_receipts.is_empty() {
                return Err(invalid("retry-output-offered"));
            }
        }
        let mut previous = self.generation_resolve_attempt(&owner.ticket, &previous)?;
        let execution = previous.execution.as_ref().ok_or_else(|| invalid("execution-evidence-lost"))?;
        if previous.phase != Phase::Running || execution.cancel.is_some() || execution.terminal.is_some() {
            return Ok(DispatchClaim::Refused(status(&owner.ticket, &previous)));
        }
        if !previous.preparation.as_ref().is_some_and(|value| value.ready && matches!(value.normalization, Normalization::Settled { .. })) {
            return Err(invalid("preparation-pending"));
        }
        if [SendEffect::Interaction, SendEffect::Variables, SendEffect::Memory].into_iter().any(|effect| !effect_settled(&previous, effect)) { return Err(invalid("effects-pending")); }
        let fields = GuardedFields { character: inspect.iter().map(|_| "triggerscript").collect(), ..Default::default() };
        let view = self.generation_read_followed(&owner.ticket, &mut previous, |store, record| {
            let (current, fence, row, _) = store.generation_output_view(record, continues(record), &fields)?;
            if fence == record.fence && !reroll_matches(record, &current.conversation) { return Err(invalid("stale-target")); }
            Ok(((current, row), fence))
        })?;
        let continued_message_id = match view {
            Some((current, row)) => {
                let pinned = previous.preparation.as_ref().and_then(|preparation| preparation.continued_message_id.as_deref());
                let actual = row.as_ref().and_then(|row| row["chatId"].as_str()).filter(|id| !id.is_empty() && id.len() <= 512);
                let may_stream = previous.preparation.as_ref().is_some_and(|p| p.streaming) || delivery.is_some_and(|(streaming, _)| streaming);
                if continues(&previous) && may_stream && actual.is_none()
                    || pinned.is_some_and(|id| actual != Some(id))
                    || (continues(&previous) && previous.preparation.as_ref().is_some_and(|p| p.reroll_attempt.is_some())
                        && !row.as_ref().is_some_and(|row| previous.rerolls(&current.conversation["rerollRecovery"], row))) {
                    return Ok(DispatchClaim::Refused(self.generation_stale(&owner.ticket, &previous)?));
                }
                if let Some(inspect) = inspect { inspect(&current.character); }
                actual.map(str::to_owned)
            }
            None => return Ok(DispatchClaim::Refused(self.generation_stale(&owner.ticket, &previous)?)),
        };
        let mut next = previous.clone();
        // The response to this request goes on from the message as it is then.
        next.continued_hash = None;
        if let Some(preparation) = next.preparation.as_mut() {
            preparation.continued_message_id = continued_message_id;
            preparation.stream_preference = None;
            preparation.plugin_stream_opened = matches!(claim, AttemptClaim::OpenStream(_));
            if let Some((streaming, batch)) = delivery {
                preparation.streaming = streaming;
                preparation.anthropic_batch = batch;
            }
        }
        let dispatch_id = match claim {
            AttemptClaim::OpenStream(id) => id.to_owned(),
            _ => uuid::Uuid::new_v4().to_string(),
        };
        if let Some(execution) = next.execution.as_mut() {
            // A journal written before attempt counts were recorded already issued its first dispatch.
            execution.dispatch_attempts = match claim {
                AttemptClaim::Retry(_) => execution.dispatch_attempts.max(1).checked_add(1).ok_or_else(|| invalid("dispatch-attempts"))?,
                AttemptClaim::FollowUp(_) | AttemptClaim::OpenStream(_) => execution.dispatch_attempts.max(1),
                AttemptClaim::First => 1,
            };
            execution.dispatch_id = Some(dispatch_id.clone());
        }
        self.generation_replace_record(&owner.ticket, &previous, &next)?;
        Ok(DispatchClaim::Issued { dispatch_id, status: status(&owner.ticket, &next) })
    }

    // Reserve the records and their attempt together, so a restart
    // can settle the exact write without issuing another tool call or manufacturing an output receipt.
    fn generation_commit_tool_calls(&mut self, owner: &Owner, previous: Record, records: &[(String, Value)],
        variables: Option<&PreparedVariablePlan>) -> StoreResult<Record> {
        let device = self.device_store()?.connection();
        let variables = variables.filter(|plan| !previous.applied_tool_graph() && !retired_graph(device, &owner.ticket, &previous, plan));
        let fields = variables.map(GuardedFields::of).unwrap_or_default().with_tool_calls(records);
        self.generation_commit_rowless(owner, previous, false, &fields, variables.map(merge::graph_entries), |store, record, mut snapshot, _, _| {
            let mut mutations = Vec::new();
            if let Some(plan) = variables {
                let target = &record.target;
                let keys = send_effect_unit_keys(target)?;
                if let Some(written) = record.graph_entries {
                    // An in-flight writeMemory may extend the graph after Stop. The stored entries are the store's now,
                    // where others can change or remove them, so only the added ones join it.
                    let [(name, value)] = plan.assignments.as_slice() else { return Err(invalid("tool-variables")); };
                    let key = format!("${name}");
                    let state = &mut snapshot.conversation["scriptstate"];
                    let newer = || Ok(match plan.written_at.get(name) {
                        Some(at) => *at >= unit_written_at(&store.connection, &keys.variables)?,
                        None => false,
                    });
                    if let Some(graph) = merge::extended_graph(value, written, state.get(&key), newer)? {
                        if !state.is_object() { *state = json!({}); }
                        state[key] = graph;
                        mutations.push(UnitMutation::Set { key: keys.variables, value: state.take() });
                    }
                } else {
                    match variable_mutation(&store.connection, &snapshot, None, plan, &keys, record, record.fence.count)? {
                        EffectPlan::Settled => {}
                        EffectPlan::Mutations(units) => mutations.extend(units),
                        EffectPlan::Stale => return Ok(None),
                        EffectPlan::Edits { .. } => return Err(invalid("tool-variables")),
                    }
                }
            }
            if !records.is_empty() {
                let mutation = tool_calls_mutation(&send_effect_unit_keys(&record.target)?, &snapshot, records);
                if record.tool_unit_receipt().is_none() || !mutations.is_empty()
                    || !matches!(&mutation, UnitMutation::Set { value, .. } if value == &snapshot.conversation["toolCalls"]) {
                    mutations.push(mutation);
                }
            }
            Ok(Some((AttemptKind::ToolCalls, mutations, None)))
        })
    }

    // A renderer can lose the reply to its commit. Both this ticket and the library must prove the same write.
    fn generation_request_patch_replay(&self, previous: &Record, commit: &WorkingSetCommit) -> StoreResult<Option<i64>> {
        let id = commit.request_id.as_deref().ok_or_else(|| invalid("request-id"))?;
        let saved = previous.request_receipts.values().find(|receipt| receipt.request_id == id);
        match (saved, read_receipt(&self.connection, id)?) {
            (None, None) => Ok(None),
            (Some(saved), Some((digest, revision))) if saved.revision == revision && saved.digest == digest
                && commit.expected_revision.checked_add(1) == Some(revision)
                && super::lww::commit_intent_digest(commit)? == saved.request_digest.as_ref().unwrap_or(&digest).as_str() => Ok(Some(revision)),
            _ => Err(invalid("receipt-integrity")),
        }
    }

    fn generation_commit_request_patch(&mut self, owner: &Owner, previous: Record, commit: WorkingSetCommit,
        units: BTreeSet<ListenerUnit>, request_digest: Option<String>, graph_changed: bool) -> StoreResult<i64> {
        let kind = AttemptKind::RequestPatch { units, request_digest, graph_changed };
        let (resolved, failure) = self.generation_issue_rowless(owner, &previous, &commit, kind, None)
            .map_err(request_patch_resolution_error)?;
        let id = commit.request_id.as_deref().ok_or_else(|| invalid("request-id"))?;
        resolved.request_receipts.values().find(|receipt| receipt.request_id == id).map(|receipt| receipt.revision)
            .ok_or_else(|| failure.unwrap_or_else(|| invalid("receipt-missing")))
    }

    // Keep a refusal of the write distinct from an error resolving a possibly committed attempt.
    fn generation_issue_rowless(&mut self, owner: &Owner, previous: &Record, commit: &WorkingSetCommit, kind: AttemptKind, graph_entries: Option<usize>)
        -> StoreResult<(Record, Option<StoreError>)> {
        let request_id = commit.request_id.clone().ok_or_else(|| invalid("request-id"))?;
        let records_written = if matches!(kind, AttemptKind::Listener { .. }) {
            commit.unit_mutations.iter().flatten().map(|unit| unit.key().as_str())
                .filter(|key| record_unit(key, &previous.target).is_some()).map(str::to_owned).collect()
        } else { Vec::new() };
        let attempt = Attempt { request_id, intent_digest: super::lww::commit_intent_digest(commit)?,
            kind, expected_revision: commit.expected_revision, edited_count: None, edited_tail: None, reroll_rows: None, joined: None,
            continued_hash: previous.continued_text_in(commit),
            settles_memory: false, supa_memory_written: false, hypa_v2_written: false, hypa_v3_written: false, records_written, reply_place: None, graph_entries };
        let mut issued = previous.clone();
        issued.attempt = Some(attempt.clone());
        let journal = |tx: &Connection| replace_record_in(tx, &owner.ticket, previous, &issued, None);
        self.waiting_for_admission(|store| {
            let result = store.commit_holding_inner(commit, None, Some(&journal), |store| store.generation_barrier(owner, &attempt));
            let resolved = store.generation_resolve_attempt(&owner.ticket, &issued)?;
            Ok((resolved, result.err()))
        })
    }

    // Only an unapplied revision conflict can retry these owner-prepared writes.
    fn generation_commit_rowless(&mut self, owner: &Owner, mut previous: Record, read_tail: bool, fields: &GuardedFields, graph_entries: Option<usize>,
        prepare: impl Fn(&Self, &Record, StoredHistory, Option<Value>, Option<&Value>) -> StoreResult<Option<RowlessWrite>>)
        -> StoreResult<Record> {
        let mut retries = 0;
        loop {
            let Some((snapshot, tail, root)) = self.generation_fenced_output_view(&owner.ticket, &mut previous, read_tail, fields)?
                else { return self.generation_stale_record(&owner.ticket, &previous) };
            let revision = snapshot.revision;
            let Some((kind, units, messages)) = prepare(self, &previous, snapshot, tail, root.as_ref())? else {
                return self.generation_stale_record(&owner.ticket, &previous);
            };
            if units.is_empty() && messages.as_ref().is_none_or(Vec::is_empty) && !matches!(&kind, AttemptKind::Listener { units } if !units.is_empty()) {
                if !matches!(previous.tool_write, Some(ToolWrite::Pending)) { return Ok(previous); }
                let mut settled = previous.clone();
                settled.tool_write = None;
                self.generation_replace_record(&owner.ticket, &previous, &settled)?;
                return Ok(settled);
            }
            let request_id = uuid::Uuid::new_v4().to_string();
            let commit = WorkingSetCommit { expected_revision: revision, request_id: Some(request_id.clone()),
                binding_authority: Some(previous.target.binding_authority), unit_mutations: (!units.is_empty()).then_some(units),
                conversations: messages, ..Default::default() };
            let (resolved, failure) = self.generation_issue_rowless(owner, &previous, &commit, kind, graph_entries)?;
            if resolved.phase != Phase::Running || resolved.tool_receipt().into_iter().chain(resolved.listener_receipts.values())
                .chain(resolved.output_record_receipts.values())
                .any(|receipt| receipt.request_id == request_id) { return Ok(resolved); }
            match failure {
                Some(StoreError::RevisionConflict { .. }) if retries < MAX_REVISION_RETRIES => { retries += 1; previous = resolved; }
                Some(error) => return Err(error),
                None => return Err(invalid("receipt-missing")),
            }
        }
    }

    // The first persisted decision is final. It is durable before attempt resolution so recovery can finish it.
    pub(crate) fn generation_settle_owned(&mut self, owner: &Owner, decision: TerminalDecision) -> StoreResult<Status> {
        self.generation_settle_owned_with_tools(owner, decision, &[])
    }

    pub(crate) fn generation_settle_owned_with_tools(&mut self, owner: &Owner, decision: TerminalDecision,
        records: &[(String, Value)]) -> StoreResult<Status> {
        self.generation_settle_tool_effects(owner, decision, records, None)
    }

    pub(crate) fn generation_settle_tool_effects(&mut self, owner: &Owner, decision: TerminalDecision,
        records: &[(String, Value)], variables: Option<&PreparedVariablePlan>) -> StoreResult<Status> {
        self.generation_settle_owned_with_output(owner, decision, false, None, records, variables)
    }

    pub(crate) fn generation_settle_stream_owned(&mut self, owner: &Owner, decision: TerminalDecision,
        closing: Option<&ClosingOutput>) -> StoreResult<Status> {
        self.generation_settle_stream_owned_with_tools(owner, decision, closing, &[])
    }

    pub(crate) fn generation_settle_stream_owned_with_tools(&mut self, owner: &Owner, decision: TerminalDecision,
        closing: Option<&ClosingOutput>, records: &[(String, Value)]) -> StoreResult<Status> {
        self.generation_settle_stream_tool_effects(owner, decision, closing, records, None)
    }

    pub(crate) fn generation_settle_stream_tool_effects(&mut self, owner: &Owner, decision: TerminalDecision,
        closing: Option<&ClosingOutput>, records: &[(String, Value)], variables: Option<&PreparedVariablePlan>) -> StoreResult<Status> {
        self.generation_settle_owned_with_output(owner, decision, true, closing, records, variables)
    }

    fn generation_settle_owned_with_output(&mut self, owner: &Owner, decision: TerminalDecision,
        streaming: bool, closing: Option<&ClosingOutput>, records: &[(String, Value)], variables: Option<&PreparedVariablePlan>) -> StoreResult<Status> {
        if !valid_decision(&decision) { return Err(invalid("invalid-decision")); }
        let gate = segment_gate(&owner.ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let mut previous = self.generation_record(&owner.ticket)?;
        require_owner(&previous, owner)?;
        let execution = previous.execution.as_ref().ok_or_else(|| invalid("execution-evidence-lost"))?;
        if previous.phase.terminal() { return Ok(status(&owner.ticket, &previous)); }
        let has_tools = !records.is_empty() || variables.is_some();
        if has_tools && execution.dispatch_id.is_none() { return Err(invalid("dispatch-required")); }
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
                previous = self.generation_close_output_with_effects_held(owner, previous, output, variables)?;
                if previous.phase.terminal() { return Ok(status(&owner.ticket, &previous)); }
            }
            let mut next = previous.clone();
            if let Some(execution) = next.execution.as_mut() {
                if let TerminalDecision::Cancelled { reason } = &decision {
                    if streaming { execution.cancel.get_or_insert(*reason); }
                }
                execution.terminal = Some(decision);
            }
            if rowless_tools(&next) && (next.needs_tool_calls(records) || variables.is_some() && !next.applied_tool_graph()) {
                next.tool_write = Some(ToolWrite::Pending);
            }
            self.generation_replace_record(&owner.ticket, &previous, &next)?;
            previous = next;
        }
        let mut previous = self.generation_resolve_attempt(&owner.ticket, &previous)?;
        if let Some(output) = closing { previous = self.generation_retry_closing_output_held(owner, previous, output, variables)?; }
        if has_tools && previous.phase == Phase::Running
            && (matches!(previous.tool_write, Some(ToolWrite::Pending))
                || streaming && stopped_stream(&previous) && !previous.staged_choices) {
            previous = self.generation_commit_tool_calls(owner, previous, records, variables)?;
        }
        Ok(status(&owner.ticket, &self.generation_finalize_execution(&owner.ticket, &previous, Settlement::Owner)?))
    }

    fn generation_output_receipt(&self, record: &Record, sequence: u64, output_hash: &str) -> StoreResult<ReceiptCheck> {
        let Some(receipt) = record.execution.as_ref().and_then(|execution| execution.output_receipt.as_ref()) else { return Ok(ReceiptCheck::Missing) };
        if record.attempt.is_some() || sequence == 0 || record.checkpoint != sequence || record.output_hash.as_deref() != Some(output_hash)
            || receipt.output_hash != output_hash || receipt.source_sequence == 0 || receipt.source_sequence > sequence {
            return Ok(ReceiptCheck::Missing);
        }
        Ok(if receipt_matches(&self.connection, &receipt.request_id, &receipt.intent_digest, receipt.receipt_revision)? {
            ReceiptCheck::Verified(receipt.clone())
        } else { ReceiptCheck::Mismatch })
    }

    // Completed needs the decision, the dispatch and the exact verified terminal output receipt to agree.
    fn generation_finalize_execution(&mut self, ticket: &Ticket, previous: &Record, settlement: Settlement) -> StoreResult<Record> {
        match self.generation_end_execution(ticket, previous, settlement) {
            Err(error) if unresolved::refused(&error) => self.generation_end_unresolved(ticket, &error),
            ended => ended,
        }
    }

    fn generation_end_execution(&mut self, ticket: &Ticket, previous: &Record, settlement: Settlement) -> StoreResult<Record> {
        let execution = previous.execution.as_ref().ok_or_else(|| invalid("execution-evidence-lost"))?;
        if previous.phase != Phase::Running { return Ok(previous.clone()); }
        let foreign = matches!(settlement, Settlement::Recovery { foreign: true });
        // An acknowledged Stop may still be waiting for a tool the owner cannot cancel.
        if matches!(settlement, Settlement::Recovery { foreign: false }) && stopped_stream(previous) { return Ok(previous.clone()); }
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
        let mut previous = previous.clone();
        // A failure is reported as itself, wherever the reply would have gone.
        let kept = matches!(phase, Phase::Interrupted | Phase::Failed) || self.generation_keeps_place(ticket, &mut previous)?;
        let mut next = previous.clone();
        let document = next.preparation.as_mut().and_then(|value| value.reroll_document.take());
        next.phase = if kept { phase } else { Phase::Stale };
        // Only Completed above verified the Normal decision and its exact receipt. Keep a failed proof
        // distinct from a stale target so recovery never discards an ambiguous paid reply.
        if let Some(document) = document.filter(|_| next.phase == Phase::Completed && previous.execution.as_ref()
            .and_then(|execution| execution.output_receipt.as_ref()).is_some_and(|receipt| !receipt.empty_choices())) {
            let proof = self.generation_history_on_lease(&previous.target, |store, lease| {
                let (snapshot, fence) = store.generation_fields_at_lease(&previous.target, &[], &[], lease)?;
                if fence == previous.fence { store.reroll_proof(&previous, lease, &snapshot) } else { Ok(None) }
            })?;
            if let Some(recovery_digest) = proof {
                next.reroll = Some(RerollClaim { document, recovery_digest, disposition: RerollDisposition::Pending });
            }
        }
        if matches!(next.tool_write, Some(ToolWrite::Pending)) { next.tool_write = None; }
        self.generation_replace_record(ticket, &previous, &next)?;
        Ok(next)
    }

    /// Whether an ended process left the send running and its record could not be settled yet.
    pub(crate) fn generation_left_open(&self, ticket: &Ticket) -> StoreResult<bool> {
        let record = self.generation_record(ticket)?;
        Ok(record.phase == Phase::Running && record.session.as_deref() != Some(runtime_session_id()))
    }

    pub(crate) fn generation_reconcile_orphans(&mut self) -> StoreResult<Vec<Status>> {
        let Some(journal) = read_journal(self.device_store()?.connection())? else { return Ok(Vec::new()) };
        let orphans: Vec<_> = journal.records.into_iter().filter(|(_, record)| {
            record.phase == Phase::Running && record.session.as_deref() != Some(runtime_session_id())
        }).map(|(sequence, _)| Ticket { epoch: journal.epoch.clone(), sequence: sequence.into() }).collect();
        let mut recovered = Vec::new();
        for ticket in orphans {
            match self.generation_recover(&ticket) {
                Ok(status) => recovered.push(status),
                // The record stays as it is, protected, and holds back no other run.
                Err(error) => crate::nlog!("warn", "native generation {} of an earlier process stays open: {error}", ticket.sequence.0),
            }
        }
        Ok(recovered)
    }
}

#[cfg(test)]
#[path = "../native_generation/store_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "../native_generation/prepare_tests.rs"]
pub(crate) mod preparation_tests;
