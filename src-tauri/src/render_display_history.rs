//! The conversation a display or another evaluation reads from one stored revision. The revision stays readable while one
//! needs it, the records are read once for all rows of a display, and a message is loaded when a script asks for it.

use super::{records::{RecordTarget, StoredFields}, DisplayReadError, DisplayRecords, DisplayTarget};
use crate::asset_lists::{AssetList, AssetLists, AssetOwner, KnownLists, ReadFrom, UnsavedLists};
use crate::native_script::lua_thread::ConversationSnapshot;
use crate::persistent_store::{ConversationWindowQuery, PersistentStore, StoreError, StoredJson};
use crate::rule_lists::{self, RuleList, RuleOwner};
use risunest_cbs_experimental::cbs::processor::{HistoryAccess, HistoryRows, HistorySearch};
use risunest_cbs_experimental::cbs::units;
use risunest_ir::json::{parse_json, stringify};
use risunest_ir::stage::StageError;
use risunest_ir::{Budget, Charge, OwnedVec, Text, Value};
use risunest_prompt::machine::PromptInput;
use risunest_records::root::{copy, is_text};
use serde::Deserialize;
use serde_json::Value as Json;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ops::Range;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant};

type Read<'a> = &'a mut dyn FnMut(&mut PersistentStore) -> Result<(), DisplayReadError>;

/// Runs a read on the open store. A display keeps it for the messages its scripts ask for later.
pub(crate) type StoreAccess = Arc<dyn Fn(Read<'_>) -> Result<(), DisplayReadError> + Send + Sync>;

pub(crate) fn with_store<T>(store: &StoreAccess, mut read: impl FnMut(&mut PersistentStore) -> Result<T, DisplayReadError>)
    -> Result<T, DisplayReadError> { let _span = risunest_ir::span!("display.with_store");
    let mut value = None;
    store(&mut |store| { value = Some(read(store)?); Ok(()) })?;
    value.ok_or(DisplayReadError::Missing("store"))
}

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> { value.lock().unwrap_or_else(PoisonError::into_inner) }

fn store_failure(error: DisplayReadError) -> StageError {
    match error {
        DisplayReadError::Stage(error) => error,
        // A script pass goes on without a rule whose text it finds invalid, but never after this.
        _ => StageError::Cancelled,
    }
}

/// The messages one store read loads.
const CHUNK_ROWS: usize = 32;
/// The stored messages a conversation keeps for its next reader.
const CACHE_BYTES: usize = 8 << 20;
/// How long after the last display its records are kept. The page does not tell when a chat is left.
const KEPT: Duration = Duration::from_secs(60);
/// A pair of frames for the next ordered row to pick up the same snapshot before its release checkpoints the store.
const ROW_GAP: Duration = Duration::from_millis(32);
/// How soon a display that waits for another one notices that it was cancelled.
pub(crate) const CANCEL_POLL: Duration = Duration::from_millis(20);

/// The root fields the Lua getters read.
const LUA_ROOT: [&str; 6] = ["personas", "selectedPersona", "authorNotePresets", "globalChatVariables", "loreBookDepth", "loreBookToken"];

#[derive(Default)]
struct Chunks { held: VecDeque<(usize, Arc<Vec<StoredJson>>, usize)>, bytes: usize }

/// The records of one conversation at one revision, as text, which every row of it parses on its own budget.
struct StoredRecords {
    /// The opening of the store they were read from.
    instance: String,
    revision: i64,
    target: RecordTarget,
    root: String,
    preset: Option<String>,
    character: String,
    conversation: String,
    total: usize,
    lua: OnceLock<Arc<ConversationSnapshot>>,
    /// The long lists that were read.
    lists: Mutex<HashMap<AssetOwner, Arc<AssetList>>>,
    /// The regex rules, which the texts hold references to.
    rules: Vec<Arc<RuleList>>,
}

impl StoredRecords {
    // The page can still replace what selects the modules of an evaluation, so that one keeps them all.
    // `known` are the rules of the records read before, which stay prepared while they are the same.
    fn read(store: &PersistentStore, target: &RecordTarget, revision: i64, lease: &str, display: bool, known: &[Arc<RuleList>])
        -> Result<Self, DisplayReadError> { let _span = risunest_ir::span!("display.records-read");
        let text = |value: &Json| serde_json::to_string(value).map_err(|_| StageError::Invalid("record".into()));
        let mut fields = StoredFields::read(store, target, true, Some(lease))?;
        if display { fields.keep_display_fields()?; }
        let mut rules = Vec::new();
        rule_lists::apart(fields.rule_lists(), RuleOwner::Stored, known, rule_lists::MAX_BYTES, &mut rules)?;
        Ok(Self {
            instance: store.instance().to_owned(), revision, target: target.clone(), root: text(&fields.root)?,
            preset: fields.preset.as_ref().map(text).transpose()?, character: text(&fields.character)?,
            conversation: text(&fields.conversation)?, total: fields.total, lua: OnceLock::new(), lists: Mutex::default(), rules,
        })
    }

    fn are_of(&self, target: &RecordTarget, revision: i64) -> bool { self.revision == revision && self.target == *target }
}

/// The revision a conversation is read at, and who ends the lease on it.
#[derive(Clone, Copy)]
enum ReadAt<'a> {
    /// The displays of a page, which share the lease.
    Display(i64),
    /// The page holds this lease and releases it.
    Lent(i64, &'a str),
    /// One evaluation of the revision, or of the latest one.
    Evaluation(Option<i64>),
}

/// Who ends a lease.
#[derive(Clone, Copy, PartialEq)]
enum LeaseOwner { Displays, Page, Evaluation }

struct Lease {
    store: StoreAccess,
    name: String,
    owner: LeaseOwner,
}

/// The records of a conversation while a lease keeps its messages readable.
pub(crate) struct StoredConversation {
    lease: Arc<Lease>,
    records: Arc<StoredRecords>,
    known: Arc<KnownLists>,
    chunks: Mutex<Chunks>,
    /// Why the store last refused a read. The engines only carry that they were stopped.
    failure: Mutex<Option<StoreError>>,
}

impl Drop for Lease {
    fn drop(&mut self) {
        if self.name.is_empty() { return; }
        let (store, lease) = (self.store.clone(), std::mem::take(&mut self.name));
        let release = move || { let _ = with_store(&store, |store| {
            if store.has_revision_lease(&lease) { store.release_revision(&lease)?; }
            Ok(())
        }); };
        match self.owner {
            LeaseOwner::Page => {}
            LeaseOwner::Evaluation => release(),
            // The last display can end while its owner holds a lock the store's user waits for, so another thread releases.
            LeaseOwner::Displays => { let _ = std::thread::Builder::new().name("render-display-lease".into()).spawn(release); }
        }
    }
}

#[derive(Default)]
struct Known {
    /// A reset or suspension during a read prevents that reader from filling the cache again.
    epoch: u32,
    /// The conversation the displays read last, while one of them still reads it.
    open: Weak<StoredConversation>,
    /// Its records, for the rows that start after the others ended.
    records: Option<Arc<StoredRecords>>,
    /// Only for the revision of `records`. A page-owned lease never waits here.
    next: Option<(Instant, Arc<Lease>)>,
    /// The conversation read last through a lease of the page.
    lent: Weak<StoredConversation>,
    /// When a display opened the conversation last.
    used: Option<Instant>,
    /// The thread that lets go of the lease and, later, the records.
    resting: Option<std::thread::Thread>,
    /// Whether a display reads a conversation from the store.
    reading: bool,
}

impl Known {
    /// The open conversation of these records, which `lent` may name the lease of.
    fn opened(&self, target: &RecordTarget, revision: i64, lent: Option<&str>) -> Option<Arc<StoredConversation>> {
        let open = if lent.is_some() { &self.lent } else { &self.open }.upgrade()?;
        (open.records.are_of(target, revision) && !open.is_released() && lent.is_none_or(|lease| open.lease.name == lease)).then_some(open)
    }
}

/// The conversation the displays read last.
pub(crate) struct Conversations { known: Arc<Mutex<Known>>, read: Condvar, kept: Duration, row_gap: Duration }

impl Default for Conversations {
    fn default() -> Self { Self { known: Arc::default(), read: Condvar::new(), kept: KEPT, row_gap: ROW_GAP } }
}

/// The only read of a conversation. Its end, a failure included, lets the next display go on.
struct Reading<'a>(&'a Conversations);

impl Drop for Reading<'_> {
    fn drop(&mut self) {
        lock(&self.0.known).reading = false;
        self.0.read.notify_all();
    }
}

impl Conversations {
    #[cfg(test)]
    pub(crate) fn kept_for(kept: Duration) -> Self { Self { kept, ..Self::default() } }

    #[cfg(test)]
    pub(crate) fn with_row_gap(row_gap: Duration) -> Self { Self { row_gap, ..Self::default() } }

    // The page-load hook takes the lock on the main thread, so it is not held while the store is read.
    // `lent` is a lease the page holds on the revision, which the store may have left.
    pub(crate) fn open(&self, store: &StoreAccess, target: &DisplayTarget<'_>, revision: i64, lent: Option<&str>, budget: &Budget)
        -> Result<Arc<StoredConversation>, DisplayReadError> {
        self.open_records(store, &target.into(), revision, lent, budget)
    }

    fn open_records(&self, store: &StoreAccess, target: &RecordTarget, revision: i64, lent: Option<&str>, budget: &Budget)
        -> Result<Arc<StoredConversation>, DisplayReadError> { let _span = risunest_ir::span!("display.open_records");
        let mut known = lock(&self.known);
        let epoch = known.epoch;
        known.used = Some(Instant::now());
        // The displays of a chat start together, and what one of them reads serves the others.
        loop {
            if let Some(open) = known.opened(target, revision, lent) { return Ok(open); }
            if !known.reading { break; }
            budget.check()?;
            known = self.read.wait_timeout(known, CANCEL_POLL).unwrap_or_else(PoisonError::into_inner).0;
        }
        known.reading = true;
        let records = known.records.clone();
        let next = known.next.take().filter(|(opened, _)| lent.is_none() && opened.elapsed() < self.row_gap);
        drop(known);
        let _reading = Reading(self);
        let at = lent.map_or(ReadAt::Display(revision), |lease| ReadAt::Lent(revision, lease));
        let open = Arc::new(StoredConversation::read(store, target, at, records, next.map(|(_, lease)| lease))?);
        let mut known = lock(&self.known);
        if known.epoch == epoch {
            if lent.is_some() { known.lent = Arc::downgrade(&open); } else { known.open = Arc::downgrade(&open); }
            // A lent revision can be an older one, which only stands in for records of the conversation that are not held.
            if lent.is_none() || known.records.as_ref().is_none_or(|held| held.target != *target) { known.records = Some(open.records.clone()); }
            if known.resting.is_none() { known.resting = self.rest(); }
            if lent.is_none() {
                if let Some(thread) = &known.resting {
                    thread.unpark();
                    known.next = Some((Instant::now(), open.lease.clone()));
                }
            }
        }
        Ok(open)
    }

    /// A new lease can have an earlier deadline than the records, so its reader wakes this thread.
    fn rest(&self) -> Option<std::thread::Thread> {
        let (known, kept, row_gap) = (Arc::downgrade(&self.known), self.kept, self.row_gap);
        std::thread::Builder::new().name("render-display-rest".into()).spawn(move || {
            let mut left = kept;
            loop {
                std::thread::park_timeout(left);
                let Some(known) = known.upgrade() else { return };
                let mut known = lock(&known);
                left = known.used.map_or(Duration::ZERO, |used| kept.saturating_sub(used.elapsed()));
                if let Some((opened, _)) = &known.next {
                    let wait = row_gap.saturating_sub(opened.elapsed());
                    if wait.is_zero() || left.is_zero() { known.next = None; }
                    else { left = left.min(wait); }
                }
                if !left.is_zero() { continue; }
                known.resting = None;
                let records = known.records.take();
                drop(known);
                drop(records);
                return crate::heap_trim::soon();
            }
        }).ok().map(|handle| handle.thread().clone())
    }

    /// Lets go of the records at once. A display that runs keeps its own.
    pub(crate) fn release(&self) {
        let mut known = lock(&self.known);
        known.epoch = known.epoch.wrapping_add(1);
        known.next = None;
        let records = known.records.take();
        drop(known);
        if records.is_none() { return; }
        drop(records);
        crate::heap_trim::soon();
    }

    #[cfg(test)]
    pub(crate) fn age_idle_lease(&self, elapsed: Duration) {
        if let Some((opened, _)) = &mut lock(&self.known).next {
            *opened -= elapsed;
        }
    }

    #[cfg(test)]
    pub(crate) fn lease(&self) -> Option<String> {
        let known = lock(&self.known);
        known.open.upgrade().map(|open| open.lease.name.clone()).or_else(|| known.next.as_ref().map(|(_, lease)| lease.name.clone()))
    }

    /// A page load ends every lease.
    pub(crate) fn reset(&self) {
        let mut known = lock(&self.known);
        *known = Known { epoch: known.epoch.wrapping_add(1), resting: known.resting.take(), reading: known.reading, ..Known::default() };
    }
}

impl StoredConversation {
    fn read(access: &StoreAccess, target: &RecordTarget, at: ReadAt<'_>, held: Option<Arc<StoredRecords>>, mut next: Option<Arc<Lease>>)
        -> Result<Self, DisplayReadError> { let _span = risunest_ir::span!("display.history-read");
        with_store(access, |store| {
            let (revision, owner) = match at {
                ReadAt::Display(revision) => (revision, LeaseOwner::Displays),
                ReadAt::Lent(revision, _) => (revision, LeaseOwner::Page),
                ReadAt::Evaluation(Some(revision)) => (revision, LeaseOwner::Evaluation),
                ReadAt::Evaluation(None) => (store.revision()?, LeaseOwner::Evaluation),
            };
            let current = held.as_ref().filter(|held| held.instance == store.instance() && held.are_of(target, revision));
            // After the last row ended, a save may have advanced the store or a reset may have closed the snapshot.
            if let (Some(lease), Some(records)) = (&next, current) {
                if store.has_revision_lease(&lease.name) && store.revision()? == revision {
                    store.asset_lists().open(target.character_id.as_deref());
                    return Ok(Self { lease: lease.clone(), records: records.clone(), known: store.asset_lists().clone(),
                        chunks: Mutex::default(), failure: Mutex::default() });
                }
            }
            // Let the WAL truncate between revisions, unless an earlier row still needs its snapshot.
            if let Some(lease) = next.as_mut().and_then(Arc::get_mut) {
                if store.has_revision_lease(&lease.name) { store.release_revision(&std::mem::take(&mut lease.name))?; }
            }
            let lease = match at {
                ReadAt::Lent(_, lease) if lease.starts_with(&format!("snapshot-{revision}-")) => lease.to_owned(),
                ReadAt::Lent(..) => return Err(DisplayReadError::Missing("revision")),
                _ => match store.acquire_revision(revision) {
                    Ok(lease) => lease.lease,
                    // The page captured an older revision and captures again.
                    Err(StoreError::RevisionConflict { .. }) => return Err(DisplayReadError::Missing("display-stale")),
                    Err(error) => return Err(error.into()),
                },
            };
            let records = match current {
                Some(held) => Ok(held.clone()),
                None => StoredRecords::read(store, target, revision, &lease, owner != LeaseOwner::Evaluation,
                    held.as_ref().map_or(&[], |held| &held.rules)).map(Arc::new),
            };
            let records = match records {
                Ok(records) => records,
                Err(error) => {
                    if owner != LeaseOwner::Page { let _ = store.release_revision(&lease); }
                    return Err(error);
                }
            };
            let known = store.asset_lists().clone();
            known.open(target.character_id.as_deref());
            let lease = Arc::new(Lease { store: access.clone(), name: lease, owner });
            Ok(Self { lease, records, known, chunks: Mutex::default(), failure: Mutex::default() })
        })
    }

    /// Opens the records for one evaluation, which reads them at `revision` or at the latest one until it drops them.
    pub(crate) fn evaluation(store: &StoreAccess, target: &RecordTarget, revision: Option<i64>) -> Result<Arc<Self>, DisplayReadError> {
        Ok(Arc::new(Self::read(store, target, ReadAt::Evaluation(revision), None, None)?))
    }

    pub(crate) fn revision(&self) -> i64 { self.records.revision }

    pub(crate) fn known_lists(&self) -> &KnownLists { &self.known }

    /// The lists of regex rules that the records refer to, by position.
    pub(crate) fn rules(&self) -> &[Arc<RuleList>] { &self.records.rules }

    /// Whether the store ended the lease, after which nothing more can be read at the revision.
    fn is_released(&self) -> bool { *lock(&self.failure) == Some(StoreError::SnapshotReleased) }

    /// What ended an evaluation that `error` stopped: the store may have refused one of its reads.
    pub(crate) fn failure(&self, error: StageError) -> DisplayReadError {
        if error != StageError::Cancelled { return error.into(); }
        match &*lock(&self.failure) {
            Some(StoreError::SnapshotReleased) => DisplayReadError::Missing("display-stale"),
            Some(failure) => failure.clone().into(),
            None => error.into(),
        }
    }

    /// Runs a read at the revision of the records.
    pub(crate) fn with_lease<T>(&self, mut read: impl FnMut(&PersistentStore, &str) -> Result<T, DisplayReadError>) -> Result<T, DisplayReadError> {
        let result = with_store(&self.lease.store, |store| read(store, &self.lease.name));
        if let Err(DisplayReadError::Store(error)) = &result {
            let mut failure = lock(&self.failure);
            if *failure != Some(StoreError::SnapshotReleased) { *failure = Some(error.clone()); }
        }
        result
    }

    /// The records on `budget`, without the messages.
    pub(crate) fn input(&self, budget: &Budget) -> Result<PromptInput, DisplayReadError> { let _span = risunest_ir::span!("display.input");
        Ok(PromptInput {
            assets: Default::default(),
            history: None,
            root: parse_json(&self.records.root, budget)?,
            preset: self.records.preset.as_deref().map(|preset| parse_json(preset, budget)).transpose()?,
            character: parse_json(&self.records.character, budget)?,
            conversation: parse_json(&self.records.conversation, budget)?,
            history_start: None, history_ended_at_all_before: false, continue_instruction: false,
        })
    }

    /// The records on `budget`, with `history` in place of the messages.
    pub(crate) fn display(&self, history: History, budget: &Budget) -> Result<DisplayRecords, DisplayReadError> {
        Ok(DisplayRecords { input: self.input(budget)?, messages: Vec::new(), prepared: None, history: Some(history) })
    }

    // Rows of one conversation read the same recent messages, so a chunk outlives its reader up to the cap.
    fn chunk(&self, start: usize) -> Result<Arc<Vec<StoredJson>>, DisplayReadError> { let _span = risunest_ir::span!("display.chunk");
        let mut chunks = lock(&self.chunks);
        if let Some(at) = chunks.held.iter().position(|(held, ..)| *held == start) {
            let chunk = chunks.held.remove(at).expect("held chunk");
            let rows = chunk.1.clone();
            chunks.held.push_back(chunk);
            return Ok(rows);
        }
        let limit = CHUNK_ROWS.min(self.records.total - start);
        let RecordTarget { character_id: Some(character_id), conversation_id: Some(conversation_id), .. } = &self.records.target
            else { return Err(DisplayReadError::Missing("conversation")) };
        let query = ConversationWindowQuery {
            character_id: character_id.clone(), conversation_id: conversation_id.clone(), start_index: Some(start as i64),
            limit: Some(limit as i64), anchor_message_id: None, anchor_occurrence: None, before: None, after: None, skip_parser_work: None,
        };
        let window = self.with_lease(|store, lease| Ok(store.read_stored_conversation_window(&query, Some(lease))?))?
            .ok_or(DisplayReadError::Missing("conversation"))?.value;
        if window.messages.len() != limit { return Err(DisplayReadError::Missing("window")); }
        let bytes = window.messages.iter().map(|row| row.get().len()).sum();
        let rows = Arc::new(window.messages);
        chunks.bytes += bytes;
        chunks.held.push_back((start, rows.clone(), bytes));
        while chunks.bytes > CACHE_BYTES {
            let Some((_, _, bytes)) = chunks.held.pop_front() else { break };
            chunks.bytes -= bytes;
        }
        Ok(rows)
    }

    /// The list a reference in the records stands for. The rows share it.
    pub(crate) fn list(&self, owner: AssetOwner) -> Result<Arc<AssetList>, StageError> { let _span = risunest_ir::span!("display.asset-list");
        let mut lists = lock(&self.records.lists);
        if let Some(list) = lists.get(&owner) { return Ok(list.clone()); }
        let RecordTarget { character_id, conversation_id, .. } = &self.records.target;
        let (character_id, conversation_id) = (character_id.as_deref(), conversation_id.as_deref());
        let from = ReadFrom { revision: self.records.revision,
            conversation_id: conversation_id.filter(|_| owner == AssetOwner::LocalLore).map(str::to_owned) };
        let list = self.known.list(character_id, owner, from, || {
            self.with_lease(|store, lease| store.read_long_list(character_id, conversation_id, owner, Some(lease))?
                .ok_or(DisplayReadError::Missing("asset-list"))).map_err(store_failure)
        })?;
        lists.insert(owner, list.clone());
        Ok(list)
    }

    /// The records the display's Lua listeners read, without a chat's variables or messages. The rows share them.
    pub(crate) fn lua(self: &Arc<Self>, input: &PromptInput) -> Result<Arc<ConversationSnapshot>, StageError> { let _span = risunest_ir::span!("display.lua");
        if let Some(snapshot) = self.records.lua.get() { return Ok(snapshot.clone()); }
        let json = |text: &str| serde_json::from_str::<Json>(text).map_err(|_| StageError::Invalid("record".into()));
        let budget = Budget::new(risunest_ir::Limits {
            max_owned_bytes: 64 << 20, max_json_bytes: 64 << 20, max_text_units: 16 << 20, max_values: 1 << 20, max_depth: 128, max_work: 1 << 31,
        }, Arc::default())?;
        let lists = AssetLists::new(self.clone(), UnsavedLists::default());
        let records = crate::cbs_records::read(input, Some(&lists), false, &budget, |_, _| Ok(None))?;
        let database = records.database;
        let stored = json(&self.records.root)?;
        let mut root = serde_json::Map::new();
        for field in LUA_ROOT { if let Some(value) = stored.get(field) { root.insert(field.into(), value.clone()); } }
        drop(stored);
        // The getters read the effective settings under their root names.
        for (field, value) in [("username", &records.user), ("personaPrompt", &database.persona_prompt),
            ("templateDefaultVariables", &database.template_default_variables)] {
            root.insert(field.into(), String::from_utf16_lossy(value).into());
        }
        root.insert("maxContext".into(), database.max_context.into());
        let mut conversation = json(&self.records.conversation)?;
        if let Some(fields) = conversation.as_object_mut() { fields.remove("scriptstate"); }
        let modules = crate::script_records::selected_modules(input, &budget)?;
        let mut module_lore = Vec::new();
        for module in modules.records() {
            if let Some(lorebook) = module.get(b"lorebook", &budget)? { module_lore.push(copy(lorebook, &budget)?); }
        }
        let snapshot = ConversationSnapshot { character: json(&self.records.character)?, conversation, root: Json::Object(root),
            module_lore: module_lore.into(), ..ConversationSnapshot::default() };
        Ok(self.records.lua.get_or_init(|| Arc::new(snapshot)).clone())
    }
}

#[cfg(test)]
pub(crate) fn shared(store: PersistentStore) -> (Arc<Mutex<PersistentStore>>, StoreAccess) {
    let store = Arc::new(Mutex::new(store));
    let access = store.clone();
    (store, Arc::new(move |read| read(&mut lock(&access))))
}

/// The records of a stored conversation that loads its messages on demand.
#[cfg(test)]
pub(crate) fn opened(store: PersistentStore, target: &DisplayTarget<'_>, budget: &Budget) -> Result<DisplayRecords, DisplayReadError> {
    let revision = store.revision()?;
    let stored = Conversations::default().open(&shared(store).1, target, revision, None, budget)?;
    stored.display(History::new(stored.clone(), stored.records.total, &[])?, budget)
}

/// The page's messages the store does not hold yet. Its presence lets the display read the history itself.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UnsavedHistory {
    pub(crate) edits: Vec<UnsavedRange>,
    /// A lease the page holds on the revision, for a display that outlives it.
    pub(crate) lease: Option<String>,
}

/// The conversation when the row's scripts start, which a row before it may have changed.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct CurrentHistory {
    /// The revision `edits` are changes of.
    pub(crate) revision: i64,
    /// The message count with the unsaved changes.
    pub(crate) total_messages: usize,
    pub(crate) edits: Vec<UnsavedRange>,
}

/// `messages` in place of `deleteCount` messages from `start`, as the ranges before it left the conversation.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct UnsavedRange {
    start: usize,
    delete_count: usize,
    messages: Vec<Json>,
}

/// Messages in a row from one place: the stored ones from an index on, or the page's.
#[derive(Clone)]
enum Run { Stored(Range<usize>), Unsaved(Vec<Arc<str>>) }

impl Run {
    fn len(&self) -> usize { match self { Self::Stored(rows) => rows.len(), Self::Unsaved(rows) => rows.len() } }

    fn split_off(&mut self, at: usize) -> Self {
        match self {
            Self::Stored(rows) => {
                let tail = rows.start + at..rows.end;
                rows.end = tail.start;
                Self::Stored(tail)
            }
            Self::Unsaved(rows) => Self::Unsaved(rows.split_off(at)),
        }
    }
}

// Cuts the runs at message `at` and returns the run that starts there.
fn cut(runs: &mut Vec<Run>, at: usize) -> Option<usize> {
    let mut start = 0;
    for index in 0..runs.len() {
        if start == at { return Some(index); }
        let len = runs[index].len();
        if at < start + len {
            let tail = runs[index].split_off(at - start);
            runs.insert(index + 1, tail);
            return Some(index + 1);
        }
        start += len;
    }
    (start == at).then_some(runs.len())
}

enum RowText { Stored(Arc<Vec<StoredJson>>, usize), Changed(Arc<str>) }

impl RowText {
    fn get(&self) -> &str {
        match self { Self::Stored(rows, at) => rows[*at].get(), Self::Changed(row) => row }
    }
}

/// A conversation as one display sees it: the stored messages, the page's unsaved ones and what the display changed.
#[derive(Clone)]
pub(crate) struct History {
    stored: Arc<StoredConversation>,
    total: usize,
    /// The stored and unsaved messages, each run with the index after it.
    runs: Arc<Vec<(usize, Run)>>,
    changed: BTreeMap<usize, Arc<str>>,
    /// Counts the display's changes, so a prepared parse knows when its rows are old.
    version: u64,
}

/// JSON of `messages` in place of `delete_count` messages from `start`, or of all from there on without a count.
pub(crate) struct MessageRange { pub(crate) start: usize, pub(crate) delete_count: Option<usize>, pub(crate) messages: Vec<Arc<str>> }

impl History {
    pub(crate) fn new(stored: Arc<StoredConversation>, total: usize, edits: &[UnsavedRange]) -> Result<Self, DisplayReadError> {
        let history = Self::edited(stored, edits.iter().map(|edit| {
            let messages = edit.messages.iter().map(|message| {
                if !message.is_object() { return Err(DisplayReadError::Missing("display-edits")); }
                Ok(serde_json::to_string(message).map_err(|_| StageError::Invalid("record".into()))?.into())
            }).collect::<Result<_, _>>()?;
            Ok(MessageRange { start: edit.start, delete_count: Some(edit.delete_count), messages })
        }))?;
        // The edits are not changes of this revision, or the page went on since it captured them.
        if history.total != total { return Err(DisplayReadError::Missing("display-stale")); }
        Ok(history)
    }

    /// The stored messages after `edits`, each of which counts from the messages the ones before it left.
    pub(crate) fn edited(stored: Arc<StoredConversation>, edits: impl IntoIterator<Item = Result<MessageRange, DisplayReadError>>)
        -> Result<Self, DisplayReadError> {
        let mut runs = vec![Run::Stored(0..stored.records.total)];
        for edit in edits {
            let MessageRange { start, delete_count, messages } = edit?;
            let first = cut(&mut runs, start);
            let end = match delete_count {
                Some(count) => start.checked_add(count).and_then(|end| cut(&mut runs, end)),
                None => Some(runs.len()),
            };
            let (Some(first), Some(end)) = (first, end) else { return Err(DisplayReadError::Missing("display-edits")) };
            runs.splice(first..end, (!messages.is_empty()).then_some(Run::Unsaved(messages)));
        }
        let mut total = 0;
        let runs: Vec<_> = runs.into_iter().map(|run| { total += run.len(); (total, run) }).collect();
        Ok(Self { stored, total, runs: Arc::new(runs), changed: BTreeMap::new(), version: 0 })
    }

    /// The same conversation as the page has it now.
    pub(crate) fn renew(&self, conversations: &Conversations, current: &CurrentHistory, budget: &Budget) -> Result<Self, DisplayReadError> {
        let (open, records) = (&self.stored, &self.stored.records);
        let stored = if records.revision == current.revision { open.clone() }
            else { conversations.open_records(&open.lease.store, &records.target, current.revision, None, budget)? };
        Self::new(stored, current.total_messages, &current.edits)
    }

    /// Whether the message at `index` still is the one the page names.
    pub(crate) fn is_message(&self, index: usize, chat_id: Option<&str>) -> Result<bool, StageError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Id { chat_id: Option<Json> }
        if index >= self.total { return Ok(false); }
        let Some(expected) = chat_id else { return Ok(true) };
        let id = serde_json::from_str::<Id>(self.text(index)?.get()).map_err(|_| StageError::Invalid("record".into()))?;
        Ok(id.chat_id.as_ref().and_then(Json::as_str) == Some(expected))
    }

    pub(crate) fn stored(&self) -> &Arc<StoredConversation> { &self.stored }

    pub(crate) fn len(&self) -> usize { self.total }

    fn text(&self, index: usize) -> Result<RowText, StageError> {
        if let Some(row) = self.changed.get(&index) { return Ok(RowText::Changed(row.clone())); }
        let Some((end, run)) = self.runs.get(self.runs.partition_point(|(end, _)| *end <= index)).filter(|_| index < self.total)
            else { return Err(StageError::Invalid("display-row".into())) };
        let at = index - (end - run.len());
        let index = match run {
            Run::Stored(rows) => rows.start + at,
            Run::Unsaved(rows) => return Ok(RowText::Changed(rows[at].clone())),
        };
        let start = index - index % CHUNK_ROWS;
        match self.stored.chunk(start) {
            Ok(rows) => Ok(RowText::Stored(rows, index - start)),
            Err(error) => Err(store_failure(error)),
        }
    }

    /// Where the lists the stored records refer to are.
    pub(crate) fn lists(&self) -> AssetLists { AssetLists::new(self.stored.clone(), UnsavedLists::default()) }

    pub(crate) fn value(&self, index: usize, budget: &Budget) -> Result<Value, StageError> { Ok(parse_json(self.text(index)?.get(), budget)?) }

    pub(crate) fn json(&self, index: usize) -> Result<Json, StageError> {
        serde_json::from_str(self.text(index)?.get()).map_err(|_| StageError::Invalid("record".into()))
    }

    /// A message's role without the rest of it.
    pub(crate) fn role(&self, index: usize) -> Result<Option<Json>, StageError> {
        #[derive(Deserialize)]
        struct Role { role: Option<Json> }
        serde_json::from_str::<Role>(self.text(index)?.get()).map(|row| row.role).map_err(|_| StageError::Invalid("record".into()))
    }

    pub(crate) fn values(&self, range: Range<usize>, budget: &Budget) -> Result<Value, StageError> {
        let mut rows = OwnedVec::new(budget)?;
        for index in range { rows.push(self.value(index, budget)?)?; }
        Ok(Value::Array(rows))
    }

    fn change(&mut self, index: usize, message: &Value, budget: &Budget) -> Result<(), StageError> {
        let text = stringify(message, budget)?.ok_or(StageError::Invalid("record".into()))?;
        // `JSON.stringify` escapes an isolated surrogate, so the text always has a UTF-8 form.
        self.changed.insert(index, text.as_unicode().ok_or(StageError::Invalid("record".into()))?.into());
        self.version += 1;
        Ok(())
    }

    /// `chat.message[index].data = data`.
    pub(crate) fn set_data(&mut self, index: usize, data: &Value, budget: &Budget) -> Result<(), StageError> {
        let mut message = self.value(index, budget)?;
        message.define(Text::from_str("data", budget)?, copy(data, budget)?, budget)?;
        self.change(index, &message, budget)
    }

    /// The live reply after the stored messages.
    pub(crate) fn push(&mut self, message: &Value, budget: &Budget) -> Result<usize, StageError> {
        self.change(self.total, message, budget)?;
        self.total += 1;
        Ok(self.total - 1)
    }

    pub(crate) fn pop(&mut self, budget: &Budget) -> Result<Value, StageError> {
        let index = self.total.checked_sub(1).ok_or(StageError::Invalid("display-row".into()))?;
        let message = self.value(index, budget)?;
        self.changed.remove(&index);
        self.total = index;
        self.version += 1;
        Ok(message)
    }

    /// The text of the previous message with the role of the one at `index`, else what `greeting` gives.
    pub(crate) fn repeat_back(&self, index: i64, greeting: impl FnOnce() -> Result<Value, StageError>, budget: &Budget) -> Result<Value, StageError> {
        let Some(index) = usize::try_from(index).ok().filter(|index| *index < self.total) else { return Ok(Value::Undefined) };
        let role = self.role(index)?;
        for at in (0..index).rev() {
            budget.work(1)?;
            if self.role(at)? != role { continue; }
            return Ok(match self.value(at, budget)?.get(b"data", budget)? { Some(data) => copy(data, budget)?, None => Value::Undefined });
        }
        greeting()
    }
}

/// How many messages each load of a parse holds around its row and at the end. The first load has the length alone and
/// the one after these every message.
const WINDOWS: [usize; 3] = [0, 16, 256];

/// The messages the CBS of one evaluation reads. A parse that names a message outside them loads more and runs again.
#[derive(Clone)]
pub(crate) struct CbsHistory {
    pub(crate) rows: History,
    row: Option<usize>,
    level: usize,
    prepared: Option<(u64, usize)>,
    held: Arc<Vec<Charge>>,
}

impl CbsHistory {
    pub(crate) fn new(rows: History, row: Option<usize>) -> Self { Self { rows, row, level: 0, prepared: None, held: Arc::default() } }


    /// Goes on with a text of the message at `row`, which starts with the length alone unless every message is loaded.
    pub(crate) fn select(&mut self, row: Option<usize>) {
        if self.row == row { return; }
        self.row = row;
        if self.window() < self.rows.total {
            self.level = 0;
            self.prepared = None;
        }
    }

    fn window(&self) -> usize { WINDOWS.get(self.level).copied().unwrap_or(usize::MAX) }

    /// Whether more messages can be loaded.
    pub(crate) fn widen(&mut self) -> bool {
        let more = self.level < WINDOWS.len() && (self.level == 0 || WINDOWS[self.level] < self.rows.total);
        if more { self.level += 1; }
        more
    }

    /// The access of the current load, `None` when the processor already has it.
    pub(crate) fn access(&mut self, budget: &Budget) -> Result<Option<HistoryAccess>, StageError> { let _span = risunest_ir::hot!("display.access");
        let wanted = (self.rows.version, self.level);
        if self.prepared == Some(wanted) { return Ok(None); }
        let total = self.rows.total;
        let window = self.window();
        let mut access = HistoryAccess { length: total, rows: Vec::new(), complete: None, searches: Vec::new() };
        // The processor keeps these rows in UTF-16 past this budget's values.
        let mut held = Vec::new();
        let mut load = |index: usize| -> Result<Value, StageError> {
            budget.check()?;
            let text = self.rows.text(index)?;
            held.push(budget.reserve_owned(text.get().len().saturating_mul(2))?);
            Ok(parse_json(text.get(), budget)?)
        };
        if window >= total {
            let mut rows = HistoryRows::default();
            for index in 0..total { rows.push(&load(index)?); }
            access.complete = Some(rows);
        } else if window > 0 {
            let mut rows = BTreeMap::new();
            // A text can name an index the conversation does not have.
            let row = self.row.filter(|row| *row < total);
            let near = row.map_or(0..0, |row| (row + 1).saturating_sub(window)..row + 1);
            for index in (0..window / 16).chain(near).chain(total - window..total) {
                if !rows.contains_key(&index) { rows.insert(index, load(index)?); }
            }
            let mut wanted = vec![("char", total, 1)];
            if let Some(row) = row { wanted.extend([("char", row, 1), ("user", row, 1), ("user", row + 1, 2)]); }
            for (role, before, count) in wanted {
                let Some(found) = search(&rows, role, before, count, budget)? else { continue };
                access.searches.push(HistorySearch { role: units(role), before: before as i64, count: count as i64, rows: found });
            }
            access.rows = rows.into_iter().collect();
        }
        self.held = Arc::new(held);
        self.prepared = Some(wanted);
        Ok(Some(access))
    }
}

/// `previousHistoryRows(role, before, count)`, `None` when a message it has to look at is not among `rows`.
fn search(rows: &BTreeMap<usize, Value>, role: &str, before: usize, count: usize, budget: &Budget) -> Result<Option<Vec<Value>>, StageError> {
    let mut found = Vec::new();
    for index in (0..before).rev() {
        let Some(row) = rows.get(&index) else { return Ok(None) };
        if !is_text(row.get(b"role", budget)?, role) { continue; }
        found.push(copy(row, budget)?);
        if found.len() == count { break; }
    }
    Ok(Some(found))
}
