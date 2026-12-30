use super::{query, record_fields::RecordOwner, snapshot, ConversationMutation, ConversationWindowQuery, PersistentStore, RevisionReadLease,
    StoreError, StoreResult, WorkingSetCommit};
use rusqlite::{Connection, OptionalExtension};
use crate::native_generation::preparation_effects::{PreparedRecord, RecordUnit};
use crate::native_script::lua_variables::{RawVariables, VariableFinish};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

#[cfg(test)]
thread_local! {
    static BEFORE_SCRIPT_SNAPSHOT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Target {
    pub character_id: String,
    pub conversation_id: String,
    pub library_identity: String,
    pub binding_authority: risunest_sync_wire::stamp::DecimalU64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct UnitFence { stamp: String, version: String }

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ExistenceFence {
    character: Option<UnitFence>,
    conversation: Option<UnitFence>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct MessageFence { unit: Option<UnitFence>, pub count: i64 }

impl UnitFence {
    fn owned_bytes(&self) -> usize { self.stamp.capacity() + self.version.capacity() }
}

impl ExistenceFence {
    pub(crate) fn owned_bytes(&self) -> usize {
        self.character.as_ref().map_or(0, UnitFence::owned_bytes) + self.conversation.as_ref().map_or(0, UnitFence::owned_bytes)
    }
}

impl MessageFence {
    pub(crate) fn owned_bytes(&self) -> usize { self.unit.as_ref().map_or(0, UnitFence::owned_bytes) }
}

#[derive(Debug, Clone, Serialize)]
pub(crate) enum ScriptVariable {
    Undefined,
    Value(Value),
}

pub(crate) fn same_script_value(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Number(left), Value::Number(right)) => left.as_f64() == right.as_f64(),
        (Value::Array(_)|Value::Object(_),_)|(_,Value::Array(_)|Value::Object(_)) => false,
        _ => left == right,
    }
}

impl PartialEq for ScriptVariable {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Undefined, Self::Undefined) => true,
            (Self::Value(left), Self::Value(right)) => same_script_value(left, right),
            _ => false,
        }
    }
}

impl ScriptVariable {
    pub(crate) fn owned_bytes(&self) -> usize {
        std::mem::size_of::<Self>() + match self {
            Self::Undefined => 0,
            Self::Value(value) => owned_value_bytes(value),
        }
    }
}

pub(crate) struct ReadView {
    lease: RevisionReadLease,
    pub revision: i64,
    /// The conversation's `scriptstate` and `note`.
    pub metadata: Value,
    pub existence: ExistenceFence,
    pub messages: MessageFence,
}

pub(crate) fn error(code: &str) -> StoreError {
    StoreError::Validation { message: format!("native-script:{code}") }
}

pub(super) fn unit_fence(db: &Connection, unit: &RecordUnit, character_id: &str, conversation_id: &str) -> StoreResult<Option<UnitFence>> {
    let key = super::generation::record_unit_key(unit, character_id, conversation_id)?.components();
    fence(db, &key.iter().map(String::as_str).collect::<Vec<_>>())
}

fn fence(db: &Connection, components: &[&str]) -> StoreResult<Option<UnitFence>> {
    let key = risunest_sync_wire::unit::UnitKey::new(components).map_err(|_| error("invalid-target"))?;
    Ok(db.query_row("SELECT stamp,version FROM lww_units WHERE key=?1", [key.as_str()],
        |row| Ok(UnitFence { stamp: row.get(0)?, version: row.get(1)? })).optional()?)
}

impl ReadView {
    pub(crate) fn read(&self, target: &Target, start: i64, count: i64) -> StoreResult<Vec<Value>> {
        let result = query::read_conversation_window(&self.lease.connection, &ConversationWindowQuery {
            character_id: target.character_id.clone(), conversation_id: target.conversation_id.clone(),
            start_index: Some(start), limit: Some(count), anchor_message_id: None,
            anchor_occurrence: None, before: None, after: None, skip_parser_work: None,
        }, &self.lease.target)?.ok_or_else(|| error("missing-conversation"))?;
        if result.value.start_index != start || result.value.messages.len() as i64 != count {
            return Err(error("history-gap"));
        }
        Ok(result.value.messages)
    }

    /// The suffix as `generation_read_rows` reads it, or none if it holds more than `max_bytes`.
    pub(crate) fn read_range(&self, target: &Target, start: usize, whole: bool, max_bytes: usize) -> StoreResult<Option<Vec<Value>>> {
        let count = usize::try_from(self.messages.count).map_err(|_| error("history-gap"))?;
        match super::generation::read_rows(&self.lease.connection, &self.lease.target.generation, &target.character_id,
            &target.conversation_id, start..count, whole, max_bytes) {
            Err(failure) if failure == super::generation::invalid("history-limit") => Ok(None),
            rows => rows.map(Some),
        }
    }

    pub(crate) fn into_lua_history_source(self, target: &Target, end: usize) -> StoreResult<super::LuaHistorySource> {
        if end > usize::try_from(self.messages.count).map_err(|_| error("history-gap"))? { return Err(error("history-gap")); }
        if self.lease.target.generation != target.library_identity { return Err(error("stale-authority")); }
        Ok(super::LuaHistorySource::new(self.lease, &target.character_id, &target.conversation_id, end))
    }

    /// Gives `rows` the stored fields back that were not read.
    fn complete(&self, target: &Target, rows: &[Value]) -> StoreResult<Vec<Value>> {
        let mut rows = rows.to_vec();
        super::generation::complete_rows(&self.lease.connection, &self.lease.target.generation, &target.character_id,
            &target.conversation_id, &mut rows)?;
        Ok(rows)
    }

    pub(crate) fn record_field(&self, target: &Target, record: &str, field: &str) -> StoreResult<Option<Value>> {
        self.with_record_field(target, record, field, |value| value.cloned())
    }

    pub(crate) fn with_record_field<T>(&self, target: &Target, record: &str, field: &str,
        project: impl FnOnce(Option<&Value>) -> T) -> StoreResult<T> {
        let value = match record {
            "character" => self.character_field(target, field)?,
            "root" if field == "account" => None,
            "root" => query::read_root_fields(&self.lease.connection, &self.lease.target.generation, &[field])?.remove(field),
            "conversation" if matches!(field, "scriptstate" | "note") => return Ok(project(self.metadata.get(field))),
            "conversation" => self.stored_field(query::conversation_owner(&target.character_id, &target.conversation_id), field)?,
            _ => return Err(error("invalid-record")),
        };
        Ok(project(value.as_ref()))
    }

    /// What every write of `unit` changes, so that a reader can tell whether it has to read it again.
    pub(crate) fn unit_fence(&self, target: &Target, unit: &RecordUnit) -> StoreResult<Option<UnitFence>> {
        unit_fence(&self.lease.connection, unit, &target.character_id, &target.conversation_id)
    }

    pub(crate) fn unit(&self, target: &Target, unit: &RecordUnit) -> StoreResult<Option<Value>> {
        match unit {
            RecordUnit::Character(field) => self.record_field(target, "character", field),
            RecordUnit::LocalLore => self.record_field(target, "conversation", "localLore"),
            RecordUnit::Persona(id) => self.with_record_field(target, "root", "personas", |personas| personas.and_then(Value::as_array)
                .and_then(|personas| personas.iter().find(|persona| persona["id"] == id.as_str())?.get("personaPrompt").cloned())),
        }
    }

    // The view opened on this character, so it exists here. An archived one keeps only a marker.
    fn character_field(&self, target: &Target, field: &str) -> StoreResult<Option<Value>> {
        if super::archive::is_archived(&self.lease.connection, &self.lease.target.generation, &target.character_id)? {
            return Err(super::archive::archived_error(&target.character_id));
        }
        self.stored_field(query::character_owner(&target.character_id), field)
    }

    fn stored_field(&self, owner: RecordOwner<'_>, field: &str) -> StoreResult<Option<Value>> {
        let value = super::commit::record_field(&self.lease.connection, &self.lease.target.generation, owner, field)?;
        Ok(value.map(|value| serde_json::from_slice(&value)).transpose()?)
    }

    pub(crate) fn defaults(&self, target: &Target) -> StoreResult<Vec<(String, String)>> {
        let variables = self.character_field(target, "defaultVariables")?;
        let root = query::read_root_fields(&self.lease.connection, &self.lease.target.generation, &["templateDefaultVariables"])?;
        let mut defaults = Vec::new();
        for source in [variables.as_ref(), root.get("templateDefaultVariables")] {
            if let Some(source) = source.and_then(Value::as_str) {
                for line in source.split('\n') {
                    let mut parts = line.split('=');
                    if let (Some(key), Some(value)) = (parts.next(), parts.next()) {
                        if !key.is_empty() && !value.is_empty() && !defaults.iter().any(|(existing, _)| existing == key) {
                            defaults.push((key.to_owned(), value.to_owned()));
                        }
                    }
                }
            }
        }
        Ok(defaults)
    }

    pub(crate) fn close(self) -> StoreResult<()> { snapshot::close_revision(self.lease) }
}

#[derive(Debug, Clone)]
pub(crate) struct FrozenAttempt {
    pub commit: WorkingSetCommit,
    pub digest: String,
    pub retained_bytes: usize,
    database_path: PathBuf,
}

impl FrozenAttempt {
    /// The same attempt under the caller's `request_id`, so a replay of that request resolves to this commit.
    pub(crate) fn with_request_id(mut self, request_id: String) -> StoreResult<Self> {
        self.commit.request_id = Some(request_id);
        self.digest = super::lww::commit_intent_digest(&self.commit)?;
        self.retained_bytes = commit_bytes(&self.commit).saturating_add(self.digest.capacity()).saturating_add(self.database_path.capacity());
        Ok(self)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecoveryIssue { Busy, Failed, Quarantined, Integrity, StoreMismatch }

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Resolution { Committed(i64), NotCommitted, Unresolved(RecoveryIssue) }

/// A change of the history's rows: one `ReplaceRange`, in the coordinates the earlier splices leave.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct Splice { pub start: i64, pub delete_count: i64, pub messages: Vec<Value> }

struct InputEffects<'a> {
    expected_revision: i64,
    note: Option<&'a Value>,
    records: &'a [PreparedRecord],
}

pub(crate) struct Prepared {
    pub attempt: Option<FrozenAttempt>,
    pub changed_keys: Vec<String>,
    pub messages_changed: bool,
    pub raw_selected: Option<Vec<bool>>,
}

impl PersistentStore {
    pub(crate) fn script_read_view(&self, target: &Target) -> StoreResult<ReadView> {
        if self.library_identity()? != target.library_identity || self.lww_binding_authority()? != target.binding_authority {
            return Err(error("stale-authority"));
        }
        let revision = self.revision()?;
        #[cfg(test)]
        BEFORE_SCRIPT_SNAPSHOT.with(|hook| hook.borrow_mut().take()).map(|hook| hook());
        let (_, lease) = snapshot::acquire_revision(&self.database_path, Some(revision), Arc::clone(&self.active_readers))?;
        if lease.target.generation != target.library_identity { return Err(error("stale-authority")); }
        let db = &lease.connection;
        let stored = query::read_conversation_selection(db, &target.character_id, &target.conversation_id, &lease.target,
            &["scriptstate", "note", "authorNotePreset"].map(str::to_owned), &[])?.ok_or_else(|| error("missing-conversation"))?;
        let character = query::read_character_summary(db, &target.character_id, &lease.target)?
            .ok_or_else(|| error("missing-character"))?;
        if character.r#type != "character" { return Err(error("unsupported-character")); }
        let existence = ExistenceFence {
            character: fence(db, &["exists", "character", &target.character_id])?,
            conversation: fence(db, &["exists", "conversation", &target.character_id, &target.conversation_id])?,
        };
        let messages = MessageFence { unit: fence(db, &["messages", &target.character_id, &target.conversation_id])?, count: stored.total_messages };
        Ok(ReadView { lease, revision, metadata: Value::Object(stored.fields), existence, messages })
    }

    pub(crate) fn script_prepare(&self, target: &Target, existence: &ExistenceFence,
        messages: Option<&MessageFence>, edits: &BTreeMap<i64, Value>, splices: &[Splice], variables: &[(String, ScriptVariable)]) -> StoreResult<Prepared> {
        self.script_prepare_variables(target, existence, messages, edits, splices, variables, None, None)
    }

    pub(crate) fn script_prepare_raw(&self, target: &Target, existence: &ExistenceFence,
        messages: Option<&MessageFence>, edits: &BTreeMap<i64, Value>, splices: &[Splice], raw: &RawVariables,
        finish: VariableFinish) -> StoreResult<Prepared> {
        self.script_prepare_variables(target, existence, messages, edits, splices, &[], Some((raw, finish)), None)
    }

    /// Stage all input effects against the revision seen by the trigger and Lua listeners.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn script_prepare_with_note(&self, target: &Target, existence: &ExistenceFence,
        messages: Option<&MessageFence>, edits: &BTreeMap<i64, Value>, splices: &[Splice], variables: &[(String, ScriptVariable)],
        note: Option<&Value>, records: &[PreparedRecord], expected_revision: i64) -> StoreResult<Prepared> {
        let effects = InputEffects { expected_revision, note, records };
        self.script_prepare_variables(target, existence, messages, edits, splices, variables, None, Some(effects))
    }

    #[allow(clippy::too_many_arguments)]
    fn script_prepare_variables(&self, target: &Target, existence: &ExistenceFence,
        messages: Option<&MessageFence>, edits: &BTreeMap<i64, Value>, splices: &[Splice], variables: &[(String, ScriptVariable)],
        raw: Option<(&RawVariables, VariableFinish)>, input: Option<InputEffects<'_>>) -> StoreResult<Prepared> {
        let view = self.script_read_view(target)?;
        if let Some(effects) = &input {
            // Text-only listeners return without a commit to check the revision.
            if effects.expected_revision != view.revision {
                return Err(StoreError::RevisionConflict { expected: effects.expected_revision, actual: view.revision });
            }
        }
        if &view.existence != existence { return Err(error("stale-owner")); }
        if messages.is_some_and(|expected| expected != &view.messages) { return Err(error("stale-messages")); }
        let mut scriptstate = view.metadata.get("scriptstate").and_then(Value::as_object).cloned().unwrap_or_default();
        let (raw_selected, mut changed_keys) = if let Some((raw, finish)) = raw {
            let (selected, projected, changed) = raw.project_json(finish, &view.metadata, scriptstate)
                .map_err(|_| error("native-persistence-value"))?;
            scriptstate = projected;
            (Some(selected), changed)
        } else { (None, Vec::new()) };
        for (key, value) in variables {
            let stored_key = format!("${key}");
            let value = match value { ScriptVariable::Undefined => None, ScriptVariable::Value(value) => Some(value) };
            let unchanged = match (scriptstate.get(&stored_key), value) {
                (None, None) => true, (Some(left), Some(right)) => same_script_value(left, right), _ => false,
            };
            if !unchanged {
                match value { Some(value) => { scriptstate.insert(stored_key, value.clone()); } None => { scriptstate.remove(&stored_key); } }
                changed_keys.push(key.clone());
            }
        }
        let mut ranges = Vec::new();
        for (&index, value) in edits {
            if index < 0 || index >= view.messages.count { return Err(error("stale-messages")); }
            let messages = view.complete(target, std::slice::from_ref(value))?;
            if view.read(target, index, 1)? == messages { continue; }
            ranges.push(ConversationMutation::ReplaceRange {
                character_id: target.character_id.clone(), conversation_id: target.conversation_id.clone(),
                start: index, delete_count: 1, messages, conversation: None, configured_index: None, patch: None,
            });
        }
        // The edits address stored rows; the splices follow them.
        let mut count = view.messages.count;
        for splice in splices {
            let end = splice.start.checked_add(splice.delete_count).ok_or_else(|| error("invalid-splice"))?;
            if splice.start < 0 || splice.delete_count < 0 || end > count { return Err(error("invalid-splice")); }
            count = count - splice.delete_count + splice.messages.len() as i64;
            ranges.push(ConversationMutation::ReplaceRange {
                character_id: target.character_id.clone(), conversation_id: target.conversation_id.clone(),
                start: splice.start, delete_count: splice.delete_count, messages: view.complete(target, &splice.messages)?, conversation: None, configured_index: None, patch: None,
            });
        }
        let messages_changed = !ranges.is_empty();
        let raw_metadata_unchanged = raw.is_some() && view.metadata.get("scriptstate").and_then(Value::as_object)
            .map_or_else(|| scriptstate.is_empty(), |original| original == &scriptstate);
        let mut mutations = if changed_keys.is_empty() || raw_metadata_unchanged { None } else {
            Some(vec![super::lww::UnitMutation::Set {
                key: risunest_sync_wire::unit::UnitKey::new(&["conversation", &target.character_id, &target.conversation_id, "scriptstate"])
                    .map_err(|_| error("invalid-target"))?, value: Value::Object(scriptstate),
            }])
        };
        if let Some(effects) = input {
            if let Some(note) = effects.note.filter(|note| view.metadata.get("note") != Some(*note)) {
                mutations.get_or_insert_with(Vec::new).push(super::lww::UnitMutation::Set {
                    key: risunest_sync_wire::unit::UnitKey::new(&["conversation", &target.character_id, &target.conversation_id, "note"])
                        .map_err(|_| error("invalid-target"))?, value: note.clone(),
                });
            }
            // A script's note is the chat's own, so the chat no longer reads a preset.
            if effects.note.is_some() && view.metadata.get("authorNotePreset").is_some() {
                mutations.get_or_insert_with(Vec::new).push(super::lww::UnitMutation::Delete {
                    key: risunest_sync_wire::unit::UnitKey::new(&["conversation", &target.character_id, &target.conversation_id, "authorNotePreset"])
                        .map_err(|_| error("invalid-target"))?,
                });
            }
            for record in effects.records {
                if let Some(mutation) = super::generation::record_mutation(record, &target.character_id, &target.conversation_id)? {
                    mutations.get_or_insert_with(Vec::new).push(mutation);
                }
            }
        }
        let attempt = if !messages_changed && mutations.is_none() { None } else {
            let commit = WorkingSetCommit {
                expected_revision: view.revision, request_id: Some(uuid::Uuid::new_v4().to_string()),
                binding_authority: Some(target.binding_authority), unit_mutations: mutations,
                conversations: (!ranges.is_empty()).then_some(ranges), ..Default::default()
            };
            let digest = super::lww::commit_intent_digest(&commit)?;
            let database_path = self.database_path.clone();
            let retained_bytes = commit_bytes(&commit).saturating_add(digest.capacity()).saturating_add(database_path.capacity());
            Some(FrozenAttempt { digest, commit, retained_bytes, database_path })
        };
        view.close()?;
        Ok(Prepared { attempt, changed_keys, messages_changed, raw_selected })
    }

    pub(crate) fn script_issue(&mut self, attempt: &FrozenAttempt) -> StoreResult<Resolution> {
        if self.database_path != attempt.database_path { return Ok(Resolution::Unresolved(RecoveryIssue::StoreMismatch)); }
        if super::lww::commit_intent_digest(&attempt.commit)? != attempt.digest { return Err(error("attempt-integrity")); }
        // The caller holds its owner admission guard before entering this reservation path.
        let result = self.commit_holding(&attempt.commit, |_| Ok(()));
        let resolved = self.script_resolve(attempt)?;
        if resolved == Resolution::NotCommitted { result?; }
        Ok(resolved)
    }

    /// `script_issue` for a commit that waits for a native generation's own commit to the conversation: the device journal
    /// stays locked from the check until the library commit ends, and a target with a commit open refuses as
    /// `protected-target` without a commit. Check cancellation after waiting for admission, before reserving the intent.
    pub(crate) fn script_issue_unprotected(&mut self, attempt: &FrozenAttempt, target: &Target,
        before_reserve: impl Fn() -> StoreResult<()>) -> StoreResult<Resolution> {
        if self.database_path != attempt.database_path { return Ok(Resolution::Unresolved(RecoveryIssue::StoreMismatch)); }
        if super::lww::commit_intent_digest(&attempt.commit)? != attempt.digest { return Err(error("attempt-integrity")); }
        let result = self.commit_holding_checked(&attempt.commit, before_reserve, |store| store.script_journal_barrier(target));
        let resolved = self.script_resolve(attempt)?;
        if resolved == Resolution::NotCommitted { result?; }
        Ok(resolved)
    }

    fn script_journal_barrier(&self, target: &Target) -> StoreResult<Connection> {
        use rusqlite::OpenFlags;
        let path = self.device_store()?.connection().path().filter(|path| !path.is_empty()).ok_or_else(|| error("device-path"))?;
        let db = crate::sqlite_open::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        db.busy_timeout(std::time::Duration::ZERO)?;
        db.execute_batch("BEGIN IMMEDIATE").map_err(|failure| match failure {
            rusqlite::Error::SqliteFailure(ref code, _) if matches!(code.code, rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked) => StoreError::CommitBusy,
            failure => failure.into(),
        })?;
        let owned = super::generation::committing_conversations(&db, &self.connection)?;
        if owned.iter().any(|owned| owned.character_id == target.character_id && owned.conversation_id == target.conversation_id) {
            return Err(error("protected-target"));
        }
        Ok(db)
    }

    pub(crate) fn script_resolve(&mut self, attempt: &FrozenAttempt) -> StoreResult<Resolution> {
        if self.database_path != attempt.database_path { return Ok(Resolution::Unresolved(RecoveryIssue::StoreMismatch)); }
        if super::lww::commit_intent_digest(&attempt.commit)? != attempt.digest { return Err(error("attempt-integrity")); }
        let recovered = self.lww_recover_intents();
        let request = attempt.commit.request_id.as_deref().ok_or_else(|| error("missing-request"))?;
        let receipt: Option<(String, i64)> = self.connection.query_row(
            "SELECT digest,revision FROM lww_requests WHERE request_id=?1", [request], |row| Ok((row.get(0)?, row.get(1)?))).optional()?;
        let device = self.device_store()?.connection();
        let pending: bool = device.query_row("SELECT EXISTS(SELECT 1 FROM lww_intents WHERE request_id=?1)", [request], |row| row.get(0))?;
        if let Some((digest, revision)) = receipt {
            if digest != attempt.digest || attempt.commit.expected_revision.checked_add(1) != Some(revision) {
                return Ok(Resolution::Unresolved(RecoveryIssue::Integrity));
            }
            if !pending { return Ok(Resolution::Committed(revision)); }
        }
        if pending {
            let quarantined: bool = device.query_row(
                "SELECT EXISTS(SELECT 1 FROM lww_intent_failures WHERE request_id=?1 AND quarantined=1)", [request], |row| row.get(0))?;
            return Ok(Resolution::Unresolved(if quarantined { RecoveryIssue::Quarantined }
                else if recovered.is_err_and(|error| error.is_busy() || matches!(error, StoreError::SnapshotReleased)) { RecoveryIssue::Busy }
                else { RecoveryIssue::Failed }));
        }
        if self.lww_request_unreserved(request)? { return Ok(Resolution::NotCommitted); }
        Ok(Resolution::Unresolved(RecoveryIssue::Integrity))
    }
}

pub(crate) fn stored_variable(metadata: &Value, key: &str) -> Option<Value> {
    metadata.get("scriptstate")?.get(format!("${key}")).cloned()
}

pub(crate) fn owned_value_bytes(value: &Value) -> usize {
    use std::mem::size_of;
    size_of::<Value>().saturating_add(match value {
        Value::String(value) => value.capacity(),
        Value::Array(values) => values.capacity().saturating_mul(size_of::<Value>())
            .saturating_add(values.iter().map(owned_value_bytes).sum::<usize>()),
        Value::Object(values) => values.iter().map(|(key, value)| key.capacity()
            .saturating_add(size_of::<String>()).saturating_add(owned_value_bytes(value))
            .saturating_add(8 * size_of::<usize>())).sum(),
        _ => 0,
    })
}

fn commit_bytes(commit: &WorkingSetCommit) -> usize {
    use std::mem::size_of;
    let mut bytes = size_of::<FrozenAttempt>() + commit.request_id.as_ref().map_or(0, String::capacity);
    if let Some(ranges) = &commit.conversations {
        bytes += ranges.capacity() * size_of::<ConversationMutation>();
        for range in ranges {
            if let ConversationMutation::ReplaceRange { character_id, conversation_id, messages, .. } = range {
                bytes += character_id.capacity() + conversation_id.capacity()
                    + messages.capacity() * size_of::<Value>() + messages.iter().map(owned_value_bytes).sum::<usize>();
            }
        }
    }
    if let Some(mutations) = &commit.unit_mutations {
        bytes += mutations.capacity() * size_of::<super::lww::UnitMutation>();
        for mutation in mutations {
            bytes += match mutation {
                super::lww::UnitMutation::Set { key, value } => key.as_str().len() * 2 + owned_value_bytes(value),
                super::lww::UnitMutation::Delete { key } => key.as_str().len() * 2,
            };
        }
    }
    bytes
}

pub(crate) fn object_mut(value: &mut Value) -> StoreResult<&mut Map<String, Value>> {
    value.as_object_mut().ok_or_else(|| error("invalid-message"))
}

/// The library, how many points still pass, the write, and where it was made.
#[cfg(test)]
type ReviewWrite = (std::path::PathBuf, usize, Option<Box<dyn FnOnce() + Send>>, Option<&'static str>);
#[cfg(test)]
static REVIEW_WRITES: std::sync::Mutex<Vec<ReviewWrite>> = std::sync::Mutex::new(Vec::new());

#[cfg(test)]
impl PersistentStore {
    /// Another connection commits at the (`skip` + 1)th point of this library.
    pub(crate) fn review_write_at(&self, skip: usize) {
        let mut other = self.open_native_job_store().unwrap();
        REVIEW_WRITES.lock().unwrap().push((self.database_path.clone(), skip, Some(Box::new(move || {
            let expected_revision = other.revision().unwrap();
            let stored = other.commit(&WorkingSetCommit { expected_revision, root_mutations: Some(vec![super::RootMutation::Set {
                key: "globalChatVariables".into(), value: serde_json::json!({ "toggle_other": "1" }) }]), ..Default::default() });
            if let Err(error) = stored { println!("REVIEW the other write failed: {error:?}"); }
        })), None));
    }
    pub(crate) fn review_written_at(&self) -> Option<&'static str> {
        REVIEW_WRITES.lock().unwrap().iter().find(|write| write.0 == self.database_path).and_then(|write| write.3)
    }
    pub(crate) fn review_point(&self, place: &'static str) {
        let due = REVIEW_WRITES.lock().unwrap().iter_mut().find(|write| write.0 == self.database_path).and_then(|write| {
            if write.2.is_none() { return None; }
            if write.1 > 0 { write.1 -= 1; return None; }
            write.3 = Some(place);
            write.2.take()
        });
        if let Some(write) = due { write(); }
    }
    pub(crate) fn review_readers(&self) -> usize { self.active_readers.active_count() }
    pub(crate) fn review_log(&self) -> u64 {
        let mut path = self.database_path.clone().into_os_string();
        path.push("-wal");
        std::fs::metadata(path).map_or(0, |file| file.len())
    }
}

#[cfg(test)]
#[path = "../native_script/store_tests.rs"]
mod tests;
