//! The records one text evaluation reads: named fields of the root, the preset, the character and the conversation, and
//! only the messages the text asks for. The page's unsaved values replace the stored ones.

use crate::persistent_store::StoreError;
use crate::asset_lists::{unsaved_character, unsaved_conversation, unsaved_settings, AssetList, AssetLists, AssetOwner, KnownLists, UnsavedLists};
use crate::render_display_cbs::history::{History, MessageRange, StoreAccess, StoredConversation};
use crate::render_display_cbs::records::RecordTarget;
use crate::render_display_cbs::{record, DisplayReadError};
use crate::rule_lists::{character_lists, settings_lists, unsaved_apart};
use risunest_ir::stage::StageError;
use risunest_ir::{json::parse_json, Budget, Text, Value};
use risunest_prompt::machine::PromptInput;
use risunest_records::preset::MIRRORS;
use risunest_records::root::copy;
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::Value as Json;
use std::collections::BTreeSet;
use std::sync::Arc;

/// What a text is evaluated against. Without a character no character is selected.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TextTarget {
    pub(super) character_id: Option<String>,
    pub(super) conversation_id: Option<String>,
    pub(super) preset_id: Option<String>,
    /// The revision to read, or the latest one.
    pub(super) revision: Option<i64>,
    /// JSON of the values the page holds that the store may not have, as [`Unsaved`] names them.
    pub(super) unsaved: Option<String>,
}

/// Each part is parsed when it is used, and a message only when a text reads it.
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Unsaved<'a> {
    /// By root name.
    #[serde(borrow)]
    settings: Option<&'a RawValue>,
    /// By field, as `conversation`.
    #[serde(borrow)]
    character: Option<&'a RawValue>,
    #[serde(borrow)]
    conversation: Option<&'a RawValue>,
    /// Replacements applied in order.
    #[serde(borrow)]
    messages: Option<Vec<UnsavedMessages<'a>>>,
    /// The persona the page chose.
    #[serde(borrow)]
    user_name: Option<&'a RawValue>,
    #[serde(borrow)]
    persona_prompt: Option<&'a RawValue>,
}

/// A null count is every message after `start`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UnsavedMessages<'a> {
    start: usize,
    delete_count: Option<usize>,
    #[serde(borrow)]
    messages: Vec<&'a RawValue>,
}

fn invalid(name: &'static str) -> StageError { StageError::Invalid(name.into()) }

fn parsed(json: Option<&RawValue>, budget: &Budget) -> Result<Option<Value>, StageError> {
    Ok(json.map(|json| parse_json(json.get(), budget)).transpose()?)
}

/// Takes the long lists out of a text, as [`unsaved_character`].
type WithoutLists = fn(&str, &KnownLists, &mut Vec<Arc<AssetList>>) -> Result<Option<String>, StageError>;

/// As [`parsed`], with what `without_lists` leaves of the text and without the regex rules that `rules` finds in it.
fn parsed_without(json: Option<&RawValue>, without_lists: WithoutLists, rules: Option<fn(&mut Json) -> Vec<&mut Json>>,
    stored: &StoredConversation, lists: &mut UnsavedLists, budget: &Budget) -> Result<Option<Value>, StageError> {
    let Some(json) = json.map(RawValue::get) else { return Ok(None) };
    let rest = without_lists(json, stored.known_lists(), &mut lists.assets)?;
    let json = rest.as_deref().unwrap_or(json);
    let rest = match rules { Some(rules) => unsaved_apart(json, rules, stored.rules(), &mut lists.rules)?, None => None };
    Ok(Some(parse_json(rest.as_deref().unwrap_or(json), budget)?))
}

fn replace(target: &mut Value, fields: Option<Value>, budget: &Budget) -> Result<(), StageError> {
    for (name, value) in fields.as_ref().unwrap_or(&Value::Undefined).stored_fields() {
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
    /// The conversation holds no `message`; `history` has the rows.
    pub(super) input: PromptInput,
    pub(super) character_id: Option<String>,
    pub(super) persona: UnsavedPersona,
    /// The conversation after the page's unsaved message edits.
    pub(super) history: History,
    /// The lists `input` refers to.
    pub(super) lists: AssetLists,
}

impl TextRecords {
    pub(super) fn read(store: &StoreAccess, target: &TextTarget, budget: &Budget) -> Result<Self, DisplayReadError> {
        budget.check().map_err(StageError::from)?;
        let unsaved: Unsaved<'_> = target.unsaved.as_deref().map(serde_json::from_str).transpose().map_err(|_| invalid("unsaved"))?
            .unwrap_or_default();
        let records = RecordTarget { character_id: target.character_id.clone(), conversation_id: target.conversation_id.clone(),
            preset_id: target.preset_id.clone() };
        let stored = StoredConversation::evaluation(store, &records, target.revision)?;
        let mut input = stored.input(budget)?;
        let mut lists = UnsavedLists::default();
        let settings = parsed_without(unsaved.settings, unsaved_settings, Some(settings_lists), &stored, &mut lists, budget)?;
        for (name, value) in settings.as_ref().unwrap_or(&Value::Undefined).stored_fields() {
            let value = copy(value, budget)?;
            match (&mut input.preset, name.as_unicode().and_then(preset_field)) {
                (Some(preset), Some(field)) => preset.define(Text::from_str(field, budget)?, value, budget)?,
                _ => input.root.define(name.copy(budget)?, value, budget)?,
            }
        }
        let setting = |name: &str| -> Result<Option<Value>, StageError> {
            let Some(settings) = &settings else { return Ok(None) };
            settings.get(name.as_bytes(), budget)?.map(|value| copy(value, budget)).transpose()
        };
        let persona = UnsavedPersona { chosen_name: parsed(unsaved.user_name, budget)?, chosen_prompt: parsed(unsaved.persona_prompt, budget)?,
            name: setting("username")?, prompt: setting("personaPrompt")? };
        replace(&mut input.character, parsed_without(unsaved.character, unsaved_character, Some(character_lists), &stored, &mut lists, budget)?, budget)?;
        replace(&mut input.conversation, parsed_without(unsaved.conversation, unsaved_conversation, None, &stored, &mut lists, budget)?, budget)?;
        let lists = AssetLists::new(stored.clone(), lists);
        let history = History::edited(stored, unsaved.messages.unwrap_or_default().into_iter().map(|edit| {
            let messages = edit.messages.into_iter().map(|message| {
                if !message.get().starts_with('{') { return Err(invalid("messages")); }
                Ok(message.get().into())
            }).collect::<Result<_, _>>()?;
            Ok(MessageRange { start: edit.start, delete_count: edit.delete_count, messages })
        })).map_err(|error| match error {
            DisplayReadError::Missing("display-edits") => invalid("messages").into(),
            error => error,
        })?;
        Ok(Self { input, character_id: target.character_id.clone(), persona, history, lists })
    }

    pub(super) fn revision(&self) -> i64 { self.history.stored().revision() }

    /// Puts the lorebooks that `input` refers to into it, for a reader of the records themselves.
    pub(super) fn read_lorebooks(&mut self, budget: &Budget) -> Result<(), StageError> {
        let lists = &self.lists;
        let put = |record: &mut Value, field: &str| -> Result<(), StageError> {
            let Some(owner) = AssetOwner::of(record.get(field.as_bytes(), budget)?, budget)? else { return Ok(()) };
            Ok(record.define(Text::from_str(field, budget)?, parse_json(lists.list(owner)?.json(), budget)?, budget)?)
        };
        put(&mut self.input.character, "globalLore")?;
        put(&mut self.input.conversation, "localLore")?;
        let Value::Object(root) = &mut self.input.root else { return Ok(()) };
        for (name, value) in root.as_mut_slice() {
            let Value::Array(modules) = value else { continue };
            if name.equals_ascii(b"modules") { modules.as_mut_slice().iter_mut().try_for_each(|module| put(module, "lorebook"))?; }
        }
        Ok(())
    }

    /// `result` with the store's failure behind it, if one stopped the evaluation.
    pub(super) fn settled<T>(&self, result: Result<T, DisplayReadError>) -> Result<T, DisplayReadError> {
        result.map_err(|error| match error {
            DisplayReadError::Stage(error) => self.history.stored().failure(error),
            DisplayReadError::Store(StoreError::SnapshotReleased) => DisplayReadError::Missing("display-stale"),
            error => error,
        })
    }

    /// The `chaId` and `name` of the stored characters other than this one that `messages` name in `saying`.
    pub(super) fn other_speakers(&self, messages: &[Value], budget: &Budget) -> Result<Vec<Value>, DisplayReadError> {
        let mut ids = BTreeSet::new();
        for message in messages {
            budget.work(1).map_err(StageError::from)?;
            let Some(Value::Text(id)) = message.get(b"saying", budget).map_err(StageError::from)? else { continue };
            if let Some(id) = id.as_unicode() {
                if !id.is_empty() && self.character_id.as_deref() != Some(id) { ids.insert(id); }
            }
        }
        if ids.is_empty() { return Ok(Vec::new()); }
        self.history.stored().with_lease(|store, lease| {
            let mut speakers = Vec::new();
            for id in &ids {
                let Some(summary) = store.read_character_summary(id, Some(lease))? else { continue };
                speakers.push(record(&serde_json::json!({ "chaId": id, "name": summary.name }), budget)?);
            }
            Ok(speakers)
        })
    }
}
