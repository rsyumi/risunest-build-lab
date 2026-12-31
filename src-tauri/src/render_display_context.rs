//! A display reads one pinned conversation revision. The page supplies the absolute indices of its prepared
//! history, plus any variables that are newer than the store.
use crate::asset_lists::{AssetIndex, AssetLists, AssetSource};
use crate::native_generation::{commands::{delivered_reply, DeliveredReply}, operation::Ticket};
use crate::native_script::lua_thread::display::ListenerRow;
use crate::persistent_store::PersistentStore;
use crate::render_display_cbs::history::{with_store, Conversations, History, StoreAccess, UnsavedHistory};
use crate::render_display_cbs::{read_display_messages, read_display_window, record, DisplayPrepared, DisplayReadError, DisplayRecords,
    DisplaySearch, DisplayTarget};
use crate::render_display_regex::DisplayScriptRow;
use risunest_ir::stage::StageError;
use risunest_ir::{Budget, OwnedVec, Text, Value};
use risunest_prompt::machine::PromptInput;
use risunest_records::{preset::Preset, root::Root, settings::Settings};
use risunest_render::{AssetLookup, AssetPath, AssetTag};
use risunest_sync_wire::stamp::DecimalU64;
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LiveDelivery {
    ticket: Ticket,
    sequence: DecimalU64,
    #[serde(default)]
    replace_tail: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct DisplayContext {
    character_id: String,
    conversation_id: String,
    preset_id: Option<String>,
    revision: Option<i64>,
    total_messages: usize,
    index: i64,
    chat_id: Option<String>,
    transient: Option<serde_json::Value>,
    live: Option<LiveDelivery>,
    scriptstate: Option<serde_json::Value>,
    asset_max_difference: Option<f64>,
    legacy_media_findings: Option<bool>,
    prepared: Option<Vec<usize>>,
    #[serde(default)]
    searches: Vec<String>,
    native_history: Option<UnsavedHistory>,
}

pub(crate) enum DisplayRow {
    Stored(usize),
    Greeting,
    Transient(Value),
    Delivered(Value),
}

impl DisplayRow {
    pub(crate) fn row(&self) -> DisplayScriptRow<'_> { let _span = risunest_ir::span!("display.row");
        match self {
            Self::Stored(index) => DisplayScriptRow::Stored(*index),
            Self::Greeting => DisplayScriptRow::Greeting,
            Self::Transient(row) | Self::Delivered(row) => DisplayScriptRow::Transient(row),
        }
    }

    pub(crate) fn delivery_text(&self, budget: &Budget) -> Result<Option<Text>, risunest_ir::Error> {
        let Self::Delivered(message) = self else { return Ok(None) };
        message.get(b"data", budget)?.unwrap_or(&Value::Undefined).stored_text(budget)
    }
}

impl DisplayRecords {
    pub(crate) fn override_scriptstate(&mut self, state: &serde_json::Value, budget: &Budget) -> Result<(), DisplayReadError> {
        self.input.conversation.define(Text::from_str("scriptstate", budget)?, record(state, budget)?, budget)?;
        Ok(())
    }
}

fn at_revision<T>(store: &mut PersistentStore, revision: i64,
    read: impl FnOnce(&PersistentStore, &str) -> Result<T, DisplayReadError>) -> Result<T, DisplayReadError> {
    let lease = store.acquire_revision(revision)?.lease;
    let result = read(store, &lease);
    store.release_revision(&lease)?;
    result
}

fn prepared_indices(mut indices: Vec<usize>, index: i64, total: usize, budget: &Budget) -> Result<Vec<usize>, DisplayReadError> {
    budget.work(indices.len())?;
    if let Ok(index) = usize::try_from(index) {
        // The projected tail belongs to the display session. Only stored indices go to the window reader.
        if index == total { indices.retain(|&i| i != index); }
        else { indices.push(index); }
    }
    indices.sort_unstable();
    indices.dedup();
    Ok(indices)
}

fn prepared_searches(keys: &[String], budget: &Budget) -> Result<Vec<DisplaySearch>, DisplayReadError> {
    // cbsHistorySearchKey(role, before, count)
    keys.iter().map(|key| {
        budget.work(key.len() + 1)?;
        let mut parts = key.split(':');
        let role = parts.next();
        let before = parts.next().and_then(|n| n.parse::<i64>().ok());
        let count = parts.next().and_then(|n| n.parse::<i64>().ok());
        let (Some(role @ ("user" | "char")), Some(before), Some(count @ (1 | 2)), None) = (role, before, count, parts.next())
            else { return Err(DisplayReadError::Missing("search")) };
        Ok(DisplaySearch { role: role.to_owned(), before, count })
    }).collect()
}

// Both display passes append the detached row, so the stored prefix must end just before it.
fn detach_tail(messages: &mut Vec<Value>, prepared: Option<&mut DisplayPrepared>) -> Result<Value, DisplayReadError> {
    if let Some(window) = prepared {
        let index = window.indices.pop().ok_or(DisplayReadError::Missing("index"))?;
        if window.total.checked_sub(1) != Some(index) { return Err(DisplayReadError::Missing("index")); }
        window.total = index;
    }
    messages.pop().ok_or(DisplayReadError::Missing("message"))
}

/// A surviving style can ask for rows outside the original projection. Only the message window changes.
pub(crate) struct StyleTarget {
    character_id: String,
    conversation_id: String,
    revision: i64,
    total: usize,
    index: i64,
    replace_tail: bool,
}

impl StyleTarget {
    pub(crate) fn read(&self, store: &mut PersistentStore, prepared: Option<Vec<usize>>, searches: Vec<String>, budget: &Budget)
        -> Result<(Vec<Value>, DisplayPrepared), DisplayReadError> { let _span = risunest_ir::span!("display.context-read");
        budget.check()?;
        let target = DisplayTarget { character_id: &self.character_id, conversation_id: &self.conversation_id, preset_id: None };
        let indices = prepared.map(|indices| prepared_indices(indices, self.index, self.total, budget)).transpose()?;
        let searches = prepared_searches(&searches, budget)?;
        let mut messages = at_revision(store, self.revision, |store, lease| {
            read_display_messages(store, &target, Some(lease), self.total, indices.as_deref(), budget)
        })?;
        let indices = indices.unwrap_or_else(|| (0..self.total).collect());
        let mut prepared = DisplayPrepared { indices, total: self.total, searches };
        if self.replace_tail { detach_tail(&mut messages, Some(&mut prepared))?; }
        Ok((messages, prepared))
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct DisplayAssetSettings {
    asset_max_difference: Option<f64>,
    legacy_media_findings: Option<bool>,
}

impl DisplayContext {
    pub(crate) fn asset_settings(&self) -> DisplayAssetSettings {
        DisplayAssetSettings { asset_max_difference: self.asset_max_difference, legacy_media_findings: self.legacy_media_findings }
    }

    pub(crate) fn style_target(&self) -> Option<StyleTarget> {
        self.prepared.as_ref()?;
        Some(StyleTarget {
            revision: self.revision?,
            character_id: self.character_id.clone(),
            conversation_id: self.conversation_id.clone(),
            total: self.total_messages,
            index: self.index,
            replace_tail: self.replaces_tail(),
        })
    }

    fn appended(&self, chat_id: &str, reply: &DeliveredReply, budget: &Budget) -> Result<DisplayRow, DisplayReadError> {
        // The raw transient belongs in history even when the page supplies a translation as the display text.
        let mut message = Value::Object(OwnedVec::new(budget)?);
        for (key, text) in [("role", "char"), ("data", reply.text.as_ref()), ("chatId", chat_id), ("saying", self.character_id.as_str())] {
            message.define(Text::from_str(key, budget)?, Value::Text(Text::from_str(text, budget)?), budget)?;
        }
        message.define(Text::from_str("time", budget)?, Value::Number(reply.time as f64), budget)?;
        Ok(DisplayRow::Delivered(message))
    }

    /// The row a native script reads and names, `None` when the page reads the history and runs the listeners.
    pub(crate) fn listener_row(&self) -> Option<ListenerRow> {
        self.native_history.as_ref()?;
        Some(ListenerRow { conversation_id: self.conversation_id.clone(), index: self.index, message_id: self.chat_id.clone().unwrap_or_default(),
            reply: self.live.as_ref().map(|live| (live.ticket.epoch.clone(), live.ticket.sequence.0)) })
    }

    /// Whether the row is a live reply that continues the last message.
    pub(crate) fn replaces_tail(&self) -> bool { self.live.as_ref().is_some_and(|live| live.replace_tail) }

    pub(crate) fn chat_id(&self) -> Option<&str> { self.chat_id.as_deref() }

    fn target(&self) -> DisplayTarget<'_> {
        DisplayTarget { character_id: &self.character_id, conversation_id: &self.conversation_id, preset_id: self.preset_id.as_deref() }
    }

    // The row, and the stored tail's new text when a live reply replaces it.
    fn row(&self, store: &PersistentStore, budget: &Budget) -> Result<(DisplayRow, Option<std::sync::Arc<str>>), DisplayReadError> {
        let mut replacement = None;
        let row = match (&self.live, &self.transient, self.index) {
            (Some(live), None, i) => {
                let index = usize::try_from(i).map_err(|_| DisplayReadError::Missing("display-live"))?;
                let chat_id = self.chat_id.as_deref().ok_or(DisplayReadError::Missing("display-live"))?;
                // An expired ticket cannot be retried against a different stream or the page's stale copy.
                let Ok(Some(reply)) = delivered_reply(store, &live.ticket, live.sequence, &self.character_id, &self.conversation_id, chat_id)
                    else { return Err(DisplayReadError::Missing("display-live")) };
                match (live.replace_tail, reply.replace_tail) {
                    (false, false) if index == self.total_messages => self.appended(chat_id, &reply, budget)?,
                    (true, true) if self.total_messages.checked_sub(1) == Some(index) => {
                        replacement = Some(reply.text);
                        DisplayRow::Stored(index)
                    }
                    _ => return Err(DisplayReadError::Missing("display-live")),
                }
            }
            (Some(_), _, _) => return Err(DisplayReadError::Missing("display-live")),
            (None, None, -1) => DisplayRow::Greeting,
            (None, None, i) if usize::try_from(i).is_ok_and(|index| index < self.total_messages) => DisplayRow::Stored(i as usize),
            (None, Some(message), i) if usize::try_from(i) == Ok(self.total_messages) && message.is_object() =>
                DisplayRow::Transient(record(message, budget)?),
            _ => return Err(DisplayReadError::Missing("index")),
        };
        Ok((row, replacement))
    }

    /// Opens the conversation at the page's revision, to read each message when a script asks for it.
    pub(crate) fn open(&self, unsaved: &UnsavedHistory, store: &StoreAccess, conversations: &Conversations, budget: &Budget)
        -> Result<(DisplayRecords, DisplayRow), DisplayReadError> { let _span = risunest_ir::span!("display.open");
        budget.check()?;
        if self.prepared.is_some() || !self.searches.is_empty() { return Err(DisplayReadError::Missing("display-history")); }
        let revision = self.revision.ok_or(DisplayReadError::Missing("revision"))?;
        let (mut row, replacement) = with_store(store, |store| self.row(store, budget))?;
        let stored = conversations.open(store, &self.target(), revision, unsaved.lease.as_deref(), budget)?;
        let mut history = History::new(stored.clone(), self.total_messages, &unsaved.edits)?;
        if let DisplayRow::Stored(index) = row {
            let current = history.is_message(index, self.chat_id.as_deref()).map_err(|error| stored.failure(error))?;
            if !current { return Err(DisplayReadError::Missing("display-stale")); }
        }
        if let Some(text) = replacement {
            let mut message = history.pop(budget).map_err(|error| stored.failure(error))?;
            message.define(Text::from_str("data", budget)?, Value::Text(Text::from_str(&text, budget)?), budget)?;
            row = DisplayRow::Delivered(message);
        }
        let mut records = stored.display(history, budget)?;
        if let Some(state) = &self.scriptstate { records.override_scriptstate(state, budget)?; }
        Ok((records, row))
    }

    /// Reads the row and its history, from the open conversation when the page allows it.
    pub(crate) fn load(&self, store: &StoreAccess, conversations: &Conversations, budget: &Budget)
        -> Result<(DisplayRecords, DisplayRow), DisplayReadError> {
        match &self.native_history {
            Some(unsaved) => self.open(unsaved, store, conversations, budget),
            None => with_store(store, |store| self.read(store, budget)),
        }
    }

    pub(crate) fn read(&self, store: &mut PersistentStore, budget: &Budget) -> Result<(DisplayRecords, DisplayRow), DisplayReadError> {
        budget.check()?;
        if self.native_history.is_some() { return Err(DisplayReadError::Missing("display-history")); }
        let (mut row, replacement) = self.row(store, budget)?;
        let target = self.target();
        let prepared = self.prepared.as_ref()
            .map(|indices| prepared_indices(indices.clone(), self.index, self.total_messages, budget)).transpose()?;
        let revision = match self.revision { Some(revision) => revision, None => store.revision()? };
        let mut records = at_revision(store, revision, |store, lease| {
            read_display_window(store, &target, Some(lease), Some(self.total_messages), prepared, budget)
        })?;
        if let Some(prepared) = &mut records.prepared { prepared.searches = prepared_searches(&self.searches, budget)?; }
        if let Some(expected) = &self.chat_id {
            let message = match &row {
                DisplayRow::Stored(index) => {
                    let offset = match &records.prepared {
                        None => *index,
                        Some(window) => window.indices.binary_search(index).map_err(|_| DisplayReadError::Missing("index"))?,
                    };
                    records.messages.get(offset).ok_or(DisplayReadError::Missing("message"))?
                }
                DisplayRow::Greeting => return Err(DisplayReadError::Missing("message")),
                DisplayRow::Transient(message) | DisplayRow::Delivered(message) => message,
            };
            let actual = message.get(b"chatId", budget)?.unwrap_or(&Value::Undefined).stored_text(budget)?;
            if !actual.is_some_and(|id| id.units().eq(expected.encode_utf16())) {
                return Err(DisplayReadError::Missing("message"));
            }
        }
        if let Some(text) = replacement {
            let mut message = detach_tail(&mut records.messages, records.prepared.as_mut())?;
            message.define(Text::from_str("data", budget)?, Value::Text(Text::from_str(&text, budget)?), budget)?;
            row = DisplayRow::Delivered(message);
        }
        if let Some(state) = &self.scriptstate { records.override_scriptstate(state, budget)?; }
        Ok((records, row))
    }
}

/// The lookups of one display, including both asset passes. A name found by similarity changes what later lookups find, so
/// they are resolved in the order they occur in the text.
pub(crate) struct DisplayAssets {
    lists: Option<AssetLists>,
    character: Option<AssetSource>,
    modules: Vec<AssetSource>,
    emotions: Option<AssetSource>,
    threshold: Option<usize>,
    index: Option<AssetIndex>,
}

impl DisplayAssets {
    /// `lists` has the asset lists `input` refers to, which a lookup reads.
    pub(crate) fn new(input: &PromptInput, lists: Option<AssetLists>, settings: DisplayAssetSettings, budget: &Budget) -> Result<Self, StageError> {
        let (exact_only, difference) = match (settings.legacy_media_findings, settings.asset_max_difference) {
            (Some(true), _) => (true, 0.0),
            (Some(false), Some(value)) => (false, value),
            (exact, difference) => {
                let stored = Settings::derive(Root::new(&input.root)?, input.preset.as_ref().map(Preset::new).transpose()?, budget)?;
                let exact = exact.unwrap_or(matches!(stored.get("legacyMediaFindings", budget)?, Some(Value::Bool(true))));
                (exact, difference.or(stored.number("assetMaxDifference", budget)?).unwrap_or(4.0))
            }
        };
        let threshold = (!exact_only && difference >= 0.0).then_some(difference as usize);
        let modules = crate::script_records::selected_modules(input, budget)?;
        let modules = modules.records().iter().map(|module| AssetSource::of(module.get(b"assets", budget)?, budget))
            .filter_map(Result::transpose).collect::<Result<_, _>>()?;
        Ok(Self { lists, character: AssetSource::of(input.character.get(b"additionalAssets", budget)?, budget)?, modules,
            emotions: AssetSource::of(input.character.get(b"emotionImages", budget)?, budget)?, threshold, index: None })
    }

    pub(crate) fn resolve(&mut self, lookups: &[AssetLookup], budget: &Budget) -> Result<Vec<Option<AssetPath>>, StageError> {
        lookups.iter().map(|lookup| {
            budget.work(lookup.name.len_units() + 1)?;
            let list = |source: &AssetSource| source.list(self.lists.as_ref());
            if lookup.tag == AssetTag::Emotion {
                let Some(emotions) = &self.emotions else { return Ok(None) };
                return Ok(list(emotions)?.emotion(&lookup.name, budget)?.map(|path| AssetPath { src_paths: vec![path], ext: None }));
            }
            let index = match &mut self.index {
                Some(index) => index,
                None => {
                    let character = self.character.as_ref().map(list).transpose()?;
                    let modules = self.modules.iter().map(list).collect::<Result<_, _>>()?;
                    self.index.insert(AssetIndex { character, modules, threshold: self.threshold, replaced: Vec::new() })
                }
            };
            Ok(index.find(&lookup.name, budget)?.map(|(src_paths, ext)| AssetPath { src_paths, ext }))
        }).collect()
    }
}
