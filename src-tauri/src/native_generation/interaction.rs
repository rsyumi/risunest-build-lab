//! What a user starts by hand in a chat: a manual trigger, a Lua button or a Lua form, and the scripts of a composer send.
//!
//! The run has its own thread and works on the records read at its start. It hands its writes over in numbered segments:
//! the variables and records before each wait, as TypeScript stores them there, and the rest with the message edits at
//! its end. The page stores each segment through a commit call, so no store, renderer permit or paused page write is
//! held while a dialog, a timer or a request is open.

use super::{
    cbs::{Draws, HostCapture, LuaSeed},
    host_port::HostPort,
    inputs::{effective_settings, PreparationError, PreparationSnapshot, SendMode},
    lua_admission::{self, LuaRecords, Services, Served},
    lua_models::ModelHost,
    memory_http::{Executor, Operation},
    memory_retrieval::terminal_failure,
    ollama_decode::CancelOrigin,
    ollama_transport::TransportLimits,
    operation::StoredHistory,
    owner::{OwnerHost, OwnerLimits},
    preparation_effects::{changed, converted, edit_rows, read_record, saved_text, selected_persona_id, stored, PreparedRecord, RecordUnit,
        CHARACTER_RECORD_FIELDS},
    preparation_owner::{self, AuxConfig, EmbeddingCaller, OwnerError},
    prepare,
    redraw::trigger_row,
    request_triggers::RequestView,
    rng::{Dependency, DependencyCut, RunEntropy},
    root_defaults,
    trigger_similarity::Search,
    triggers,
};
use crate::native_script::input::failure_name;
use crate::native_script::input_host::{self, Finish};
use crate::native_script::{cloned_field, put_lore};
use crate::native_script::lua_thread::{HostAnswer, HostCall, RequestListenerNotice, RequestListenerNoticeSink};
use crate::persistent_store::commands::hypa::native_cache::NativeCache;
use crate::persistent_store::generation::{self, MAX_HISTORY_BYTES};
use crate::persistent_store::lww::UnitMutation;
use crate::persistent_store::script_access::{error, ExistenceFence, FrozenAttempt, MessageFence, RecoveryIssue, Resolution, ScriptVariable,
    Splice, Target, UnitFence};
use crate::persistent_store::{PersistentStore, PersistentStoreState, StoreError, StoreResult};
use risunest_ir::chat::copy_value;
use risunest_ir::rng::OsEntropy;
use risunest_ir::stage::{Effect, HostReply, HostRequest, LuaCall, LuaDeadline, LuaMode, LuaReply, LuaTrigger, LuaView, MessageEdit, PageCall,
    ScriptMode, StageError, Step, SubRequest, TokenCounter, TokenInput, TriggerCbsVariables, TriggerMode, TriggerRequest, TriggerRunner};
use risunest_ir::writes::Writes;
use risunest_ir::{json::parse_json, Budget, OwnedVec, Text, Value as Ir};
use risunest_records::edits::window_at_index;
use risunest_records::root::is_text;
use risunest_triggers::input::{RandomIds, TriggerInput};
use risunest_triggers::runner::{self, Dependencies, LuaSource, SimilaritySearch, TriggerRun};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Manager};
use tokio::sync::Notify;

/// The runs a later call can still find.
const RETAINED: usize = 32;
/// The page holds its own writes back during the start call, so a longer run is followed through the status command.
const FIRST_STOP: Duration = Duration::from_secs(2);
const POLL: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub(crate) enum Action {
    /// `runTrigger(char, 'manual', { manualName, triggerId })`.
    Trigger { name: String, #[serde(default)] id: Option<String> },
    /// `onButtonClick(key, data)` of every script.
    Button { data: String },
    /// `onFormSubmit(key, data, meta)` of every script, `meta` as the page's `JSON.stringify` writes it.
    Form { data: String, meta: String },
    /// `runTrigger(char, 'input')` of a composer send, then its `editInput` listeners over `text`.
    Input { text: String },
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase", deny_unknown_fields)]
pub(crate) enum InteractionStep {
    Start { action: Action, effective_preset_id: String, user_agent: String, host: Box<HostCapture> },
    /// Store the segment a reply named.
    Commit { segment: u32 },
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct InteractionRequest {
    /// Names the run and the port its page calls go through.
    pub operation: String,
    pub character_id: String,
    pub conversation_id: String,
    pub expected_revision: i64,
    pub library_identity: String,
    pub binding_authority: risunest_sync_wire::stamp::DecimalU64,
    pub step: InteractionStep,
}

/// How a run ended.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct End {
    /// Something was there to run. TypeScript returns nothing otherwise.
    pub ran: bool,
    /// The run was left, or its message edits no longer fit the conversation: what it could not store is dropped.
    pub stopped: bool,
    /// A script reached the time limit.
    pub timed_out: bool,
    /// A pattern of the trigger went past a limit and was left out.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub regex_timed_out: bool,
    /// The text TypeScript throws. The writes TypeScript keeps are stored.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The native name of a failure TypeScript does not have.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed: Option<String>,
    /// What the page draws again: a message by the index its script gave, or every message.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub redraw: Vec<Option<Value>>,
    /// The text of [`Action::Input`] as its listeners leave it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// The error of an `editInput` listener. The others went on without it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub listener_error: Option<String>,
    /// The arguments of the `/multisend` commands, which the page sends in order once the run's writes are stored. None
    /// remains after a stop.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sends: Vec<String>,
}

/// What a status call asks of a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Halt {
    /// End after the effect that runs now and keep what the run did, as Stop ends a `/trigger` command.
    Stop,
    /// End now and store nothing else: the user left the conversation.
    Leave,
}

impl End {
    fn stopped() -> Self { Self { ran: true, stopped: true, ..Self::default() } }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub(crate) enum InteractionReply {
    /// The run goes on; ask for its status.
    Pending,
    /// The run waits until this segment is stored. `reason` names what kept an earlier try from storing it.
    Ready { segment: u32, #[serde(skip_serializing_if = "Option::is_none")] reason: Option<String> },
    /// `end` is set with the last segment.
    Committed { revision: i64, affected_unit_keys: Vec<String>, #[serde(skip_serializing_if = "Option::is_none")] end: Option<End> },
    Done { end: End },
    /// Nothing was stored, shown or requested: TypeScript runs it instead.
    Declined { name: String },
    /// The start found another revision or conversation and began nothing, or the operation is unknown.
    Stale { reason: String },
}

fn declined(name: impl Into<String>) -> InteractionReply { InteractionReply::Declined { name: name.into() } }
fn stale(reason: &str) -> InteractionReply { InteractionReply::Stale { reason: reason.to_owned() } }
fn invalid(name: &'static str) -> StageError { StageError::Invalid(Cow::Borrowed(name)) }
fn lossy(text: &Text) -> String { String::from_utf16_lossy(&text.units().collect::<Vec<_>>()) }

fn owner_error(error: OwnerError) -> StageError {
    match error {
        OwnerError::Http(error) => terminal_failure(error),
        OwnerError::Stage(error) => error,
        OwnerError::Join => invalid("interaction-join"),
    }
}

fn effect_error(error: PreparationError) -> StageError {
    match error {
        PreparationError::Invalid(name) => StageError::Invalid(Cow::Owned(name)),
        _ => invalid("effect"),
    }
}

fn admission_error(error: PreparationError) -> StageError {
    match error {
        PreparationError::Unsupported(name) => StageError::Unsupported(Cow::Owned(name)),
        _ => invalid("records"),
    }
}

// ---- The run as the page's calls see it ----

/// Writes that are stored together.
struct Segment {
    number: u32,
    variables: Vec<(String, ScriptVariable)>,
    /// The note, with the one it was written over.
    note: Option<(Value, StoredNote)>,
    /// Each with the value the run last read or stored.
    records: Vec<PreparedRecord>,
    rows: Option<Vec<Value>>,
    end: Option<End>,
    /// A commit whose result is unknown, settled before another try.
    attempt: Option<(FrozenAttempt, Vec<String>)>,
}

impl Segment {
    fn is_empty(&self) -> bool {
        self.variables.is_empty() && self.note.is_none() && self.records.is_empty() && self.rows.is_none()
    }
}

#[derive(Clone)]
enum Outcome { End(End), Declined(String) }

impl Outcome {
    fn reply(&self) -> InteractionReply {
        match self {
            Self::End(end) => InteractionReply::Done { end: end.clone() },
            Self::Declined(name) => declined(name.clone()),
        }
    }
}

enum Stage {
    Running,
    /// A dialog, a timer or a request is open.
    Waiting,
    Parked(Box<Segment>),
    Committing(u32),
    Done(Outcome),
}

struct Shared { stage: Stage, committed: Option<(u32, InteractionReply)> }

/// The stored rows the message edits of a run are over.
struct Base { fence: MessageFence, rows: Vec<Value> }

impl Base {
    /// Whether the rows have every stored field, so that later rows are read the same way.
    fn whole(&self) -> bool { !self.rows.iter().any(generation::is_partial) }
}

struct Run {
    target: Target,
    existence: ExistenceFence,
    base: Mutex<Base>,
    operation: Operation,
    /// Set by [`Halt::Stop`].
    halt: Arc<AtomicBool>,
    /// The note the run stored.
    note: OnceLock<StoredNote>,
    /// The message edits of a segment before the last one were refused.
    refused: AtomicBool,
    shared: Mutex<Shared>,
    changed: Condvar,
    notify: Notify,
}

impl Run {
    fn lock(&self) -> MutexGuard<'_, Shared> { self.shared.lock().unwrap_or_else(PoisonError::into_inner) }

    fn base(&self) -> MutexGuard<'_, Base> { self.base.lock().unwrap_or_else(PoisonError::into_inner) }

    fn tell(&self) {
        self.changed.notify_all();
        self.notify.notify_waiters();
    }

    fn set(&self, stage: Stage) {
        let mut shared = self.lock();
        // A left run stays left, whatever its thread still finds.
        if !matches!(shared.stage, Stage::Done(_)) { shared.stage = stage; }
        drop(shared);
        self.tell();
    }

    /// Leaves the run. What it stored stays, and nothing else is stored.
    fn stop(&self) {
        self.operation.cancel().cancel_as(CancelOrigin::Owner);
        let mut shared = self.lock();
        // A commit in progress settles its own segment and then finds the run cancelled.
        if !matches!(shared.stage, Stage::Done(_) | Stage::Committing(_)) { shared.stage = Stage::Done(Outcome::End(End::stopped())); }
        drop(shared);
        self.tell();
    }

    fn cancelled(&self) -> bool { self.operation.cancel().is_cancelled() }

    /// Hands a segment over and waits until it is stored. The last one ends the run without the wait.
    fn publish(&self, segment: Segment) -> Result<(), StageError> {
        let last = segment.end.is_some();
        self.set(Stage::Parked(Box::new(segment)));
        if last { return Ok(()); }
        let mut shared = self.lock();
        loop {
            match shared.stage {
                Stage::Parked(_) | Stage::Committing(_) => {}
                Stage::Done(_) => return Err(StageError::Cancelled),
                Stage::Running | Stage::Waiting => return if self.cancelled() { Err(StageError::Cancelled) } else { Ok(()) },
            }
            shared = self.changed.wait_timeout(shared, POLL).unwrap_or_else(PoisonError::into_inner).0;
        }
    }

    fn peek(&self) -> Option<InteractionReply> {
        match &self.lock().stage {
            Stage::Parked(segment) => Some(InteractionReply::Ready { segment: segment.number, reason: None }),
            Stage::Done(outcome) => Some(outcome.reply()),
            Stage::Running | Stage::Waiting | Stage::Committing(_) => None,
        }
    }

    /// The first segment, end or wait of the run, or none within `limit`.
    fn first_stop(&self, limit: Duration) -> Option<InteractionReply> {
        let until = Instant::now() + limit;
        let mut shared = self.lock();
        while matches!(shared.stage, Stage::Running) {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() { return None; }
            shared = self.changed.wait_timeout(shared, left).unwrap_or_else(PoisonError::into_inner).0;
        }
        drop(shared);
        self.peek()
    }
}

/// The segment a commit call holds. It goes back when the call ends without storing it.
struct Taken<'a> { run: &'a Run, segment: Option<Box<Segment>> }

impl Drop for Taken<'_> {
    fn drop(&mut self) {
        let Some(segment) = self.segment.take() else { return };
        let mut shared = self.run.lock();
        shared.stage = if self.run.cancelled() { Stage::Done(Outcome::End(End::stopped())) } else { Stage::Parked(segment) };
        drop(shared);
        self.run.tell();
    }
}

impl Taken<'_> {
    fn stored(mut self, revision: Option<(i64, Vec<String>)>) -> InteractionReply {
        let segment = self.segment.take().expect("the segment is taken once");
        let reply = match (revision, segment.end.clone()) {
            (Some((revision, affected_unit_keys)), end) => InteractionReply::Committed { revision, affected_unit_keys, end },
            (None, Some(end)) => InteractionReply::Done { end },
            (None, None) => InteractionReply::Pending,
        };
        let mut shared = self.run.lock();
        shared.committed = Some((segment.number, reply.clone()));
        shared.stage = match segment.end {
            Some(end) => Stage::Done(Outcome::End(end)),
            None if self.run.cancelled() => Stage::Done(Outcome::End(End::stopped())),
            None => Stage::Running,
        };
        drop(shared);
        self.run.tell();
        reply
    }

    /// The conversation or the library is gone.
    fn gone(mut self) -> InteractionReply {
        self.segment = None;
        self.run.operation.cancel().cancel_as(CancelOrigin::Owner);
        self.run.lock().stage = Stage::Done(Outcome::End(End::stopped()));
        self.run.tell();
        InteractionReply::Done { end: End::stopped() }
    }
}

enum Refusal { Retry(String), Gone }

/// Why a segment was not stored, or none for a failed store, whose result can be unknown.
fn refusal(error: &StoreError) -> Option<Refusal> {
    match error {
        StoreError::RevisionConflict { .. } => Some(Refusal::Retry("revision".into())),
        StoreError::CommitBusy => Some(Refusal::Retry("busy".into())),
        StoreError::Validation { message } => match message.strip_prefix("native-script:")? {
            code @ ("stale-messages" | "protected-target" | "history-gap") => Some(Refusal::Retry(code.into())),
            "stale-authority" | "stale-owner" | "missing-conversation" | "missing-character" | "unsupported-character" => Some(Refusal::Gone),
            _ => None,
        },
        _ => None,
    }
}

/// Stores one segment, or returns what the first call that stored it returned.
fn commit(run: &Run, store: &mut PersistentStore, number: u32, revision: i64, binding: risunest_sync_wire::stamp::DecimalU64)
    -> StoreResult<InteractionReply> {
    let mut shared = run.lock();
    let segment = loop {
        if let Some((_, reply)) = shared.committed.as_ref().filter(|(stored, _)| *stored == number) { return Ok(reply.clone()); }
        match &shared.stage {
            Stage::Committing(current) if *current == number => {
                shared = run.changed.wait_timeout(shared, POLL).unwrap_or_else(PoisonError::into_inner).0;
                continue;
            }
            Stage::Parked(segment) if segment.number == number => {}
            Stage::Done(outcome) => return Ok(outcome.reply()),
            _ => return Ok(stale("segment")),
        }
        match std::mem::replace(&mut shared.stage, Stage::Committing(number)) {
            Stage::Parked(segment) => break segment,
            _ => unreachable!("the stage was just read"),
        }
    };
    drop(shared);
    let mut taken = Taken { run, segment: Some(segment) };
    let segment = taken.segment.as_mut().expect("the segment was just taken");
    let target = Target { binding_authority: binding, ..run.target.clone() };
    if let Some((attempt, _)) = &segment.attempt {
        match store.script_resolve(attempt)? {
            Resolution::Committed(revision) => {
                let (_, keys) = segment.attempt.take().expect("the attempt was just read");
                return Ok(taken.stored(Some((revision, keys))));
            }
            Resolution::NotCommitted => segment.attempt = None,
            Resolution::Unresolved(RecoveryIssue::Busy) => return Ok(InteractionReply::Ready { segment: number, reason: Some("busy".into()) }),
            Resolution::Unresolved(_) => return Err(error("unresolved-commit")),
        }
    }
    match write(run, store, segment, &target, revision) {
        Ok(stored) => Ok(taken.stored(stored)),
        Err(error) => match refusal(&error) {
            Some(Refusal::Retry(reason)) => Ok(InteractionReply::Ready { segment: number, reason: Some(reason) }),
            Some(Refusal::Gone) => Ok(taken.gone()),
            None => Err(error),
        },
    }
}

fn write(run: &Run, store: &mut PersistentStore, segment: &mut Segment, target: &Target, revision: i64)
    -> StoreResult<Option<(i64, Vec<String>)>> {
    let view = store.script_read_view(target)?;
    let (actual, fence) = (view.revision, view.messages.clone());
    if actual != revision { return Err(StoreError::RevisionConflict { expected: revision, actual }); }
    let mut records = Vec::new();
    for record in &segment.records { records.extend(settled(record, view.unit(target, &record.unit)?)); }
    let current_note = stored_note(&view.metadata);
    view.close()?;
    let (mut edits, mut splices) = (BTreeMap::new(), Vec::new());
    let base = run.base();
    if let Some(result) = &segment.rows {
        let replaced = |started: &[Value], result: &[Value]| changed(started, result).map(|(old, new)| Splice { start: old.start as i64,
            delete_count: old.len() as i64, messages: result[new].to_vec() }).into_iter().collect::<Vec<_>>();
        if fence == base.fence {
            splices = replaced(&base.rows, result);
        } else {
            let lease = store.acquire_revision(revision)?.lease;
            let current = read_rows(store, target, usize::try_from(fence.count).unwrap_or(usize::MAX), base.whole(), &lease);
            store.release_revision(&lease)?;
            match current? {
                Ok(current) => match generation::restored_rows(&base.rows, result, &current) {
                    Some([started, result]) => splices = replaced(&started, &result),
                    None => match follow(&base.rows, result, &current) {
                        Some(followed) => (edits, splices) = followed,
                        // TypeScript refuses these edits whole and keeps what a failed run keeps.
                        None => drop_rows(run, segment),
                    },
                },
                Err(_) => drop_rows(run, segment),
            }
        }
    }
    drop(base);
    let note = segment.note.as_ref()
        .filter(|(note, before)| *before == current_note || (before[0].as_ref() != Some(note) && scripted(run, &current_note)))
        .map(|(note, _)| note);
    let staged = store.script_prepare_with_note(target, &run.existence, segment.rows.as_ref().map(|_| &fence), &edits, &splices,
        &segment.variables, note, &records, revision)?;
    let Some(attempt) = staged.attempt else { return Ok(None) };
    let mut keys = Vec::new();
    if staged.messages_changed {
        keys.push(risunest_sync_wire::unit::UnitKey::new(&["messages", &target.character_id, &target.conversation_id])
            .map_err(|_| error("invalid-target"))?.as_str().to_owned());
    }
    for mutation in attempt.commit.unit_mutations.iter().flatten() {
        let (UnitMutation::Set { key, .. } | UnitMutation::Delete { key }) = mutation;
        keys.push(key.as_str().to_owned());
    }
    let before_reserve = || if run.cancelled() { Err(error("cancelled")) } else { Ok(()) };
    let (attempt, keys) = segment.attempt.insert((attempt, keys));
    match store.script_issue_unprotected(attempt, target, before_reserve) {
        Ok(Resolution::Committed(revision)) => {
            if let Some(note) = note { let _ = run.note.set([Some(note.clone()), None]); }
            Ok(Some((revision, std::mem::take(keys))))
        }
        Ok(Resolution::NotCommitted) => {
            segment.attempt = None;
            Err(StoreError::RevisionConflict { expected: revision, actual: revision })
        }
        Ok(Resolution::Unresolved(RecoveryIssue::Busy)) => Err(StoreError::CommitBusy),
        Ok(Resolution::Unresolved(_)) => Err(error("unresolved-commit")),
        Err(error) => {
            // A busy store may not even say whether it holds the commit, so the next try settles that first.
            if refusal(&error).is_some() && !matches!(error, StoreError::CommitBusy) { segment.attempt = None; }
            Err(error)
        }
    }
}

/// Whether another run stored the note the chat has now. As in TypeScript, a run writes its own note over that one, but
/// not over a note that somebody typed while it waited.
fn scripted(run: &Run, note: &StoredNote) -> bool {
    registered().slots.values().filter_map(|slot| slot.run.as_ref())
        .any(|other| other.target.conversation_id == run.target.conversation_id && other.note.get() == Some(note))
}

/// `record` over the value that is stored now. A value the run has not read stays, and the lorebook takes the entries the
/// run put into the one it read.
fn settled(record: &PreparedRecord, current: Option<Value>) -> Option<PreparedRecord> {
    let value = match &record.unit {
        RecordUnit::LocalLore => {
            fn entries(lore: Option<&Value>) -> &[Value] { lore.and_then(Value::as_array).map_or(&[], Vec::as_slice) }
            let (mut before, written) = (entries(record.original.as_ref()).iter(), entries(record.value.as_ref()));
            let kept = written.iter().take_while(|entry| before.any(|held| held == *entry)).count();
            let stored = record.unit.loaded(current.clone());
            let mut lore = entries(stored.as_ref()).to_vec();
            for entry in &written[kept..] { put_lore(&mut lore, entry.clone()); }
            Some(Value::Array(lore))
        }
        _ if record.holds_original(current.as_ref()) => record.value.clone(),
        _ => return None,
    };
    Some(PreparedRecord { unit: record.unit.clone(), value, original: current })
}

fn drop_rows(run: &Run, segment: &mut Segment) {
    segment.rows = None;
    match &mut segment.end {
        Some(end) => end.stopped = true,
        None => run.refused.store(true, Ordering::Release),
    }
}

/// Where the messages of `started` stand in `current`.
struct Places<'a> {
    started: &'a [Value],
    current: &'a [Value],
    /// The place of each ID, or none for one that several messages have.
    before: HashMap<&'a str, Option<usize>>,
    now: HashMap<&'a str, Option<usize>>,
    /// Both lists have the same IDs in the same order.
    aligned: bool,
}

impl<'a> Places<'a> {
    fn new(started: &'a [Value], current: &'a [Value]) -> Self {
        fn ids(rows: &[Value]) -> HashMap<&str, Option<usize>> {
            let mut ids = HashMap::new();
            for (at, row) in rows.iter().enumerate() {
                if let Some(id) = row["chatId"].as_str().filter(|id| !id.is_empty()) {
                    ids.entry(id).and_modify(|at| *at = None).or_insert(Some(at));
                }
            }
            ids
        }
        let aligned = started.len() == current.len() && started.iter().zip(current).all(|(left, right)| left.get("chatId") == right.get("chatId"));
        Self { started, current, before: ids(started), now: ids(current), aligned }
    }

    fn find(&self, at: usize) -> Option<usize> {
        let base = &self.started[at];
        let found = match base["chatId"].as_str().filter(|id| self.before.get(*id).copied().flatten().is_some()) {
            Some(id) => *self.now.get(id)?,
            None => None,
        };
        // Without an ID of its own, a message is known by its place in an otherwise unchanged list.
        found.or_else(|| (self.aligned && self.current[at] == *base).then_some(at))
    }
}

fn message_edits<'a>(effects: impl IntoIterator<Item = &'a Effect>) -> impl Iterator<Item = &'a MessageEdit> {
    effects.into_iter().filter_map(|effect| match effect { Effect::Message(edit) => Some(edit), _ => None })
}

/// Whether the edit goes on standing for its message when another writer changes the list. TypeScript keeps the list of a
/// run that removed, moved, inserted or replaced messages as it was, and refuses its edits then.
fn follows(edit: &MessageEdit) -> bool {
    matches!(edit, MessageEdit::SetData { .. } | MessageEdit::SetRole { .. } | MessageEdit::Append { .. })
}

/// Edits that follow, made over `started` one of `layers` after the other, where they stand in `current`: a field edit on
/// its message, the new messages after the last one. An edit whose message is gone, or that left the field as it was,
/// finds no message from then on.
fn moved<const N: usize>(started: &[Value], current: &[Value], layers: [Vec<&MessageEdit>; N], budget: &Budget)
    -> Result<[Vec<Effect>; N], StageError> {
    const NOWHERE: f64 = 9_007_199_254_740_991.0;
    if layers.iter().all(Vec::is_empty) { return Ok(std::array::from_fn(|_| Vec::new())); }
    let mut result = started.to_vec();
    for edit in layers.iter().flatten() { edit_rows(&mut result, 0, edit).map_err(effect_error)?; }
    let (places, mut length) = (Places::new(started, current), started.len());
    let mut moved = std::array::from_fn(|_| Vec::new());
    for (edits, moved) in layers.iter().zip(&mut moved) {
        for edit in edits {
            let place = |index: f64, field: &str| match window_at_index(index, 0, length) {
                Some(at) if at >= started.len() => (at - started.len() + current.len()) as f64,
                Some(at) if started[at].get(field) != result[at].get(field) => places.find(at).map_or(NOWHERE, |at| at as f64),
                _ => NOWHERE,
            };
            moved.push(Effect::Message(match edit {
                MessageEdit::SetData { index, data } => MessageEdit::SetData { index: place(*index, "data"), data: copy_value(data, 0, budget)? },
                MessageEdit::SetRole { index, role } => MessageEdit::SetRole { index: place(*index, "role"), role: *role },
                MessageEdit::Append { role, data, chat_id } => {
                    length += 1;
                    MessageEdit::Append { role: *role, data: copy_value(data, 0, budget)?, chat_id: chat_id.copy(budget)? }
                }
                _ => return Err(invalid("effect")),
            }));
        }
    }
    Ok(moved)
}

/// `result` over a conversation another writer changed while the run was open: each edited field on its message, the
/// new messages after the last one. None when the run removed, moved or inserted a message.
fn follow(started: &[Value], result: &[Value], current: &[Value]) -> Option<(BTreeMap<i64, Value>, Vec<Splice>)> {
    let keeps = result.len() >= started.len() && started.iter().zip(result).all(|(left, right)| left.get("chatId") == right.get("chatId"));
    if !keeps { return None; }
    let places = Places::new(started, current);
    let mut edits = BTreeMap::new();
    for (at, (base, draft)) in started.iter().zip(result).enumerate() {
        if base == draft { continue; }
        let (Some(base_fields), Some(draft_fields)) = (base.as_object(), draft.as_object()) else { continue };
        let Some(found) = places.find(at) else { continue };
        let mut row = current[found].clone();
        let Some(fields) = row.as_object_mut() else { continue };
        for key in base_fields.keys().chain(draft_fields.keys().filter(|key| !base_fields.contains_key(*key))) {
            if base_fields.get(key) == draft_fields.get(key) { continue; }
            match draft_fields.get(key) {
                Some(value) => { fields.insert(key.clone(), value.clone()); }
                None => { fields.shift_remove(key); }
            }
        }
        if row != current[found] { edits.insert(found as i64, row); }
    }
    let mut appended = result[started.len()..].to_vec();
    for row in &mut appended {
        let place = row["chatId"].as_str().and_then(|id| places.now.get(id).copied().flatten());
        if let Some(fields) = row.as_object_mut() { generation::move_partial_row(fields, |_| place); }
    }
    let splices = (!appended.is_empty()).then(|| Splice { start: current.len() as i64, delete_count: 0, messages: appended });
    Some((edits, splices.into_iter().collect()))
}

/// Every row at a leased revision, or the name of the limit they exceed. TypeScript loads the whole conversation too,
/// whatever its length. `whole` as `generation_read_rows` takes it.
fn read_rows(store: &PersistentStore, target: &Target, total: usize, whole: bool, lease: &str) -> StoreResult<Result<Vec<Value>, &'static str>> {
    match store.generation_read_rows(&target.character_id, &target.conversation_id, lease, 0..total, whole, MAX_HISTORY_BYTES) {
        Err(failure) if failure == generation::invalid("history-limit") => Ok(Err("history-limit")),
        rows => rows.map(Ok),
    }
}

/// Lets a run read the store while the page writes to it. An error means that the store is closed for now.
pub(crate) type StoreReads = Arc<dyn Fn(&mut dyn FnMut(&PersistentStore)) -> StoreResult<()> + Send + Sync>;

/// The root's `globalChatVariables` and the conversation's `GLGlobalVariables`.
type Globals = [Value; 2];

/// The chat's own note and its link to a note of the root.
type StoredNote = [Option<Value>; 2];

fn stored_note(conversation: &Value) -> StoredNote { ["note", "authorNotePreset"].map(|field| conversation.get(field).cloned()) }

/// A chat's note with the text it shows, which a link takes from the root.
#[derive(Default, PartialEq)]
struct Note { stored: StoredNote, shown: Option<Value> }

impl Note {
    fn read(stored_note: StoredNote, presets: Option<&Value>, budget: &Budget) -> Result<Self, StageError> {
        let mut conversation = Map::new();
        for (field, value) in ["note", "authorNotePreset"].into_iter().zip(&stored_note) {
            if let Some(value) = value { conversation.insert(field.to_owned(), value.clone()); }
        }
        let conversation = ir(&Value::Object(conversation), budget)?;
        let root = ir(&presets.map_or_else(|| Value::Object(Map::new()), |presets| serde_json::json!({ "authorNotePresets": presets })), budget)?;
        let binding = risunest_records::author_note::Binding::from_records(&root, &conversation, budget)?;
        let shown = risunest_records::author_note::resolve(binding.as_ref(), conversation.get(b"note", budget)?, budget)?.and_then(stored);
        Ok(Self { stored: stored_note, shown })
    }
}

/// What other writers can change of a record, by which a later read finds out whether they did.
type RecordFence = (RecordUnit, Option<UnitFence>);

/// Every record scripts write. `persona` is the ID of the selected one.
fn record_units(persona: Option<&str>) -> impl Iterator<Item = RecordUnit> {
    CHARACTER_RECORD_FIELDS.into_iter().map(RecordUnit::Character).chain([RecordUnit::LocalLore])
        .chain(persona.map(|id| RecordUnit::Persona(id.to_owned())))
}

/// The write that gives a script or trigger the `value` another writer stored.
fn record_effect(unit: &RecordUnit, value: Option<&Value>, budget: &Budget) -> Result<Effect, StageError> {
    let text = |text: &str| Text::from_str(text, budget);
    let read = || value.map_or(Ok(Ir::Undefined), |value| ir(value, budget));
    Ok(match unit {
        RecordUnit::Persona(_) => Effect::PersonaPrompt { value: read()? },
        RecordUnit::LocalLore => Effect::ChatField { field: text("localLore")?, value: read()? },
        RecordUnit::Character(field @ ("name" | "firstMessage" | "backgroundHTML")) =>
            Effect::CharacterField { field: text(field)?, value: text(value.and_then(Value::as_str).unwrap_or_default())? },
        RecordUnit::Character(field) => Effect::CharacterValue { field: text(field)?, value: read()? },
    })
}

/// The conversation after other writers changed the library, with the records written since the last read.
struct Fresh {
    revision: i64,
    variables: Map<String, Value>,
    globals: Globals,
    note: StoredNote,
    note_presets: Option<Value>,
    records: Vec<(RecordFence, Option<Value>)>,
    messages: Option<Base>,
}

fn variables(conversation: &Value) -> Map<String, Value> { conversation["scriptstate"].as_object().cloned().unwrap_or_default() }

fn globals(shared: Option<Value>, own: Option<Value>) -> Globals { [shared, own].map(|values| values.unwrap_or_else(|| Map::new().into())) }

/// What the store holds past the revision `seen`, with the messages and records that are not those of `known` and `fences`.
fn stored_since(store: &PersistentStore, target: &Target, seen: i64, known: Option<&(MessageFence, bool)>, fences: &[RecordFence])
    -> StoreResult<Option<Fresh>> {
    if store.revision()? == seen { return Ok(None); }
    let target = Target { binding_authority: store.lww_binding_authority()?, ..target.clone() };
    let view = store.script_read_view(&target)?;
    let messages = match known {
        Some((known, whole)) if *known != view.messages => view.read_all(&target, *whole, MAX_HISTORY_BYTES)?.map(|rows| Base { fence: view.messages.clone(), rows }),
        _ => None,
    };
    let globals = globals(view.record_field(&target, "root", "globalChatVariables")?, view.record_field(&target, "conversation", "GLGlobalVariables")?);
    let mut records = Vec::new();
    for (unit, known) in fences {
        let fence = view.unit_fence(&target, unit)?;
        if fence != *known { records.push(((unit.clone(), fence), unit.loaded(view.unit(&target, unit)?))); }
    }
    let note = stored_note(&view.metadata);
    let note_presets = if note[1].is_some() { view.record_field(&target, "root", "authorNotePresets")? } else { None };
    let fresh = Fresh { revision: view.revision, variables: variables(&view.metadata), globals, note, note_presets, records, messages };
    view.close()?;
    Ok(Some(fresh))
}

fn ir(value: &Value, budget: &Budget) -> Result<Ir, StageError> {
    Ok(parse_json(&serde_json::to_string(value).map_err(|_| invalid("records"))?, budget)?)
}

// ---- The run's thread ----

/// TypeScript counts the system prompts a manual trigger adds and discards the count.
enum Counter { Skipped, Counted(Box<dyn TokenCounter + Send>) }

impl TokenCounter for Counter {
    fn count(&mut self, input: TokenInput<'_>, budget: &Budget) -> Result<Step<u32>, StageError> {
        match self {
            Self::Skipped => Ok(Step::Done(0)),
            Self::Counted(counter) => counter.count(input, budget),
        }
    }

    fn resume(&mut self, reply: HostReply, budget: &Budget) -> Result<Step<u32>, StageError> {
        match self {
            Self::Skipped => Err(invalid("resume")),
            Self::Counted(counter) => counter.resume(reply, budget),
        }
    }
}

/// What the run reads and asks through.
struct Env {
    snapshot: PreparationSnapshot,
    /// The root under the effective preset.
    db: Value,
    user_name: String,
    operation: Operation,
    /// The page's port, and its form for the calls that belong to the run's first document.
    port: Arc<HostPort>,
    page: HostPort,
    host: OwnerHost,
    cache: Option<NativeCache>,
    transport: TransportLimits,
    reads: StoreReads,
}

impl Env {
    fn budget(&self) -> &Budget { self.operation.budget() }
}

/// One call of a script's handler for a button or a form.
struct Handler { trigger: usize, code: Text, low_level: bool }

/// The scripts of a composer send that hold its `editInput` listeners, with the text they edit.
struct Listeners { codes: Vec<(Text, bool)>, text: String }

enum Work {
    Trigger { request: TriggerRequest, run: Box<ManualRun>, regex_stopped: Arc<AtomicBool>, cut: DependencyCut, input: Option<Listeners> },
    Batch { handlers: Vec<Handler>, entry: &'static str, data: Vec<String> },
}

type ManualRun = TriggerRun<super::cbs::ScopedText, Counter, triggers::Patterns, super::rng::SharedRng, RandomIds<OsEntropy>>;

struct Program { work: Work, records: LuaRecords, ran: bool }

fn manual_request(name: &str, id: Option<&str>, budget: &Budget) -> Result<TriggerRequest, StageError> {
    Ok(TriggerRequest { mode: TriggerMode::Manual, display: None, manual_name: Some(Text::from_str(name, budget)?), display_mode: false,
        temp_vars: None, trigger_id: id.filter(|id| !id.is_empty()).map(|id| Text::from_str(id, budget)).transpose()?,
        cbs_variables: TriggerCbsVariables::TriggerScope })
}

/// `runTrigger(char, 'input', { chat })`, as `sendMain` runs it for a nonblank input.
pub(crate) fn input_request() -> TriggerRequest {
    TriggerRequest { mode: TriggerMode::Input, display: None, manual_name: None, display_mode: false, temp_vars: None,
        trigger_id: None, cbs_variables: TriggerCbsVariables::TriggerScope }
}

/// The scripts a button or a form calls: each trigger whose first effect is `triggerlua`, card first.
fn handlers(input: &TriggerInput, budget: &Budget) -> Result<Vec<Handler>, StageError> {
    let mut handlers = Vec::new();
    let mut at = 0;
    for list in &input.lists {
        for trigger in list.triggers.stored_list() {
            let first = trigger.get(b"effect", budget)?.and_then(|effects| effects.stored_list().first());
            if let Some(effect) = first {
                if is_text(effect.get(b"type", budget)?, "triggerlua") {
                    let code = match effect.get(b"code", budget)? {
                        None | Some(Ir::Undefined) => Text::from_str("undefined", budget)?,
                        Some(Ir::Null) => Text::from_str("null", budget)?,
                        Some(code) => match code.stored_text(budget)? {
                            Some(code) => code,
                            None => Text::from_str("", budget)?,
                        },
                    };
                    handlers.push(Handler { trigger: at, code, low_level: list.low_level });
                }
            }
            at += 1;
        }
    }
    Ok(handlers)
}

/// Decides everything that can refuse the run before it starts.
fn admit(env: &Env, action: &Action, runtime: RunEntropy) -> Result<Program, StageError> {
    let (snapshot, budget) = (&env.snapshot, env.budget());
    let input = prepare::prompt_input(snapshot, budget)?;
    let modules = crate::script_records::selected_modules(&input, budget)?;
    let trigger = super::trigger_input(&input, &modules, budget)?;
    let host = snapshot.host.as_ref();
    let mut records = LuaRecords::press();
    let mut screen = |sources: &[LuaSource], name: Option<&Text>| -> Result<(), StageError> {
        if !sources.iter().any(|source| matches!(source, LuaSource::Script { .. })) { return Ok(()); }
        let needs = lua_admission::press_interactions(sources, name);
        if needs.page.is_some() && !host.is_some_and(|host| host.page_calls) { return Err(StageError::Invalid("page-calls".into())); }
        records.set_seed(LuaSeed::capture(&input, &modules, runtime.rng.clone(), runtime.clock.clone(), host, budget)?);
        Ok(())
    };
    let work = match action {
        Action::Button { .. } | Action::Form { .. } => {
            let handlers = handlers(&trigger, budget)?;
            let sources = handlers.iter().map(|handler| Ok(LuaSource::Script { code: handler.code.copy(budget)?, low_level: handler.low_level,
                first: true })).collect::<Result<Vec<_>, StageError>>()?;
            screen(&sources, None)?;
            let (entry, data) = match action {
                Action::Form { data, meta } => ("onFormSubmit", vec![data.clone(), meta.clone()]),
                Action::Button { data } => ("onButtonClick", vec![data.clone()]),
                Action::Trigger { .. } | Action::Input { .. } => unreachable!("matched above"),
            };
            Work::Batch { handlers, entry, data }
        }
        Action::Trigger { .. } | Action::Input { .. } => {
            let first = match action {
                Action::Trigger { name, id } => manual_request(name, id.as_deref(), budget)?,
                _ => input_request(),
            };
            let wired = |similarity| Dependencies { llm: true, lua: true, records: true, page: host.is_some_and(|host| host.page_calls),
                similarity, ..Dependencies::default() };
            runner::admit(&trigger, &first, wired(true), budget)?;
            // The same admission without a search refuses a run that reaches one.
            let searches = match runner::admit(&trigger, &first, wired(false), budget) {
                Err(StageError::Unsupported(_)) => true,
                result => { result?; false }
            };
            let mut seen = Vec::new();
            runner::visit_llm_requests(&trigger, &first, budget, |mode, streaming| {
                let key = (lossy(mode), streaming);
                if seen.contains(&key) { return Ok(()); }
                if seen.is_empty() { super::aux_request::screen_request(snapshot, &env.db).map_err(admission_error)?; }
                triggers::llm_plan(snapshot, &env.db, mode, streaming, env.host.user_agent())?;
                seen.push(key);
                Ok(())
            })?;
            let sources = runner::lua_sources(&trigger, &first, budget)?;
            screen(&sources, first.manual_name.as_ref())?;
            let listeners = match action {
                Action::Input { text } => Some(Listeners { text: text.clone(), codes: sources.into_iter().filter_map(|source| match source {
                    LuaSource::Script { code, low_level, first: true } => Some((code, low_level)),
                    _ => None,
                }).collect() }),
                _ => None,
            };
            let counter = if runner::reaches_tokenize(&trigger, &first, budget)? {
                Counter::Counted(Box::new(prepare::script_counter(snapshot, budget).map_err(admission_error)?))
            } else { Counter::Skipped };
            let ran = trigger.lists.iter().any(|list| !list.triggers.stored_list().is_empty());
            let text = super::cbs::scoped_processor(&input, budget, runtime.rng.clone(), runtime.clock.clone(), host)?;
            let patterns = triggers::Patterns::new(None);
            let regex_stopped = patterns.stopped();
            let run = TriggerRun::new(trigger, text, counter, patterns, runtime.rng.clone(), RandomIds(OsEntropy))
                .with_lua().with_records().with_llm().with_page_calls().with_loop_pauses();
            let run = if searches {
                let search: Box<dyn SimilaritySearch + Send> = Box::new(Search::capture(&env.db, runtime.cut.clone(),
                    env.cache.clone().map(|cache| (&env.operation, cache)), budget)?);
                run.with_similarity(search)
            } else { run };
            return Ok(Program { work: Work::Trigger { request: first, run: Box::new(run), regex_stopped, cut: runtime.cut.clone(), input: listeners }, records, ran });
        }
    };
    let ran = matches!(&work, Work::Batch { handlers, .. } if !handlers.is_empty());
    Ok(Program { work, records, ran })
}

/// How far a finished run's writes go.
enum Verdict {
    /// Everything, with the text of an error TypeScript throws after it stored the messages.
    Whole(Option<String>),
    /// Everything except the message edits.
    WithoutMessages(StageError),
}

type Key = (u8, String);

fn variable_key(name: String) -> Key { (0, name) }

/// The variable or record a write changes, for the writes stored before a wait.
fn early_key(effect: &Effect) -> Option<Key> {
    Some(match effect {
        Effect::ChatVariable { name, .. } => variable_key(saved_text(name)),
        Effect::CharacterField { field, .. } | Effect::CharacterValue { field, .. } => (1, saved_text(field)),
        Effect::PersonaPrompt { .. } => (2, String::new()),
        _ => return None,
    })
}

fn early_write(effect: &Effect) -> Option<(Key, Option<Value>)> {
    let value = match effect {
        Effect::CharacterField { value, .. } => Some(Value::String(saved_text(value))),
        Effect::ChatVariable { value, .. } | Effect::CharacterValue { value, .. } | Effect::PersonaPrompt { value } => stored(value),
        _ => None,
    };
    early_key(effect).map(|key| (key, value))
}

fn message_list(rows: &[Value], budget: &Budget) -> Result<Effect, StageError> {
    Ok(Effect::Message(MessageEdit::Replace { messages: ir(&Value::Array(rows.to_vec()), budget)? }))
}

/// What a run did and how much of it the store holds.
#[derive(Default)]
struct Ledger {
    /// Every write so far, with the variables other writers stored meanwhile.
    writes: Writes,
    /// The variables and records of `writes` that the store holds.
    stored: HashSet<Key>,
    /// The last value stored of each write a script handed over before a wait. The script's reply repeats those writes.
    published: HashMap<Key, Option<Value>>,
    /// The store as the run last read it: its revision, the conversation's `scriptstate` and the global variables.
    revision: i64,
    variables: Map<String, Value>,
    globals: Globals,
    /// What other writers stored during the last call, for the trigger that made it.
    changed: Vec<Effect>,
    /// The message list they left.
    rows: Option<Vec<Value>>,
    /// The message edits the trigger that runs has made.
    edits: Vec<Effect>,
    /// The listeners of a composer send run.
    listening: bool,
    /// The run wrote the note or the chat lorebook, from which on TypeScript reads the messages in a copy.
    copied: bool,
    /// The note as the run last read it, but the one it wrote over once it wrote its own.
    note: Note,
    /// The records as the run last read or stored them, where they are no longer those of its start. A lorebook the run
    /// has written itself is the one it wrote over.
    saved: Vec<(RecordUnit, Option<Value>)>,
    fences: Vec<RecordFence>,
    /// The records others changed since the snapshot took them over.
    fresh: Vec<RecordUnit>,
    segments: u32,
    /// Something was stored, shown or requested, so TypeScript can no longer run it instead.
    acted: bool,
    redraw: Vec<Option<Value>>,
}

struct Thread {
    env: Env,
    run: Arc<Run>,
    ledger: Ledger,
    rows: Option<Vec<Value>>,
    timed_out: Arc<AtomicBool>,
    listener_error: Arc<Mutex<Option<String>>>,
    /// A script made a paid call after Stop, which failed.
    refused: bool,
    sends: Vec<String>,
    /// The run belongs to a composer send.
    input: bool,
    /// A trigger runs. It and its scripts' macros read its own description and lorebook of the character.
    cloned: bool,
    /// What others stored of them.
    beside: Vec<Effect>,
}

/// Whether a script's call can cost money, so that none starts after Stop.
fn paid(call: &HostCall) -> bool {
    match call {
        HostCall::Page(PageCall::Image { .. }) | HostCall::Request(_) | HostCall::Similarity { .. } | HostCall::Model(_) => true,
        HostCall::Page(_) | HostCall::Sleep { .. } | HostCall::Tokens(_) | HostCall::Redraw(_) | HostCall::OutputWait(..)
            | HostCall::Reread { .. } => false,
    }
}

fn lua_reply(reply: HostReply) -> Result<LuaReply, StageError> {
    match reply {
        HostReply::Lua(reply) => Ok(reply),
        HostReply::Failed { message } => Err(StageError::Host(message.units().collect())),
        HostReply::Cancelled => Err(StageError::Cancelled),
        HostReply::Unsupported(name) => Err(StageError::Unsupported(name)),
        _ => Err(invalid("lua-reply")),
    }
}

fn block_on<T>(future: impl std::future::Future<Output = T>) -> T { tokio::runtime::Handle::current().block_on(future) }

impl Thread {
    fn drive(&mut self, program: Program) -> Outcome {
        let Program { work, mut records, ran } = program;
        let (mut text, mut regex_stopped) = (None, Arc::default());
        let verdict = match work {
            Work::Trigger { request, run, regex_stopped: stopped, cut, input } => {
                regex_stopped = stopped;
                match self.trigger(request, *run, cut, &mut records)
                    .and_then(|()| input.map(|input| self.listen(input, &mut records)).transpose()) {
                    Ok(edited) => { text = edited; Verdict::Whole(None) }
                    Err(error) => Verdict::WithoutMessages(error),
                }
            }
            Work::Batch { handlers, entry, data } => match self.batch(&handlers, entry, &data, &mut records) {
                Ok(()) => Verdict::Whole(None),
                Err(StageError::Host(message)) => Verdict::Whole(Some(String::from_utf16_lossy(&message))),
                Err(error) => Verdict::WithoutMessages(error),
            },
        };
        let stopped = self.refused || self.run.halt.load(Ordering::Acquire);
        let sends = if stopped { Vec::new() } else { std::mem::take(&mut self.sends) };
        // TypeScript has sent these by now, so a failure no longer gives the run back.
        self.ledger.acted |= !sends.is_empty();
        let mut end = End { ran, sends, timed_out: self.timed_out.load(Ordering::Acquire),
            regex_timed_out: regex_stopped.load(Ordering::Relaxed), text,
            listener_error: self.listener_error.lock().unwrap_or_else(PoisonError::into_inner).clone(), ..End::default() };
        let whole = match verdict {
            Verdict::Whole(error) => { end.error = error; true }
            Verdict::WithoutMessages(StageError::Cancelled) => return Outcome::End(End::stopped()),
            Verdict::WithoutMessages(StageError::Host(message)) => { end.error = Some(String::from_utf16_lossy(&message)); false }
            Verdict::WithoutMessages(error) if !self.ledger.acted => return Outcome::Declined(failure_name(&error)),
            Verdict::WithoutMessages(error) => { end.failed = Some(failure_name(&error)); false }
        };
        if !whole { self.rows = None; }
        end.redraw = std::mem::take(&mut self.ledger.redraw);
        let rows = self.rows.take().filter(|rows| *rows != self.run.base().rows);
        let segment = match self.ledger.segment(&self.env, &[], rows, Some(end.clone())) {
            Ok(segment) => segment,
            Err(error) if !self.ledger.acted => return Outcome::Declined(failure_name(&error)),
            Err(error) => return Outcome::End(End { failed: Some(failure_name(&error)), ..end }),
        };
        if segment.is_empty() { return Outcome::End(end); }
        let _ = self.run.publish(segment);
        // The commit of the last segment ends the run.
        Outcome::End(end)
    }

    fn trigger(&mut self, request: TriggerRequest, mut run: ManualRun, cut: DependencyCut, records: &mut LuaRecords) -> Result<(), StageError> {
        let operation = self.env.operation.clone();
        let budget = operation.budget();
        let mut executor: Option<Executor> = None;
        run = run.with_stop(Arc::clone(&self.run.halt));
        let mut step = run.run(request, budget);
        loop {
            self.ledger.redraw.extend(run.take_refreshes().iter().filter_map(|row| trigger_row(row.as_ref())));
            self.sends.extend(run.take_sends().iter().map(lossy));
            let call = match step {
                Ok(Step::Done(output)) => return self.ingest(output.effects),
                Ok(Step::NeedsHost(call)) => { self.ingest(run.take_effects())?; call }
                Err(error) => {
                    self.ingest(run.take_effects())?;
                    return Err(match (error, run.rejected_pattern()) {
                        // TypeScript shows the `SyntaxError`, whose reason after the pattern is each engine's own.
                        (StageError::Invalid(name), Some((source, flags))) if name == "regex-syntax" =>
                            StageError::Host(format!("Invalid regular expression: /{}/{}", lossy(source), lossy(flags)).encode_utf16().collect()),
                        (error, _) => error,
                    });
                }
            };
            self.ledger.edits = run.message_edits().map(|effect| effect.copy(budget)).collect::<Result<_, _>>()?;
            if let HostRequest::Http(call) = call {
                // A search stores the variables first, a Google token count does not.
                let search = cut.pending(Dependency::TriggerSearch);
                if search { self.flush(Vec::new())?; } else { self.wait(); }
                if executor.is_none() {
                    executor = Some(Executor::new(operation.clone(), preparation_owner::http_limits(self.env.transport)).map_err(terminal_failure)?);
                }
                let http = executor.as_mut().expect("the executor was just set");
                let envelope = block_on(http.execute(call, None)).map_err(terminal_failure)?;
                if search { self.reread(records)?; }
                for effect in std::mem::take(&mut self.ledger.changed) { run.observe(&effect, budget)?; }
                step = http.resume(envelope, |reply| run.resume(reply, budget)).map_err(terminal_failure)?;
                continue;
            }
            let reply = self.answer(call, !run.pauses_loop(), records)?;
            for effect in std::mem::take(&mut self.ledger.changed) { run.observe(&effect, budget)?; }
            step = run.resume(reply, budget);
        }
    }

    /// `runLuaEditTrigger(char, 'editinput', text, { index: -1 })`. A send that stopped does not process its input.
    fn listen(&mut self, input: Listeners, records: &mut LuaRecords) -> Result<String, StageError> {
        if input.codes.is_empty() || self.run.halt.load(Ordering::Acquire) { return Ok(input.text); }
        self.cloned = false;
        self.ledger.edits.clear();
        (self.ledger.listening, self.ledger.copied) = (true, false);
        records.observe(&std::mem::take(&mut self.beside).iter().collect::<Vec<_>>(), self.env.operation.budget())?;
        let call = HostRequest::Lua { trigger: LuaTrigger::Edit { index: Some(-1) }, mode: LuaMode::Script(ScriptMode::EditInput),
            payload: Ir::Text(Text::from_str(&input.text, self.env.budget())?), view: LuaView::default() };
        let reply = lua_reply(self.lua(call, &input.codes, records)?)?;
        self.ingest(reply.effects)?;
        match reply.value {
            Ir::Text(text) => Ok(lossy(&text)),
            Ir::Undefined | Ir::Null => Ok(input.text),
            // TypeScript's send ends with an error too. Sending the text as typed could ask a model what the script refused.
            _ => Err(invalid("lua-edit-result")),
        }
    }

    /// `stores` is unset for the pause of a loop.
    fn answer(&mut self, call: HostRequest, stores: bool, records: &mut LuaRecords) -> Result<HostReply, StageError> {
        let notice = matches!(call, HostRequest::Page(PageCall::Normal(_) | PageCall::Error(_)));
        let reply = match call {
            call @ HostRequest::Lua { .. } => return self.lua(call, &[], records),
            HostRequest::Page(call) => {
                if notice { self.ledger.acted = true; } else { self.flush(Vec::new())?; }
                block_on(preparation_owner::page_call(call, Some(&self.env.snapshot.history.character), Some(&self.env.page),
                    &self.env.operation, None)).map_err(owner_error)
            }
            HostRequest::Wait { milliseconds } => {
                if stores { self.flush(Vec::new())?; } else { self.wait(); }
                Ok(block_on(preparation_owner::trigger_wait(milliseconds, self.env.operation.cancel(), self.env.budget()))?)
            }
            HostRequest::Llm(request) => {
                self.flush(Vec::new())?;
                let mut config = self.model(&request)?;
                block_on(preparation_owner::script_request(&request, &mut config, self.env.transport, &self.env.operation,
                    Some(self.env.port.as_ref()), &self.env.host, None)).map_err(owner_error)
            }
            HostRequest::Embed(request) => {
                self.flush(Vec::new())?;
                block_on(preparation_owner::embedding_call(request, Some(self.env.port.as_ref()), &self.env.operation, None,
                    EmbeddingCaller::Trigger)).map_err(owner_error)
            }
            call => Err(prepare::unanswered(&call)),
        }?;
        if !notice { self.reread(records)?; }
        Ok(reply)
    }

    /// Reads what others stored while the run waited.
    fn reread(&mut self, records: &mut LuaRecords) -> Result<(), StageError> {
        self.ledger.reread(&self.env, &self.run, &[], true)?;
        self.adopt(records)
    }

    /// The scripts and requests that follow read what another writer stored besides the variables of the chat.
    fn adopt(&mut self, records: &mut LuaRecords) -> Result<(), StageError> {
        let budget = self.env.operation.budget();
        // Their jobs and requests take the run's own message edits over the stored list.
        let list = self.ledger.rows.as_ref().map(|rows| message_list(rows, budget)).transpose()?;
        let mut stored: Vec<_> = self.ledger.changed.iter()
            .filter(|effect| !matches!(effect, Effect::ChatVariable { .. } | Effect::Message(_))).chain(&list).collect();
        if stored.is_empty() { return Ok(()); }
        if self.cloned {
            let own = |effect: &Effect| matches!(effect, Effect::CharacterValue { field, .. } if cloned_field(field));
            for effect in stored.iter().filter(|effect| own(effect)) { self.beside.push(effect.copy(budget)?); }
            stored.retain(|effect| !own(effect));
        }
        records.observe(&stored, budget)?;
        let Env { snapshot, db, .. } = &mut self.env;
        if let Some(rows) = self.ledger.rows.take() {
            self.rows = None;
            for edit in message_edits(self.ledger.writes.iter()) {
                edit_rows(self.rows.get_or_insert_with(|| rows.clone()), 0, edit).map_err(effect_error)?;
            }
            snapshot.history.messages = rows;
        }
        [snapshot.root["globalChatVariables"], snapshot.history.conversation["GLGlobalVariables"]] = self.ledger.globals.clone();
        fn put(record: &mut Value, field: &str, value: Option<Value>) {
            let Some(fields) = record.as_object_mut() else { return };
            match value { Some(value) => { fields.insert(field.to_owned(), value); } None => { fields.shift_remove(field); } }
        }
        for (field, value) in ["note", "authorNotePreset"].into_iter().zip(self.ledger.note.stored.clone()) {
            put(&mut snapshot.history.conversation, field, value);
        }
        for unit in std::mem::take(&mut self.ledger.fresh) {
            let value = self.ledger.saved.iter().find(|(saved, _)| *saved == unit).and_then(|(_, value)| value.clone());
            match unit {
                RecordUnit::Character(field) => put(&mut snapshot.history.character, field, value),
                RecordUnit::LocalLore => put(&mut snapshot.history.conversation, "localLore", value),
                RecordUnit::Persona(id) => for root in [&mut snapshot.root, &mut *db] {
                    let persona = root.get_mut("personas").and_then(Value::as_array_mut).and_then(|personas| personas.iter_mut().find(|persona| persona["id"] == id.as_str()));
                    if let Some(persona) = persona { put(persona, "personaPrompt", value.clone()); }
                    if root.get("personaPrompt").is_some() { put(root, "personaPrompt", value.clone()); }
                },
            }
        }
        Ok(())
    }

    fn model(&self, request: &SubRequest) -> Result<AuxConfig, StageError> {
        let budget = self.env.budget();
        let Some(Ir::Bool(streaming)) = request.options.get(b"useStreaming", budget)? else { return Err(invalid("trigger-llm-config")) };
        let mut plan = triggers::llm_plan(&self.env.snapshot, &self.env.db, &request.mode, *streaming, self.env.host.user_agent())?;
        // A script of this run may have renamed the character.
        let renamed = self.ledger.writes.iter().rev().find_map(|effect| match effect {
            Effect::CharacterField { field, value } if field.equals_ascii(b"name") => Some(saved_text(value)),
            _ => None,
        });
        if let Some(name) = renamed { plan.set_template_names(&name, &self.env.user_name); }
        // The conversation reads what this run has stored of it so far.
        let writes = self.ledger.writes.iter().filter(|effect| early_key(effect).is_some())
            .map(|effect| effect.copy(budget)).collect::<Result<Vec<_>, _>>()?;
        let view = RequestView { writes, in_trigger: self.input, ..RequestView::default() };
        plan.capture_conversation(&self.env.snapshot, &Draws::Fresh, view, budget).map_err(admission_error)?;
        AuxConfig::new(&Text::from_str(&self.env.user_name, budget)?, plan, budget)
    }

    /// `runLuaInteractionTrigger`: the scripts run one after another over one conversation, and an error in the top
    /// level of one ends the rest.
    fn batch(&mut self, handlers: &[Handler], entry: &str, data: &[String], records: &mut LuaRecords) -> Result<(), StageError> {
        let operation = self.env.operation.clone();
        let budget = operation.budget();
        for handler in handlers {
            if self.refused { break; }
            let mut payload = OwnedVec::new(budget)?;
            for text in data { payload.push(Ir::Text(Text::from_str(text, budget)?))?; }
            let call = HostRequest::Lua { mode: LuaMode::Trigger(TriggerMode::Manual), payload: Ir::Array(payload), view: LuaView::default(),
                trigger: LuaTrigger::Effect { trigger: handler.trigger, effect: 0, call: LuaCall { code: handler.code.copy(budget)?,
                    entry: Text::from_str(entry, budget)?, low_level: handler.low_level, deadline: LuaDeadline::UserStarted } } };
            let reply = lua_reply(self.lua(call, &[], records)?)?;
            self.ingest(reply.effects)?;
        }
        Ok(())
    }

    /// One call of a trigger's script, or of the `editInput` listeners in `listeners`.
    fn lua(&mut self, mut call: HostRequest, listeners: &[(Text, bool)], records: &mut LuaRecords) -> Result<HostReply, StageError> {
        let Self { env, run, ledger, timed_out, listener_error, refused, cloned, .. } = self;
        let budget = env.operation.budget();
        let mut prior = 0;
        ledger.changed.clear();
        let edits = matches!(&call, HostRequest::Lua { trigger: LuaTrigger::Edit { .. }, .. });
        if let HostRequest::Lua { view, payload, .. } = &mut call {
            let mut effects = ledger.writes.iter().map(|effect| effect.copy(budget)).collect::<Result<Vec<_>, _>>()?;
            effects.append(&mut view.effects);
            // A trigger's script repeats them in its first wait, a listener only what the listeners wrote.
            if !edits { prior = effects.iter().filter(|effect| matches!(effect, Effect::ChatVariable { .. })).count(); }
            view.effects = effects;
            // A trigger's script gets no data, and the user sees its error.
            if matches!(payload, Ir::Undefined) { *payload = Ir::Array(OwnedVec::new(budget)?); }
        }
        let (late, failed) = (Arc::clone(timed_out), Arc::clone(listener_error));
        let notice: RequestListenerNoticeSink = Arc::new(move |notice| match notice {
            RequestListenerNotice::Timeout => late.store(true, Ordering::Release),
            // Only a listener's. The page shows a trigger's error by a call of its own.
            RequestListenerNotice::Error { message } | RequestListenerNotice::Trigger { message, .. } => {
                failed.lock().unwrap_or_else(PoisonError::into_inner).get_or_insert(message);
            }
        });
        let env = &*env;
        let services = Services { snapshot: &env.snapshot, budget, cancel: env.operation.cancel(), request: env.host.lua_request.as_ref(),
            page: Some(&env.page), page_gone: false, embedding: Some(env.port.as_ref()), cache: env.cache.as_ref(), transport: env.transport, redraw: None,
            models: Some(ModelHost { host: &env.host, port: Some(env.port.as_ref()), lost: None }) };
        let mut handed = Vec::new();
        let reply = lua_admission::answer_press(call, &env.snapshot, records, listeners, budget, notice, &mut |call| {
            let call = match call {
                HostCall::OutputWait(inner, effects) => {
                    // The first one repeats the variables written before this script.
                    for effect in effects {
                        if prior > 0 && matches!(effect, Effect::ChatVariable { .. }) { prior -= 1; continue; }
                        if early_key(&effect).is_some() && !(*cloned && ledger.taken(&effect)) { handed.push(effect); }
                    }
                    prior = 0;
                    let Some(inner) = inner else {
                        return match ledger.flush(env, run, std::mem::take(&mut handed)) { Ok(()) => Served::Now(HostAnswer::Elapsed), Err(error) => Served::Failed(error) };
                    };
                    *inner
                }
                call => call,
            };
            let call = match call {
                HostCall::Redraw(row) => {
                    ledger.redraw.push(row);
                    return Served::Now(HostAnswer::Elapsed);
                }
                HostCall::Reread { edits, lore } => return match ledger.reread(env, run, &edits, lore) {
                    Ok(effects) => Served::Now(HostAnswer::Stored { effects, cloned: *cloned }),
                    Err(error) => Served::Failed(error),
                },
                call => call,
            };
            // The error a refused call ends its script with is not one of the script.
            if *refused && matches!(call, HostCall::Page(PageCall::Error(_))) { return Served::Now(HostAnswer::Elapsed); }
            ledger.acted = true;
            if !matches!(call, HostCall::Page(PageCall::Normal(_) | PageCall::Error(_)) | HostCall::Tokens(_)) {
                if let Err(error) = ledger.flush(env, run, std::mem::take(&mut handed)) {
                    return Served::Failed(error);
                }
            }
            if paid(&call) && run.halt.load(Ordering::Acquire) {
                // The call raises in the script, so that the run keeps what the script and the effects before it did.
                *refused = true;
                return match Text::from_str("The run was stopped", budget) {
                    Ok(message) => Served::Now(HostAnswer::Page(HostReply::Failed { message })),
                    Err(error) => Served::Failed(error.into()),
                };
            }
            services.serve(call)
        });
        self.adopt(records)?;
        reply
    }

    /// Takes over writes in the order they were made.
    fn ingest(&mut self, effects: Vec<Effect>) -> Result<(), StageError> {
        // What the store holds of a name is the last value handed over. A later value is written again.
        let mut last = HashMap::new();
        for effect in &effects { last.extend(early_write(effect)); }
        let held = std::mem::take(&mut self.ledger.published);
        let held: HashSet<_> = held.into_iter().filter(|(key, value)| last.get(key) == Some(value)).map(|(key, _)| key).collect();
        for effect in effects {
            if let Effect::Message(edit) = &effect {
                edit_rows(self.rows.get_or_insert_with(|| self.run.base().rows.clone()), 0, edit).map_err(effect_error)?;
            }
            if let Some(key) = early_key(&effect) {
                if held.contains(&key) { self.ledger.stored.insert(key); } else { self.ledger.stored.remove(&key); }
            }
            self.ledger.copied |= matches!(effect, Effect::ChatField { .. });
            self.ledger.writes.push(effect);
        }
        Ok(())
    }

    fn wait(&mut self) {
        self.ledger.acted = true;
        self.run.set(Stage::Waiting);
    }

    fn flush(&mut self, handed: Vec<Effect>) -> Result<(), StageError> {
        self.ledger.flush(&self.env, &self.run, handed)
    }
}

impl Ledger {
    /// Stores the variables and records written so far, before the page or a request can see or change the conversation.
    fn flush(&mut self, env: &Env, run: &Run, handed: Vec<Effect>) -> Result<(), StageError> {
        // TypeScript stores the messages of the input trigger before the listeners run. Edits that follow the messages of
        // others can wait for the end.
        let rows = if self.listening && !message_edits(self.writes.iter()).all(follows) {
            let mut rows = run.base().rows.clone();
            for edit in message_edits(self.writes.iter()) { edit_rows(&mut rows, 0, edit).map_err(effect_error)?; }
            Some(rows)
        } else { None };
        let segment = self.segment(env, &handed, rows.clone(), None)?;
        if !segment.is_empty() {
            self.acted = true;
            let records = segment.records.iter().map(|record| (record.unit.clone(), record.value.clone())).collect::<Vec<_>>();
            let variables = segment.variables.clone();
            run.publish(segment)?;
            for (name, value) in variables {
                match value {
                    ScriptVariable::Value(value) => { self.variables.insert(format!("${name}"), value); }
                    ScriptVariable::Undefined => { self.variables.shift_remove(&format!("${name}")); }
                }
            }
            for (unit, value) in records { self.save(unit, value); }
        }
        if let Some(rows) = rows {
            if run.refused.load(Ordering::Acquire) { return Err(StageError::Cancelled); }
            self.writes.set_messages(Vec::new());
            run.base().rows = rows.clone();
            self.rows = Some(rows);
        }
        self.stored.extend(self.writes.iter().filter_map(early_key));
        self.published.extend(handed.iter().filter_map(early_write));
        self.acted = true;
        run.set(Stage::Waiting);
        Ok(())
    }

    /// Whether another writer changed the field `effect` writes after the script of this call did.
    fn taken(&self, effect: &Effect) -> bool {
        let key = matches!(effect, Effect::CharacterField { .. }).then(|| early_key(effect)).flatten();
        key.is_some() && self.changed.iter().any(|other| early_key(other) == key)
    }

    /// The value of a record as the run last read or stored it.
    fn held<'a>(&'a self, snapshot: &'a PreparationSnapshot, unit: &RecordUnit) -> Option<&'a Value> {
        match self.saved.iter().find(|(saved, _)| saved == unit) {
            Some((_, value)) => value.as_ref(),
            None => read_record(snapshot, unit),
        }
    }

    fn save(&mut self, unit: RecordUnit, value: Option<Value>) {
        match self.saved.iter_mut().find(|(held, _)| *held == unit) {
            Some((_, held)) => *held = value,
            None => self.saved.push((unit, value)),
        }
    }

    /// Takes over what other writers stored while the run waited, as TypeScript reads the page's records after each wait:
    /// the chat and global variables, what else scripts write, and the message list, unless the run or its script, whose
    /// message edits are `script`, reads a copy of it or has an edit that cannot follow it. The run's own note stays, and
    /// its own lorebook, which `lore` leaves out for a script that wrote one. Returns what the script reads from then on.
    fn reread(&mut self, env: &Env, run: &Run, script: &[Effect], lore: bool) -> Result<Vec<Effect>, StageError> {
        let budget = env.budget();
        let follow = lore && !self.copied && message_edits(self.writes.iter().chain(&self.edits).chain(script)).all(follows);
        let (seen, known) = (self.revision, follow.then(|| { let base = run.base(); (base.fence.clone(), base.whole()) }));
        let mut read = Ok(None);
        let opened = (env.reads)(&mut |store| read = stored_since(store, &run.target, seen, known.as_ref(), &self.fences));
        // Another wait reads a store that is closed for now, and the next commit finds a conversation that is gone.
        let (Ok(()), Ok(Some(fresh))) = (opened, read) else { return Ok(Vec::new()) };
        let Fresh { revision, variables, globals, note, note_presets, records, messages } = fresh;
        let mut effects = Vec::new();
        let gone = self.variables.keys().filter(|key| !variables.contains_key(*key)).map(|key| (key, None));
        let written = variables.iter().filter(|(key, value)| self.variables.get(*key) != Some(value)).map(|(key, value)| (key, Some(value)));
        for (key, value) in gone.chain(written) {
            let Some(name) = key.strip_prefix('$') else { continue };
            let value = match value { Some(value) => ir(value, budget)?, None => Ir::Undefined };
            let effect = Effect::ChatVariable { name: Text::from_str(name, budget)?, value };
            // The run reads its own value until it stores that over this one.
            let written = early_key(&effect);
            if !written.as_ref().is_some_and(|key| self.stored.contains(key)) && self.writes.iter().any(|own| early_key(own) == written) { continue; }
            self.writes.push(effect.copy(budget)?);
            effects.push(effect);
            // The reply of a script that wrote the name before this gives it a new value.
            self.published.remove(&variable_key(name.to_owned()));
            self.stored.insert(variable_key(name.to_owned()));
        }
        (self.revision, self.variables) = (revision, variables);
        if self.globals != globals {
            effects.push(Effect::GlobalVariables { shared: ir(&globals[0], budget)?, own: ir(&globals[1], budget)? });
            self.globals = globals;
        }
        let own = |writes: &Writes, name: &[u8]| writes.iter().any(|effect| matches!(effect, Effect::ChatField { field, .. } if field.equals_ascii(name)));
        let note = Note::read(note, note_presets.as_ref(), budget)?;
        if note != self.note && !own(&self.writes, b"note") {
            let value = note.shown.as_ref().map_or(Ok(Ir::Undefined), |note| ir(note, budget))?;
            effects.push(Effect::ChatField { field: Text::from_str("note", budget)?, value });
            self.note = note;
        }
        let lore = lore && !own(&self.writes, b"localLore");
        for ((unit, fence), value) in records {
            if unit == RecordUnit::LocalLore && !lore { continue; }
            if let Some((_, known)) = self.fences.iter_mut().find(|(known, _)| *known == unit) { *known = fence; }
            if self.held(&env.snapshot, &unit) == value.as_ref() { continue; }
            let effect = record_effect(&unit, value.as_ref(), budget)?;
            // TypeScript writes a record at once, so this value is the later one also where the run has not stored its own.
            if let Some(key) = early_key(&effect) {
                let written = self.writes.iter().any(|own| early_key(own).as_ref() == Some(&key));
                if written || matches!(unit, RecordUnit::Persona(_)) { self.writes.push(effect.copy(budget)?); }
                self.stored.insert(key);
            }
            effects.push(effect);
            self.save(unit.clone(), value);
            self.fresh.push(unit);
        }
        for effect in &effects { self.changed.push(effect.copy(budget)?); }
        if let Some(base) = messages {
            let layers = [message_edits(self.writes.iter()).collect(), message_edits(&self.edits).collect(), message_edits(script).collect()];
            let [stored, own, script] = moved(&run.base().rows, &base.rows, layers, budget)?;
            let mut rows = base.rows.clone();
            for edit in message_edits(&stored) { edit_rows(&mut rows, 0, edit).map_err(effect_error)?; }
            self.changed.push(message_list(&rows, budget)?);
            for edit in message_edits(&own) { edit_rows(&mut rows, 0, edit).map_err(effect_error)?; }
            effects.push(message_list(&rows, budget)?);
            effects.extend(script);
            for effect in &own { self.changed.push(effect.copy(budget)?); }
            self.writes.set_messages(stored);
            self.edits = own;
            self.rows = Some(base.rows.clone());
            *run.base() = base;
        }
        Ok(effects)
    }

    /// The next segment: the writes the store does not hold, of every kind at the end and only the immediate ones before.
    fn segment(&mut self, env: &Env, handed: &[Effect], rows: Option<Vec<Value>>, end: Option<End>) -> Result<Segment, StageError> {
        let last = end.is_some();
        let effects = self.writes.iter().filter(|effect| match early_key(effect) {
            Some(key) => !self.stored.contains(&key),
            None => last && !matches!(effect, Effect::Message(_)),
        }).chain(handed);
        let (plan, result) = converted(&env.snapshot, effects);
        result.map_err(effect_error)?;
        if plan.last_memory.is_some() || plan.supa_memory_data.is_some() || plan.hypa_v2_data.is_some() || plan.hypa_v3_data.is_some() {
            return Err(invalid("effect"));
        }
        let mut variables: Vec<(String, ScriptVariable)> = Vec::new();
        let mut at = HashMap::new();
        for (name, value) in &plan.assignments {
            let value = if plan.removed.contains(name) { ScriptVariable::Undefined } else { ScriptVariable::Value(value.clone()) };
            match at.get(name) {
                Some(&index) => { let slot: &mut (String, ScriptVariable) = &mut variables[index]; slot.1 = value; }
                None => { at.insert(name.clone(), variables.len()); variables.push((name.clone(), value)); }
            }
        }
        let mut records = plan.records;
        for record in &mut records {
            if let Some((_, value)) = self.saved.iter().find(|(unit, _)| *unit == record.unit) { record.original = value.clone(); }
        }
        self.segments += 1;
        Ok(Segment { number: self.segments, variables, note: plan.note.map(|note| (note.value, self.note.stored.clone())), records, rows, end,
            attempt: None })
    }
}

// ---- Operations ----

/// What a call on a known operation finds. The start's reply is missing while its call is open.
#[derive(Default)]
struct Slot { reply: Option<InteractionReply>, run: Option<Arc<Run>> }

#[derive(Default)]
struct Registry { slots: HashMap<String, Slot>, order: VecDeque<String>, epoch: u64 }

fn registry() -> &'static (Mutex<Registry>, Condvar) {
    static REGISTRY: OnceLock<(Mutex<Registry>, Condvar)> = OnceLock::new();
    REGISTRY.get_or_init(Default::default)
}

fn registered() -> MutexGuard<'static, Registry> { registry().0.lock().unwrap_or_else(PoisonError::into_inner) }

fn find(operation: &str) -> Option<Arc<Run>> {
    registered().slots.get(operation).and_then(|slot| slot.run.clone())
}

/// Leaves the runs of the outgoing document when the main document starts, and every run when the app exits.
pub(crate) fn reset() {
    let slots = {
        let mut registry = registered();
        registry.epoch += 1;
        registry.order.clear();
        std::mem::take(&mut registry.slots)
    };
    registry().1.notify_all();
    for run in slots.into_values().filter_map(|slot| slot.run) { run.stop(); }
}

/// The entry of a start. It is forgotten when the start fails before it began a run, so another call can try again.
struct Starting { operation: String, epoch: u64 }

impl Starting {
    fn begin(operation: &str) -> Result<Self, InteractionReply> {
        let (_, changed) = registry();
        let mut registry = registered();
        while let Some(slot) = registry.slots.get(operation) {
            if let Some(reply) = &slot.reply { return Err(reply.clone()); }
            registry = changed.wait(registry).unwrap_or_else(PoisonError::into_inner);
        }
        registry.slots.insert(operation.to_owned(), Slot::default());
        registry.order.retain(|known| known != operation);
        registry.order.push_back(operation.to_owned());
        let mut evicted = Vec::new();
        while registry.order.len() > RETAINED {
            let Some(oldest) = registry.order.pop_front() else { break };
            evicted.extend(registry.slots.remove(&oldest).and_then(|slot| slot.run));
        }
        let epoch = registry.epoch;
        drop(registry);
        for run in evicted { run.stop(); }
        Ok(Self { operation: operation.to_owned(), epoch })
    }

    /// Lets the page's other calls find the run.
    fn running(&self, run: &Arc<Run>) {
        let mut registry = registered();
        let current = registry.epoch == self.epoch;
        match registry.slots.get_mut(&self.operation) {
            Some(slot) if current => slot.run = Some(Arc::clone(run)),
            // A new document started meanwhile.
            _ => { drop(registry); run.stop(); }
        }
    }

    fn settle(self, reply: InteractionReply) -> InteractionReply {
        let mut registry = registered();
        if registry.epoch == self.epoch {
            if let Some(slot) = registry.slots.get_mut(&self.operation) { slot.reply = Some(reply.clone()); }
        }
        reply
    }
}

impl Drop for Starting {
    fn drop(&mut self) {
        let mut registry = registered();
        if registry.epoch == self.epoch {
            match registry.slots.get_mut(&self.operation) {
                Some(Slot { reply: Some(_), .. }) => {}
                // The run goes on with its first segment still waiting.
                Some(slot) if slot.run.is_some() => slot.reply = Some(InteractionReply::Pending),
                _ => { registry.slots.remove(&self.operation); }
            }
        }
        drop(registry);
        self::registry().1.notify_all();
    }
}

/// What the app gives a run besides the page's capture.
pub(crate) struct Resources { pub host: OwnerHost, pub cache: Option<NativeCache>, pub draws: Draws, pub reads: StoreReads }

/// `native_script_interaction` over an admitted store.
pub(crate) fn interaction_in(store: &mut PersistentStore, request: InteractionRequest, resources: impl FnOnce(&str) -> StoreResult<Resources>)
    -> StoreResult<InteractionReply> {
    let InteractionRequest { operation, character_id, conversation_id, expected_revision, library_identity, binding_authority, step } = request;
    let (action, preset, user_agent, host) = match step {
        InteractionStep::Commit { segment } => {
            let Some(run) = find(&operation) else { return Ok(stale("operation")) };
            let known = &run.target;
            if known.character_id != character_id || known.conversation_id != conversation_id { return Err(error("request-id-integrity")); }
            if known.library_identity != library_identity {
                run.stop();
                return Ok(run.peek().unwrap_or_else(|| stale("operation")));
            }
            return commit(&run, store, segment, expected_revision, binding_authority);
        }
        InteractionStep::Start { action, effective_preset_id, user_agent, host } => (action, effective_preset_id, user_agent, *host),
    };
    let starting = match Starting::begin(&operation) { Ok(starting) => starting, Err(reply) => return Ok(reply) };
    let target = Target { character_id, conversation_id, library_identity, binding_authority };
    let finish = input_host::open(&operation)?;
    let started = start(store, target, expected_revision, &action, &preset, host, finish, resources(&user_agent)?);
    let (run, thread) = match started? {
        Ok(started) => started,
        Err(reply) => return Ok(starting.settle(reply)),
    };
    starting.running(&run);
    drop(tauri::async_runtime::spawn_blocking(thread));
    let reply = match run.first_stop(FIRST_STOP) {
        // Nothing waits yet, so the first segment is stored under the revision the page just saved.
        Some(InteractionReply::Ready { segment, .. }) => commit(&run, store, segment, expected_revision, binding_authority)?,
        Some(reply) => reply,
        None => InteractionReply::Pending,
    };
    Ok(starting.settle(reply))
}

type RunThread = Box<dyn FnOnce() + Send>;

/// Reads the records and admits the run, or names why there is none.
#[allow(clippy::too_many_arguments)]
fn start(store: &mut PersistentStore, target: Target, revision: i64, action: &Action, preset: &str, host: HostCapture, finish: Finish,
    resources: Resources) -> StoreResult<Result<(Arc<Run>, RunThread), InteractionReply>> {
    let refused = |error: StoreError| -> StoreResult<InteractionReply> {
        match &error {
            StoreError::RevisionConflict { .. } => Ok(stale("revision")),
            StoreError::Validation { message } => match message.strip_prefix("native-script:") {
                Some("unsupported-character") => Ok(declined("character-type")),
                Some(code @ ("stale-authority" | "stale-owner" | "stale-messages" | "missing-conversation" | "missing-character"
                    | "protected-target" | "history-gap")) => Ok(stale(code)),
                _ => Err(error),
            },
            _ => Err(error),
        }
    };
    let view = match store.script_read_view(&target) { Ok(view) => view, Err(error) => return refused(error).map(Err) };
    let (actual, existence, fence) = (view.revision, view.existence.clone(), view.messages.clone());
    view.close()?;
    if actual != revision { return Ok(Err(stale("revision"))); }
    let lease = store.acquire_revision(revision)?.lease;
    let read = read_snapshot(store, &target, &lease, revision, &fence, preset, host);
    store.release_revision(&lease)?;
    let snapshot = match read { Ok(Ok(snapshot)) => snapshot, Ok(Err(name)) => return Ok(Err(declined(name))), Err(error) => return refused(error).map(Err) };
    let operation = match preparation_owner::admit(Arc::new(())) {
        Ok(operation) => operation,
        Err(error) => return Ok(Err(declined(failure_name(&terminal_failure(error))))),
    };
    let Resources { host, cache, draws, reads } = resources;
    let base = Base { fence, rows: snapshot.history.messages.clone() };
    let conversation = &snapshot.history.conversation;
    let mut ledger = Ledger { revision, variables: variables(conversation),
        globals: globals(snapshot.root.get("globalChatVariables").cloned(), conversation.get("GLGlobalVariables").cloned()), ..Ledger::default() };
    let admitted = (|| {
        let db = effective_settings(&snapshot).map_err(admission_error)?;
        ledger.note = Note::read(stored_note(&snapshot.history.conversation), snapshot.root.get("authorNotePresets"), operation.budget())?;
        ledger.fences = record_units(selected_persona_id(&snapshot.root, &snapshot.history.conversation)).map(|unit| (unit, None)).collect();
        let user_name = prepare::names(&snapshot, &db, operation.budget()).map_err(admission_error)?.user_name;
        let port = finish.port();
        let env = Env { page: port.preparing(), port, snapshot, db, user_name, operation: operation.clone(), host, cache,
            transport: OwnerLimits::production().transport, reads };
        let program = admit(&env, action, RunEntropy::new(&draws))?;
        Ok::<_, StageError>((env, program))
    })();
    let (env, program) = match admitted { Ok(admitted) => admitted, Err(error) => return Ok(Err(declined(failure_name(&error)))) };
    let run = Arc::new(Run { target, existence, base: Mutex::new(base), operation, halt: Arc::default(), note: OnceLock::new(),
        refused: AtomicBool::new(false), shared: Mutex::new(Shared { stage: Stage::Running, committed: None }),
        changed: Condvar::new(), notify: Notify::new() });
    let mut thread = Thread { env, run: Arc::clone(&run), ledger, rows: None, timed_out: Arc::default(),
        listener_error: Arc::default(), refused: false, sends: Vec::new(), input: matches!(action, Action::Input { .. }),
        cloned: matches!(action, Action::Trigger { .. } | Action::Input { .. }), beside: Vec::new() };
    Ok(Ok((run, Box::new(move || {
        // The page stops serving the port when the run ends, whatever ends it.
        let _finish = finish;
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| thread.drive(program)))
            .unwrap_or_else(|_| Outcome::End(End { ran: true, failed: Some("panic".into()), ..End::default() }));
        let mut shared = thread.run.lock();
        // The last segment, once handed over, ends the run when it is stored.
        if matches!(shared.stage, Stage::Running | Stage::Waiting) { shared.stage = Stage::Done(outcome); }
        drop(shared);
        thread.run.tell();
    }))))
}

/// The records of the conversation at a leased revision, or the name they decline with.
fn read_snapshot(store: &PersistentStore, target: &Target, lease: &str, revision: i64, fence: &MessageFence, preset: &str, host: HostCapture)
    -> StoreResult<Result<PreparationSnapshot, &'static str>> {
    let root = store.generation_root_at_lease(host.plugins.is_none(), lease)?;
    let Some(stored) = store.read_preset(preset, Some(lease))? else { return Ok(Err("preset")) };
    let mut character = store.read_character(&target.character_id, Some(lease))?.ok_or_else(|| error("missing-character"))?.value;
    let mut metadata = store.read_conversation_metadata(&target.character_id, &target.conversation_id, Some(lease))?
        .ok_or_else(|| error("missing-conversation"))?.value;
    root_defaults::load_lorebooks(&mut character, &mut metadata.conversation);
    let total = usize::try_from(fence.count).map_err(|_| error("history-gap"))?;
    let whole = prepare::names_stored_rows([&root, &stored.value, &character, &metadata.conversation]);
    let messages = match read_rows(store, target, total, whole, lease)? { Ok(rows) => rows, Err(name) => return Ok(Err(name)) };
    Ok(Ok(PreparationSnapshot {
        history: StoredHistory { revision, character, conversation: metadata.conversation, messages, window: None },
        hypa_v3_window: None, root, preset: stored.value, mode: SendMode::Ordinary, streaming: None, defer_streaming_display: None,
        selected_preset_id: Some(preset.to_owned()), host: Some(host), record_units: None,
    }))
}

/// Starts a run or stores one of its segments. The page calls it with its own writes saved and held back.
#[tauri::command(async)]
pub(crate) async fn native_script_interaction(app: AppHandle, request: InteractionRequest) -> StoreResult<InteractionReply> {
    crate::native_tokenizer::initialize_generation_models(&app);
    let permit = app.state::<PersistentStoreState>().admit_renderer_operation()?;
    let joined = tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<PersistentStoreState>();
        let mut store = state.open_admitted_native_job_store(&permit)?;
        store.waiting_for_admission(|store| interaction_in(store, request, |user_agent| {
            super::commands::host_init(user_agent)?;
            let opened = app.clone();
            Ok(Resources { host: OwnerHost::new(user_agent)?.with_lua_request(app.clone()).with_inlays(app.clone()), cache: Some(NativeCache::for_app(app.clone())),
                draws: Draws::Fresh, reads: Arc::new(move |read| opened.state::<PersistentStoreState>().with_status_job_store(|store| read(store))) })
        }))
    }).await;
    crate::native_log::logged("native_script_interaction", joined.unwrap_or_else(|_| Err(StoreError::Store {
        message: "native interaction worker stopped".to_owned(),
    })))
}

/// Waits for the next segment or the end of a run, after `halt` when it is given.
#[tauri::command(async)]
pub(crate) async fn native_script_interaction_status(operation: String, halt: Option<Halt>, wait_ms: Option<u64>) -> StoreResult<InteractionReply> {
    Ok(status(&operation, halt, Duration::from_millis(wait_ms.unwrap_or(0).min(super::commands::MAX_STATUS_WAIT_MS))).await)
}

async fn status(operation: &str, halt: Option<Halt>, wait: Duration) -> InteractionReply {
    let Some(run) = find(operation) else { return stale("operation") };
    match halt {
        Some(Halt::Leave) => run.stop(),
        Some(Halt::Stop) => run.halt.store(true, Ordering::Release),
        None => {}
    }
    let until = tokio::time::Instant::now() + wait;
    loop {
        let changed = run.notify.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        if let Some(reply) = run.peek() { return reply; }
        if tokio::time::timeout_at(until, changed).await.is_err() { return InteractionReply::Pending; }
    }
}

#[cfg(test)]
#[path = "interaction_tests.rs"]
pub(super) mod tests;
