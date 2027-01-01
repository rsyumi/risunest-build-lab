//! The reads a page needs to take over what a command committed, made on one lease that the command answers with.
//! The page names the lease and the reads it knows of. The changed units add the fields they name.

use super::commands::{with_store_for_read_admitted, RendererOperationGuard};
use super::content_change_index::ContentKey;
use super::{snapshot, ConversationWindowQuery, PersistentStore, PersistentStoreState, RootSelection, StoreError, StoreResult, StoredJson};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::Arc;

/// The most bytes of read values that one answer carries.
const MAX_HELD_BYTES: usize = 1024 * 1024;
const MAX_HELD_READS: usize = 128;
/// The ended lease names that are kept. A page ends a few for each send.
const MAX_ENDED_NAMES: usize = 64;

/// The lease names of takeovers that their page ended last. The IPC can run a command a second time, and one that comes
/// to its takeover after the end must not lease a revision that nobody would release.
#[derive(Default)]
pub(super) struct EndedTakeovers(VecDeque<String>);

impl EndedTakeovers {
    /// Whether `lease` is the name of a takeover.
    pub(super) fn note(&mut self, lease: &str) -> bool {
        if !is_takeover_name(lease) { return false; }
        if self.0.len() == MAX_ENDED_NAMES { self.0.pop_front(); }
        self.0.push_back(lease.to_owned());
        true
    }
}

/// Unlike the name of any other lease, that of a takeover has no revision.
fn is_takeover_name(lease: &str) -> bool {
    lease.strip_prefix("snapshot-").is_some_and(|id| id.len() == 36 && uuid::Uuid::parse_str(id).is_ok())
}

/// One read, named by all of its arguments. Its value answers a read of exactly these.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "read", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub(crate) enum HeldQuery {
    WorkingSetChanges { after_revision: i64, after_key: Option<ContentKey>, limit: usize },
    ConversationMetadata { character_id: String, conversation_id: String },
    ConversationWindow { query: ConversationWindowQuery },
    RootSelection { selection: RootSelection },
    CharacterFields { id: String, fields: Vec<String> },
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct TakeoverRequest {
    /// `snapshot-` and an ID the page made, so that it can release a lease whose answer never reached it.
    lease: String,
    document: Option<String>,
    reads: Vec<HeldQuery>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HeldRead {
    #[serde(flatten)]
    query: HeldQuery,
    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<StoredJson>,
    /// The read was too large or failed, which says nothing about what the revision holds.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    left_out: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Takeover {
    lease: String,
    revision: i64,
    library_identity: String,
    reads: Vec<HeldRead>,
}

/// A command's reply with what its page takes the commit over from.
#[derive(Debug, Serialize)]
pub(crate) struct WithTakeover<T> {
    #[serde(flatten)]
    reply: T,
    #[serde(skip_serializing_if = "Option::is_none")]
    takeover: Option<Takeover>,
}

impl<T> WithTakeover<T> {
    pub(crate) fn none(reply: T) -> Self { Self { reply, takeover: None } }

    /// `committed` names the revision the command reached and the units it changed. The commit stands whatever happens
    /// here: without an answer the page leases and reads by itself.
    pub(crate) fn new(state: &PersistentStoreState, permit: &RendererOperationGuard, request: Option<TakeoverRequest>, reply: T,
        committed: impl FnOnce(&T) -> Option<(i64, &[String])>) -> Self {
        let takeover = request.and_then(|request| {
            let (revision, units) = committed(&reply)?;
            with_store_for_read_admitted(state, permit, |store| {
                state.refuse_replaced_document(request.document.as_deref())?;
                store.hold_takeover(&request, revision, units, MAX_HELD_BYTES)
            })
            .map_err(|error| crate::nlog!("warn", "A commit goes to its page without the reads of its takeover: {error}"))
            .ok()
        });
        Self { reply, takeover }
    }
}

/// The reads that the changed units name: root fields and the fields of a character.
fn unit_reads(units: &[String]) -> Vec<HeldQuery> {
    fn add(fields: &mut Vec<String>, field: &str) {
        if !fields.iter().any(|known| known == field) { fields.push(field.to_owned()); }
    }
    let mut root = Vec::new();
    let mut characters: Vec<(String, Vec<String>)> = Vec::new();
    for unit in units {
        let Ok(parts) = serde_json::from_str::<Vec<String>>(unit) else { continue };
        match parts.iter().map(String::as_str).collect::<Vec<_>>()[..] {
            // A selection leaves the account out.
            ["root", field] if field != "account" => add(&mut root, field),
            ["character", id, field] => {
                let at = characters.iter().position(|(known, _)| known == id).unwrap_or_else(|| {
                    characters.push((id.to_owned(), Vec::new()));
                    characters.len() - 1
                });
                add(&mut characters[at].1, field);
            }
            _ => {}
        }
    }
    let root = (!root.is_empty()).then(|| HeldQuery::RootSelection { selection: RootSelection { fields: root, ..RootSelection::default() } });
    root.into_iter().chain(characters.into_iter().map(|(id, fields)| HeldQuery::CharacterFields { id, fields })).collect()
}

impl PersistentStore {
    /// Leases the current revision, which must not be below `minimum`, under the name the page gave and reads on it.
    fn hold_takeover(&mut self, request: &TakeoverRequest, minimum: i64, units: &[String], limit: usize) -> StoreResult<Takeover> {
        let lease = &request.lease;
        if !is_takeover_name(lease) {
            return Err(StoreError::Validation { message: "takeover lease name is invalid".to_owned() });
        }
        // The page can already read through the lease of that name, or be done with it.
        if self.has_revision_lease(lease) || self.ended_takeovers.0.contains(lease) {
            return Err(StoreError::Validation { message: "takeover lease name is taken".to_owned() });
        }
        let (_, mut reader) = snapshot::acquire_revision(&self.database_path, None, Arc::clone(&self.active_readers))?;
        let revision = reader.target.revision;
        if revision < minimum {
            snapshot::close_revision(reader)?;
            return Err(StoreError::RevisionConflict { expected: minimum, actual: revision });
        }
        reader.set_name(lease);
        reader.owner = request.document.clone();
        let library_identity = reader.target.generation.clone();
        self.revision_leases.insert(lease.clone(), reader);
        let mut room = limit;
        let reads = request.reads.iter().cloned().chain(unit_reads(units)).enumerate().map(|(index, query)| {
            let value = (index < MAX_HELD_READS && room > 0).then(|| self.held_value(lease, &query).ok()).flatten()
                .filter(|value| value.get().len() <= room);
            room -= value.as_ref().map_or(0, |value| value.get().len());
            HeldRead { query, left_out: value.is_none(), value }
        }).collect();
        Ok(Takeover { lease: lease.clone(), revision, library_identity, reads })
    }

    fn held_value(&self, lease: &str, query: &HeldQuery) -> StoreResult<StoredJson> {
        fn json(value: &impl Serialize) -> StoreResult<StoredJson> { Ok(serde_json::value::to_raw_value(value)?) }
        match query {
            HeldQuery::WorkingSetChanges { after_revision, after_key, limit } =>
                json(&self.working_set_change_page(lease, *after_revision, after_key.clone(), *limit)?),
            HeldQuery::ConversationMetadata { character_id, conversation_id } =>
                json(&self.read_conversation_metadata(character_id, conversation_id, Some(lease))?),
            HeldQuery::ConversationWindow { query } => json(&self.read_stored_conversation_window(query, Some(lease))?),
            HeldQuery::RootSelection { selection } => json(&self.read_root_selection(selection, Some(lease))?),
            HeldQuery::CharacterFields { id, fields } => json(&self.read_character_fields(id, fields, Some(lease))?),
        }
    }
}

#[cfg(test)]
#[path = "takeover_tests.rs"]
mod tests;
