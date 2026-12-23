//! A display reads one pinned conversation revision. The page supplies the absolute indices of its prepared
//! history, plus any variables that are newer than the store.
use crate::native_generation::{commands::{delivered_reply, DeliveredReply}, operation::Ticket};
use crate::native_script::lua_thread::display::ListenerRow;
use crate::persistent_store::PersistentStore;
use crate::render_display_cbs::history::{with_store, Conversations, History, StoreAccess, UnsavedHistory};
use crate::render_display_cbs::{read_display_messages, read_display_window, record, DisplayPrepared, DisplayReadError, DisplayRecords,
    DisplaySearch, DisplayTarget};
use crate::render_display_regex::DisplayScriptRow;
use risunest_ir::budget::Charge;
use risunest_ir::stage::StageError;
use risunest_ir::{Budget, OwnedVec, Text, Value};
use risunest_prompt::machine::PromptInput;
use risunest_records::{preset::Preset, root::Root, settings::Settings};
use risunest_render::{AssetLookup, AssetPath, AssetTag};
use risunest_sync_wire::stamp::DecimalU64;
use serde::Deserialize;
use std::collections::HashMap;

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
    pub(crate) fn row(&self) -> DisplayScriptRow<'_> {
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
        -> Result<(Vec<Value>, DisplayPrepared), DisplayReadError> {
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
        -> Result<(DisplayRecords, DisplayRow), DisplayReadError> {
        budget.check()?;
        if self.prepared.is_some() || !self.searches.is_empty() { return Err(DisplayReadError::Missing("display-history")); }
        let revision = self.revision.ok_or(DisplayReadError::Missing("revision"))?;
        let (mut row, replacement) = with_store(store, |store| self.row(store, budget))?;
        let stored = conversations.open(store, &self.target(), revision, unsaved.lease.as_deref())?;
        let mut history = History::new(stored.clone(), self.total_messages, &unsaved.edits)?;
        if let DisplayRow::Stored(index) = row {
            if !history.is_message(index, self.chat_id.as_deref())? { return Err(DisplayReadError::Missing("display-stale")); }
        }
        if let Some(text) = replacement {
            let mut message = history.pop(budget)?;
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

/// The lookup index belongs to one display, including both asset passes. A fuzzy hit updates the exact
/// path for the canonical character name, so lookups are resolved in the order they occur in the text.
pub(crate) struct DisplayAssets {
    exact: HashMap<String, AssetPath>,
    emotions: HashMap<String, AssetPath>,
    candidates: Vec<(String, Vec<u16>)>,
    threshold: Option<usize>,
    charges: Vec<Charge>,
}

fn lower(name: &Text) -> String {
    match name.as_unicode() {
        Some(value) => value.to_lowercase(),
        None => String::from_utf16_lossy(&name.units().collect::<Vec<_>>()).to_lowercase(),
    }
}

fn fuzzy_name(mut name: &str) -> Vec<u16> {
    for ext in [".webp", ".png", ".jpg", ".jpeg", ".gif", ".mp4", ".webm", ".avi", ".m4p", ".m4v", ".mp3", ".wav", ".ogg"] {
        if let Some(base) = name.strip_suffix(ext) { name = base; }
    }
    // normalizeFuzzyAssetName's /[_ -.]/ includes the ASCII range from space to period.
    name.trim_matches(|ch: char| ch.is_whitespace() || ch == '\u{feff}').encode_utf16()
        .filter(|unit| *unit != 95 && !(32..=46).contains(unit)).collect()
}

fn distance(left: &[u16], right: &[u16], budget: &Budget) -> Result<usize, StageError> {
    let _charge = budget.reserve_owned((right.len() + 1) * size_of::<usize>())?;
    let mut row: Vec<_> = (0..=right.len()).collect();
    for (i, a) in left.iter().enumerate() {
        budget.work(right.len() + 1)?;
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, b) in right.iter().enumerate() {
            let above = row[j + 1];
            row[j + 1] = (diagonal + usize::from(a != b)).min(1 + above.min(row[j]));
            diagonal = above;
        }
    }
    Ok(row[right.len()])
}

impl DisplayAssets {
    pub(crate) fn new(input: &PromptInput, settings: DisplayAssetSettings, budget: &Budget) -> Result<Self, StageError> {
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
        let mut assets = Self { exact: HashMap::new(), emotions: HashMap::new(), candidates: Vec::new(), threshold, charges: Vec::new() };
        assets.add(input.character.get(b"additionalAssets", budget)?, true, false, budget)?;
        let modules = crate::script_records::selected_modules(input, budget)?;
        for module in modules.records() { assets.add(module.get(b"assets", budget)?, false, false, budget)?; }
        assets.add(input.character.get(b"emotionImages", budget)?, false, true, budget)?;
        Ok(assets)
    }

    fn add(&mut self, list: Option<&Value>, character: bool, emotion: bool, budget: &Budget) -> Result<(), StageError> {
        for entry in list.map(Value::stored_list).unwrap_or_default() {
            let [name, path, rest @ ..] = entry.stored_list() else { continue };
            let Some(name) = name.stored_text(budget)? else { continue };
            let Some(path) = path.stored_text(budget)? else { continue };
            let key = lower(&name);
            let fuzzy = character && self.threshold.is_some();
            let entry_bytes = size_of::<(String, AssetPath)>() * 2 + size_of::<Text>() * 2 + key.len();
            let candidate_bytes = if fuzzy { size_of::<(String, Vec<u16>)>() * 2 + key.len() * 3 } else { 0 };
            self.charges.push(budget.reserve_owned(entry_bytes + candidate_bytes + size_of::<Charge>() * 2)?);
            if emotion {
                self.emotions.insert(key, AssetPath { src_paths: vec![path], ext: None });
                continue;
            }
            let ext = rest.first().unwrap_or(&Value::Undefined).stored_text(budget)?;
            if fuzzy && !self.exact.contains_key(&key) { self.candidates.push((key.clone(), fuzzy_name(&key))); }
            if let Some(existing) = self.exact.get_mut(&key) {
                if existing.ext == ext { existing.src_paths.push(path); }
            } else {
                self.exact.insert(key, AssetPath { src_paths: vec![path], ext });
            }
        }
        Ok(())
    }

    pub(crate) fn resolve(&mut self, lookups: &[AssetLookup], budget: &Budget) -> Result<Vec<Option<AssetPath>>, StageError> {
        lookups.iter().map(|lookup| {
            budget.work(lookup.name.len_units() + 1)?;
            let name = lower(&lookup.name);
            let found = if lookup.tag == AssetTag::Emotion { self.emotions.get(&name) }
                else if self.exact.contains_key(&name) { self.exact.get(&name) }
                else if let Some(mut limit) = self.threshold {
                    let target = fuzzy_name(&name);
                    let mut closest = None;
                    for (key, candidate) in &self.candidates {
                        budget.work(1)?;
                        if candidate.len().abs_diff(target.len()) > limit { continue; }
                        let d = distance(&target, candidate, budget)?;
                        if d <= limit {
                            closest = Some(key);
                            if d == 0 { break; }
                            limit = d - 1;
                        }
                    }
                    closest.and_then(|key| self.exact.get_mut(key)).map(|path| {
                        path.src_paths.truncate(1);
                        &*path
                    })
                } else { None };
            found.map(|value| Ok(AssetPath {
                src_paths: value.src_paths.iter().map(|path| path.copy(budget)).collect::<Result<_, _>>()?,
                ext: value.ext.as_ref().map(|ext| ext.copy(budget)).transpose()?,
            })).transpose()
        }).collect()
    }
}
