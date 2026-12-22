//! The conversation a display reads from one stored revision. The revision stays readable while a display needs it, the
//! records are read once for all of its rows, and a message is loaded when a script asks for it.

use super::{records::StoredFields, DisplayReadError, DisplayRecords, DisplayTarget};
use crate::native_script::lua_thread::ConversationSnapshot;
use crate::persistent_store::{ConversationWindowQuery, PersistentStore, StoreError, StoredJson};
use risunest_cbs_experimental::cbs::processor::{HistoryAccess, HistorySearch};
use risunest_cbs_experimental::cbs::units;
use risunest_ir::json::{parse_json, stringify};
use risunest_ir::stage::StageError;
use risunest_ir::{Budget, Charge, OwnedVec, Text, Value};
use risunest_prompt::machine::PromptInput;
use risunest_records::root::{copy, is_text};
use serde::Deserialize;
use serde_json::Value as Json;
use std::collections::{BTreeMap, VecDeque};
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};

type Read<'a> = &'a mut dyn FnMut(&mut PersistentStore) -> Result<(), DisplayReadError>;

/// Runs a read on the open store. A display keeps it for the messages its scripts ask for later.
pub(crate) type StoreAccess = Arc<dyn Fn(Read<'_>) -> Result<(), DisplayReadError> + Send + Sync>;

pub(crate) fn with_store<T>(store: &StoreAccess, mut read: impl FnMut(&mut PersistentStore) -> Result<T, DisplayReadError>)
    -> Result<T, DisplayReadError> {
    let mut value = None;
    store(&mut |store| { value = Some(read(store)?); Ok(()) })?;
    value.ok_or(DisplayReadError::Missing("store"))
}

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> { value.lock().unwrap_or_else(PoisonError::into_inner) }

/// The messages one store read loads.
const CHUNK_ROWS: usize = 32;
/// The stored messages a conversation keeps for its next reader.
const CACHE_BYTES: usize = 8 << 20;

/// The root fields the Lua getters read.
const LUA_ROOT: [&str; 6] = ["personas", "selectedPersona", "authorNotePresets", "globalChatVariables", "loreBookDepth", "loreBookToken"];

#[derive(Default)]
struct Chunks { held: VecDeque<(usize, Arc<Vec<StoredJson>>, usize)>, bytes: usize }

/// The records of one conversation at one revision, as text, which every row of it parses on its own budget.
struct StoredRecords {
    /// The opening of the store they were read from.
    instance: String,
    revision: i64,
    character_id: String,
    conversation_id: String,
    preset_id: Option<String>,
    root: String,
    preset: Option<String>,
    character: String,
    conversation: String,
    total: usize,
    lua: OnceLock<Arc<ConversationSnapshot>>,
}

impl StoredRecords {
    fn read(store: &PersistentStore, target: &DisplayTarget<'_>, revision: i64, lease: &str) -> Result<Self, DisplayReadError> {
        let text = |value: &Json| serde_json::to_string(value).map_err(|_| StageError::Invalid("record".into()));
        let mut fields = StoredFields::read(store, target, Some(lease))?;
        fields.keep_selected_modules()?;
        Ok(Self {
            instance: store.instance().to_owned(), revision, character_id: target.character_id.to_owned(),
            conversation_id: target.conversation_id.to_owned(), preset_id: target.preset_id.map(str::to_owned), root: text(&fields.root)?,
            preset: fields.preset.as_ref().map(text).transpose()?, character: text(&fields.character)?,
            conversation: text(&fields.conversation)?, total: fields.total, lua: OnceLock::new(),
        })
    }

    fn are_of(&self, target: &DisplayTarget<'_>, revision: i64) -> bool {
        self.revision == revision && self.character_id == target.character_id && self.conversation_id == target.conversation_id
            && self.preset_id.as_deref() == target.preset_id
    }
}

/// The records of a conversation while a lease keeps its messages readable.
pub(crate) struct StoredConversation {
    store: StoreAccess,
    lease: String,
    /// The page holds the lease and releases it.
    lent: bool,
    records: Arc<StoredRecords>,
    chunks: Mutex<Chunks>,
    /// The store ended the lease, so the next display takes a new one.
    released: AtomicBool,
}

impl Drop for StoredConversation {
    // The last display can end while its owner holds a lock the store's user waits for, so another thread releases.
    fn drop(&mut self) {
        if self.lent { return; }
        let (store, lease) = (self.store.clone(), std::mem::take(&mut self.lease));
        let _ = std::thread::Builder::new().name("render-display-lease".into()).spawn(move || {
            let _ = with_store(&store, |store| Ok(store.release_revision(&lease)?));
        });
    }
}

#[derive(Default)]
struct Known {
    /// The page loads so far.
    page: u32,
    /// The conversation the displays read last, while one of them still reads it.
    open: Weak<StoredConversation>,
    /// Its records, for the rows that start after the others ended.
    records: Option<Arc<StoredRecords>>,
    /// The conversation read last through a lease of the page.
    lent: Weak<StoredConversation>,
}

/// The conversation the displays read last.
#[derive(Default)]
pub(crate) struct Conversations(Mutex<Known>);

impl Conversations {
    // The page-load hook takes the lock on the main thread, so it is not held while the store is read.
    // `lent` is a lease the page holds on the revision, which the store may have left.
    pub(crate) fn open(&self, store: &StoreAccess, target: &DisplayTarget<'_>, revision: i64, lent: Option<&str>) -> Result<Arc<StoredConversation>, DisplayReadError> {
        let (page, current, records) = {
            let known = lock(&self.0);
            (known.page, if lent.is_some() { known.lent.upgrade() } else { known.open.upgrade() }, known.records.clone())
        };
        if let Some(open) = current.filter(|open| open.records.are_of(target, revision) && !open.released.load(Ordering::Relaxed)
            && lent.is_none_or(|lease| open.lease == lease)) { return Ok(open); }
        let open = Arc::new(StoredConversation::read(store, target, revision, records, lent)?);
        let mut known = lock(&self.0);
        if known.page == page {
            if lent.is_some() { known.lent = Arc::downgrade(&open); } else {
                known.open = Arc::downgrade(&open);
                known.records = Some(open.records.clone());
            }
        }
        Ok(open)
    }

    #[cfg(test)]
    pub(crate) fn lease(&self) -> Option<String> { lock(&self.0).open.upgrade().map(|open| open.lease.clone()) }

    /// A page load ends every lease.
    pub(crate) fn reset(&self) {
        let mut known = lock(&self.0);
        *known = Known { page: known.page.wrapping_add(1), ..Known::default() };
    }
}

impl StoredConversation {
    fn read(access: &StoreAccess, target: &DisplayTarget<'_>, revision: i64, held: Option<Arc<StoredRecords>>, lent: Option<&str>) -> Result<Self, DisplayReadError> {
        with_store(access, |store| {
            let lease = match lent {
                Some(lease) if lease.starts_with(&format!("snapshot-{revision}-")) => lease.to_owned(),
                Some(_) => return Err(DisplayReadError::Missing("revision")),
                None => match store.acquire_revision(revision) {
                    Ok(lease) => lease.lease,
                    // The page captured an older revision and captures again.
                    Err(StoreError::RevisionConflict { .. }) => return Err(DisplayReadError::Missing("display-stale")),
                    Err(error) => return Err(error.into()),
                },
            };
            let records = match held.as_ref().filter(|held| held.instance == store.instance() && held.are_of(target, revision)) {
                Some(held) => Ok(held.clone()),
                None => StoredRecords::read(store, target, revision, &lease).map(Arc::new),
            };
            let records = match records {
                Ok(records) => records,
                Err(error) => {
                    if lent.is_none() { let _ = store.release_revision(&lease); }
                    return Err(error);
                }
            };
            Ok(Self { store: access.clone(), lease, lent: lent.is_some(), records, chunks: Mutex::default(), released: AtomicBool::new(false) })
        })
    }

    /// The records on `budget`, with `history` in place of the messages.
    pub(crate) fn display(&self, history: History, budget: &Budget) -> Result<DisplayRecords, DisplayReadError> {
        let input = PromptInput {
            root: parse_json(&self.records.root, budget)?,
            preset: self.records.preset.as_deref().map(|preset| parse_json(preset, budget)).transpose()?,
            character: parse_json(&self.records.character, budget)?,
            conversation: parse_json(&self.records.conversation, budget)?,
            history_start: None, history_ended_at_all_before: false, continue_instruction: false,
        };
        Ok(DisplayRecords { input, messages: Vec::new(), prepared: None, history: Some(history) })
    }

    // Rows of one conversation read the same recent messages, so a chunk outlives its reader up to the cap.
    fn chunk(&self, start: usize) -> Result<Arc<Vec<StoredJson>>, DisplayReadError> {
        let mut chunks = lock(&self.chunks);
        if let Some(at) = chunks.held.iter().position(|(held, ..)| *held == start) {
            let chunk = chunks.held.remove(at).expect("held chunk");
            let rows = chunk.1.clone();
            chunks.held.push_back(chunk);
            return Ok(rows);
        }
        let limit = CHUNK_ROWS.min(self.records.total - start);
        let query = ConversationWindowQuery {
            character_id: self.records.character_id.clone(), conversation_id: self.records.conversation_id.clone(), start_index: Some(start as i64),
            limit: Some(limit as i64), anchor_message_id: None, anchor_occurrence: None, before: None, after: None, skip_parser_work: None,
        };
        let window = with_store(&self.store, |store| store.read_stored_conversation_window(&query, Some(&self.lease))
            .map_err(|error| {
                if matches!(error, StoreError::SnapshotReleased) { self.released.store(true, Ordering::Relaxed); }
                error.into()
            }))?.ok_or(DisplayReadError::Missing("conversation"))?.value;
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

    /// The records the display's Lua listeners read, without a chat's variables or messages. The rows share them.
    pub(crate) fn lua(&self, input: &PromptInput) -> Result<Arc<ConversationSnapshot>, StageError> {
        if let Some(snapshot) = self.records.lua.get() { return Ok(snapshot.clone()); }
        let json = |text: &str| serde_json::from_str::<Json>(text).map_err(|_| StageError::Invalid("record".into()));
        let budget = Budget::new(risunest_ir::Limits {
            max_owned_bytes: 64 << 20, max_json_bytes: 64 << 20, max_text_units: 16 << 20, max_values: 1 << 20, max_depth: 128, max_work: 1 << 31,
        }, Arc::default())?;
        let records = crate::cbs_records::read(input, false, &budget, |_, _| Ok(None))?;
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
        let module_lore = risunest_records::modules::module_lorebooks(&modules.records().iter().collect::<Vec<_>>(), &budget)?
            .into_iter().map(|entry| copy(entry, &budget)).collect::<Result<Vec<_>, _>>()?;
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
    let stored = Conversations::default().open(&shared(store).1, target, revision, None)?;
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

impl History {
    pub(crate) fn new(stored: Arc<StoredConversation>, total: usize, edits: &[UnsavedRange]) -> Result<Self, DisplayReadError> {
        let mut runs = vec![Run::Stored(0..stored.records.total)];
        for edit in edits {
            let end = edit.start.checked_add(edit.delete_count);
            let (Some(start), Some(end)) = (cut(&mut runs, edit.start), end.and_then(|end| cut(&mut runs, end)))
                else { return Err(DisplayReadError::Missing("display-edits")) };
            let rows = edit.messages.iter().map(|message| {
                if !message.is_object() { return Err(DisplayReadError::Missing("display-edits")); }
                Ok(serde_json::to_string(message).map_err(|_| StageError::Invalid("record".into()))?.into())
            }).collect::<Result<Vec<Arc<str>>, _>>()?;
            runs.splice(start..end, (!rows.is_empty()).then_some(Run::Unsaved(rows)));
        }
        let mut end = 0;
        let runs: Vec<_> = runs.into_iter().map(|run| { end += run.len(); (end, run) }).collect();
        // The edits are not changes of this revision, or the page went on since it captured them.
        if end != total { return Err(DisplayReadError::Missing("display-stale")); }
        Ok(Self { stored, total, runs: Arc::new(runs), changed: BTreeMap::new(), version: 0 })
    }

    /// The same conversation as the page has it now.
    pub(crate) fn renew(&self, conversations: &Conversations, current: &CurrentHistory) -> Result<Self, DisplayReadError> {
        let (open, records) = (&self.stored, &self.stored.records);
        let stored = if records.revision == current.revision { open.clone() } else {
            let target = DisplayTarget { character_id: &records.character_id, conversation_id: &records.conversation_id, preset_id: records.preset_id.as_deref() };
            conversations.open(&open.store, &target, current.revision, None)?
        };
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
            Err(DisplayReadError::Stage(error)) => Err(error),
            Err(_) => Err(StageError::Invalid("display-store".into())),
        }
    }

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

/// The messages the CBS of one display reads. A parse that names a message outside them loads more and runs again.
#[derive(Clone)]
pub(super) struct CbsHistory {
    pub(super) rows: History,
    row: Option<usize>,
    level: usize,
    prepared: Option<(u64, usize)>,
    held: Option<Arc<Charge>>,
}

impl CbsHistory {
    pub(super) fn new(rows: History, row: Option<usize>) -> Self { Self { rows, row, level: 0, prepared: None, held: None } }

    pub(super) fn row(&self) -> Option<usize> { self.row }

    /// Whether more messages can be loaded.
    pub(super) fn widen(&mut self) -> bool {
        let more = self.level < WINDOWS.len() && (self.level == 0 || WINDOWS[self.level] < self.rows.total);
        if more { self.level += 1; }
        more
    }

    /// The access of the current load, `None` when the processor already has it.
    pub(super) fn access(&mut self, budget: &Budget) -> Result<Option<HistoryAccess>, StageError> {
        let wanted = (self.rows.version, self.level);
        if self.prepared == Some(wanted) { return Ok(None); }
        let total = self.rows.total;
        let window = WINDOWS.get(self.level).copied().unwrap_or(usize::MAX);
        let mut access = HistoryAccess { length: total, rows: Vec::new(), complete: None, searches: Vec::new() };
        let mut bytes = 0usize;
        let mut load = |index: usize| -> Result<Value, StageError> {
            budget.check()?;
            let text = self.rows.text(index)?;
            bytes = bytes.saturating_add(text.get().len());
            Ok(parse_json(text.get(), budget)?)
        };
        if window >= total {
            access.complete = Some((0..total).map(&mut load).collect::<Result<_, _>>()?);
        } else if window > 0 {
            let mut rows = BTreeMap::new();
            let near = self.row.map_or(0..0, |row| (row + 1).saturating_sub(window)..row + 1);
            for index in (0..window / 16).chain(near).chain(total - window..total) {
                if !rows.contains_key(&index) { rows.insert(index, load(index)?); }
            }
            let mut wanted = vec![("char", total, 1)];
            if let Some(row) = self.row { wanted.extend([("char", row, 1), ("user", row, 1), ("user", row + 1, 2)]); }
            for (role, before, count) in wanted {
                let Some(found) = search(&rows, role, before, count, budget)? else { continue };
                access.searches.push(HistorySearch { role: units(role), before: before as i64, count: count as i64, rows: found });
            }
            access.rows = rows.into_iter().collect();
        }
        // The processor keeps these rows in UTF-16 past this budget's values.
        self.held = Some(Arc::new(budget.reserve_owned(bytes.saturating_mul(2))?));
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
