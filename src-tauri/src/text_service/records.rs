//! The records one text evaluation reads: named fields of the root, the preset and the character, the conversation
//! without its messages, and only the messages the text asks for. The page's unsaved values replace the stored ones.

use crate::persistent_store::{record_fields::FieldRecord, PersistentStore, PersistentStoreState};
use crate::persistent_store::commands::with_store_mut;
use crate::render_display_cbs::{read_display_messages, record, DisplayReadError, DisplayTarget};
use risunest_cbs_experimental::cbs::processor::HistoryAccess;
use risunest_ir::stage::StageError;
use risunest_ir::{json::parse_json, Budget, OwnedVec, Text, Value};
use risunest_prompt::machine::PromptInput;
use risunest_records::preset::MIRRORS;
use risunest_records::root::copy;
use serde::Deserialize;
use std::collections::BTreeMap;
use tauri::Manager;

/// The root fields the engines read outside the preset.
const ROOT_FIELDS: [&str; 15] = ["username", "personaPrompt", "personas", "selectedPersona", "globalChatVariables",
    "jailbreakToggle", "language", "customModels", "authorNotePresets", "modules", "enabledModules", "dynamicAssets",
    "dynamicAssetsEditDisplay", "loreBookDepth", "loreBookToken"];
/// The settings a preset replaces, by their root names.
const PRESET_SETTINGS: [&str; 12] = ["mainPrompt", "jailbreak", "globalNote", "maxContext", "aiModel", "subModel",
    "promptTemplate", "templateDefaultVariables", "moduleIntergration", "customFlags", "enableCustomFlags", "presetRegex"];
const CHARACTER_FIELDS: [&str; 21] = ["type", "chaId", "name", "nickname", "personality", "desc", "scenario",
    "exampleMessage", "firstMessage", "alternateGreetings", "firstMsgIndex", "defaultVariables", "emotionImages",
    "additionalAssets", "prebuiltAssetCommand", "prebuiltAssetExclude", "globalLore", "loreSettings", "modules",
    "customscript", "triggerscript"];

/// What a text is evaluated against. Without a character no character is selected.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TextTarget {
    pub(super) character_id: Option<String>,
    pub(super) conversation_id: Option<String>,
    pub(super) preset_id: Option<String>,
    /// The revision to read, or the latest one.
    pub(super) revision: Option<i64>,
    /// JSON of the values the page holds that the store may not have: `settings` by root name, `character` and
    /// `conversation` by field, `messages` as `[index, message]` with one past the end appending, and `userName` and
    /// `personaPrompt` for a persona the page chose.
    pub(super) unsaved: Option<String>,
}

/// Where the records come from: the open store of the app, or a store a test owns.
pub(super) trait Stored {
    fn read<T>(&mut self, read: impl FnOnce(&mut PersistentStore) -> Result<T, DisplayReadError>) -> Result<T, DisplayReadError>;
}

impl Stored for tauri::AppHandle {
    fn read<T>(&mut self, read: impl FnOnce(&mut PersistentStore) -> Result<T, DisplayReadError>) -> Result<T, DisplayReadError> {
        with_store_mut(self.state::<PersistentStoreState>(), |store| Ok(read(store)))?
    }
}

fn at_revision<T>(store: &mut PersistentStore, revision: i64,
    read: impl FnOnce(&PersistentStore, &str) -> Result<T, DisplayReadError>) -> Result<T, DisplayReadError> {
    let lease = store.acquire_revision(revision)?.lease;
    let result = read(store, &lease);
    store.release_revision(&lease)?;
    result
}

fn invalid(name: &'static str) -> StageError { StageError::Invalid(name.into()) }

fn empty(budget: &Budget) -> Result<Value, StageError> { Ok(Value::Object(OwnedVec::new(budget)?)) }

fn replace(target: &mut Value, fields: Option<&Value>, budget: &Budget) -> Result<(), StageError> {
    for (name, value) in fields.unwrap_or(&Value::Undefined).stored_fields() {
        target.define(name.copy(budget)?, copy(value, budget)?, budget)?;
    }
    Ok(())
}

fn preset_field(setting: &str) -> Option<&'static str> {
    MIRRORS.iter().find(|(name, _)| *name == setting).map(|(_, field)| *field)
}

/// The persona texts the page sends in place of the stored ones.
#[derive(Default)]
pub(super) struct UnsavedPersona {
    /// Used whatever persona the conversation is bound to.
    pub(super) chosen_name: Option<Value>,
    pub(super) chosen_prompt: Option<Value>,
    /// `db.username` and `db.personaPrompt`, used without a bound persona.
    pub(super) name: Option<Value>,
    pub(super) prompt: Option<Value>,
}

pub(super) struct TextRecords {
    /// The conversation holds no `message`; [`TextRecords::history`] has the rows.
    pub(super) input: PromptInput,
    pub(super) character_id: Option<String>,
    pub(super) persona: UnsavedPersona,
    pub(super) revision: i64,
    pub(super) total: usize,
    conversation_id: Option<String>,
    stored: usize,
    edited: BTreeMap<usize, Value>,
    rows: BTreeMap<usize, Value>,
    complete: Option<Vec<Value>>,
}

impl TextRecords {
    /// `indices` are the messages the texts belong to.
    pub(super) fn read(stored: &mut impl Stored, target: &TextTarget, indices: &[i64], budget: &Budget) -> Result<Self, DisplayReadError> {
        let unsaved = match &target.unsaved {
            Some(json) => parse_json(json, budget).map_err(StageError::from)?,
            None => Value::Undefined,
        };
        stored.read(|store| {
            let revision = match target.revision { Some(revision) => revision, None => store.revision()? };
            at_revision(store, revision, |store, lease| Self::read_at(store, lease, revision, target, &unsaved, indices, budget))
        })
    }

    fn read_at(store: &PersistentStore, lease: &str, revision: i64, target: &TextTarget, unsaved: &Value, indices: &[i64],
        budget: &Budget) -> Result<Self, DisplayReadError> {
        budget.check().map_err(StageError::from)?;
        let fields = |source: FieldRecord<'_>, names: &[&str]| -> Result<Option<Value>, DisplayReadError> {
            store.read_record_fields(source, names, Some(lease))?
                .map(|fields| record(&serde_json::Value::Object(fields), budget)).transpose()
        };
        let part = |name: &str| unsaved.get(name.as_bytes(), budget).map_err(StageError::from);
        let given = |name: &str| -> Result<Option<Value>, StageError> { Ok(part(name)?.map(|value| copy(value, budget)).transpose()?) };

        let mut preset = match &target.preset_id {
            Some(id) => {
                let names: Vec<&str> = PRESET_SETTINGS.iter().filter_map(|name| preset_field(name)).collect();
                Some(fields(FieldRecord::Preset(id), &names)?.ok_or(DisplayReadError::Missing("preset"))?)
            }
            None => None,
        };
        let mut names = ROOT_FIELDS.to_vec();
        if preset.is_none() { names.extend(PRESET_SETTINGS); }
        let mut root = match fields(FieldRecord::Root, &names)? { Some(root) => root, None => empty(budget)? };
        let settings = part("settings")?;
        for (name, value) in settings.unwrap_or(&Value::Undefined).stored_fields() {
            let value = copy(value, budget)?;
            match (&mut preset, name.as_unicode().and_then(preset_field)) {
                (Some(preset), Some(field)) => preset.define(Text::from_str(field, budget).map_err(StageError::from)?, value, budget),
                _ => root.define(name.copy(budget).map_err(StageError::from)?, value, budget),
            }.map_err(StageError::from)?;
        }
        let setting = |name: &str| -> Result<Option<Value>, StageError> {
            let Some(settings) = settings else { return Ok(None) };
            settings.get(name.as_bytes(), budget)?.map(|value| copy(value, budget)).transpose()
        };
        let persona = UnsavedPersona { chosen_name: given("userName")?, chosen_prompt: given("personaPrompt")?,
            name: setting("username")?, prompt: setting("personaPrompt")? };

        let mut character = match &target.character_id {
            Some(id) => fields(FieldRecord::Character(id), &CHARACTER_FIELDS)?.ok_or(DisplayReadError::Missing("character"))?,
            None => empty(budget)?,
        };
        replace(&mut character, part("character")?, budget)?;
        let (mut conversation, stored) = match (&target.character_id, &target.conversation_id) {
            (Some(character), Some(conversation)) => {
                let detail = store.read_conversation_metadata(character, conversation, Some(lease))?
                    .ok_or(DisplayReadError::Missing("conversation"))?.value;
                let total = usize::try_from(detail.total_messages).map_err(|_| DisplayReadError::Missing("length"))?;
                (record(&detail.conversation, budget)?, total)
            }
            _ => (empty(budget)?, 0),
        };
        replace(&mut conversation, part("conversation")?, budget)?;

        let mut edited = BTreeMap::new();
        let mut total = stored;
        for entry in part("messages")?.unwrap_or(&Value::Undefined).stored_list() {
            let Some([Value::Number(index), message]) = entry.array() else { return Err(invalid("messages").into()) };
            if index.fract() != 0.0 || *index < 0.0 || *index > total as f64 { return Err(invalid("messages").into()); }
            total = total.max(*index as usize + 1);
            edited.insert(*index as usize, copy(message, budget)?);
        }
        let input = PromptInput { root, preset, character, conversation, history_start: None, history_ended_at_all_before: false,
            continue_instruction: false };
        let mut records = Self { input, character_id: target.character_id.clone(), persona, revision, total,
            conversation_id: target.conversation_id.clone(), stored, edited, rows: BTreeMap::new(), complete: None };
        let mut indices: Vec<usize> = indices.iter().filter_map(|index| usize::try_from(*index).ok()).chain(total.checked_sub(1))
            .filter(|index| *index < stored && !records.edited.contains_key(index)).collect();
        indices.sort_unstable();
        indices.dedup();
        let rows = records.stored_rows(store, lease, Some(&indices), budget)?;
        records.rows = indices.into_iter().zip(rows).collect();
        for (index, message) in &records.edited { records.rows.insert(*index, copy(message, budget)?); }
        Ok(records)
    }

    fn stored_rows(&self, store: &PersistentStore, lease: &str, indices: Option<&[usize]>, budget: &Budget)
        -> Result<Vec<Value>, DisplayReadError> {
        let (Some(character_id), Some(conversation_id)) = (&self.character_id, &self.conversation_id) else { return Ok(Vec::new()) };
        let target = DisplayTarget { character_id, conversation_id, preset_id: None };
        read_display_messages(store, &target, Some(lease), self.stored, indices, budget)
    }

    /// The message at `index` among those read so far.
    pub(super) fn row(&self, index: i64) -> Option<&Value> {
        let index = usize::try_from(index).ok()?;
        match &self.complete {
            Some(rows) => rows.get(index),
            None => self.rows.get(&index),
        }
    }

    /// Every message, read at the revision of the other records.
    pub(super) fn read_all(&mut self, stored: &mut impl Stored, budget: &Budget) -> Result<&[Value], DisplayReadError> {
        if self.complete.is_none() {
            let mut rows = stored.read(|store| at_revision(store, self.revision, |store, lease| self.stored_rows(store, lease, None, budget)))?;
            for (index, message) in &self.edited {
                let message = copy(message, budget)?;
                if *index < rows.len() { rows[*index] = message; } else { rows.push(message); }
            }
            self.complete = Some(rows);
        }
        Ok(self.complete.as_deref().unwrap_or_default())
    }

    pub(super) fn is_complete(&self) -> bool { self.complete.is_some() }

    /// The history a CBS call reads. A row that was not read declines the call as `history-unprepared`.
    pub(super) fn history(&self, budget: &Budget) -> Result<HistoryAccess, StageError> {
        let copies = |rows: &[Value]| rows.iter().map(|row| copy(row, budget)).collect::<Result<Vec<_>, _>>();
        Ok(match &self.complete {
            Some(rows) => HistoryAccess { length: self.total, rows: Vec::new(), complete: Some(copies(rows)?), searches: Vec::new() },
            None => HistoryAccess { length: self.total,
                rows: self.rows.iter().map(|(index, row)| Ok((*index, copy(row, budget)?))).collect::<Result<_, StageError>>()?,
                complete: None, searches: Vec::new() },
        })
    }
}
