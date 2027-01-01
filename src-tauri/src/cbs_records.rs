//! The stored records `risuChatParser` reads outside its input, read into the CBS host database. The send's CBS stage
//! and the display render read them alike and set what only they know on the result.

use crate::asset_lists::{stored_entries, AssetLists};
use risunest_cbs_experimental::cbs::processor::{text_units, AssetEntries, Character as Card, Chat, Database, LocalePart, LocalePattern, LocalTime,
    Module, Platform, Snapshot, Source, TimeZone};
use risunest_cbs_experimental::cbs::{units, Units};
use risunest_ir::stage::StageError;
use risunest_ir::{Budget, OwnedVec, Text, Value};
use risunest_prompt::machine::{pinned_assets, PromptAssetList, PromptInput};
use std::sync::Arc;
use risunest_records::modules::{select_conversation_modules_with_integration, ModuleSources};
use risunest_records::root::{copy, is_text, Root};
use risunest_records::toggles::LastDefaults;
use risunest_records::{character::Character, conversation::Conversation, persona, preset::Preset, settings::Settings};
use std::collections::HashMap;

/// What `{{user}}` returns and the database the host registrations read.
pub(crate) struct Records {
    pub(crate) user: Units,
    pub(crate) database: Database,
}

/// The WebView environment at the beginning of an input, Send or preview.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct CbsHost {
    pub(crate) screen_width: u32,
    pub(crate) screen_height: u32,
    pub(crate) app_version: String,
    pub(crate) language: String,
    pub(crate) browser_language: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) trigger_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) locale_formats: Option<LocaleFormats>,
}

/// `toLocaleTimeString()` and `toLocaleDateString()` in the page's default locale; a format the parts cannot express is
/// left out.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LocaleFormats {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) time: Option<LocaleFormat>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) date: Option<LocaleFormat>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct LocaleFormat {
    pub(crate) parts: Vec<LocaleField>,
    /// The hour and day period texts of each local hour.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) hours: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) day_periods: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", rename_all_fields = "camelCase", deny_unknown_fields)]
pub(crate) enum LocaleField {
    Literal(String),
    Year,
    Month { two_digit: bool },
    Day { two_digit: bool },
    Hour,
    Minute { two_digit: bool },
    Second { two_digit: bool },
    DayPeriod,
}

impl LocaleFormat {
    fn pattern(&self) -> Option<LocalePattern> {
        let covered = |field: LocaleField, texts: &[String]| texts.len() == 24 || !self.parts.contains(&field);
        if !covered(LocaleField::Hour, &self.hours) || !covered(LocaleField::DayPeriod, &self.day_periods) { return None; }
        let texts = |texts: &[String]| texts.iter().map(|text| units(text)).collect();
        Some(LocalePattern {
            parts: self.parts.iter().map(|part| match part {
                LocaleField::Literal(text) => LocalePart::Literal(units(text)),
                LocaleField::Year => LocalePart::Year,
                &LocaleField::Month { two_digit } => LocalePart::Month { two_digit },
                &LocaleField::Day { two_digit } => LocalePart::Day { two_digit },
                LocaleField::Hour => LocalePart::Hour,
                &LocaleField::Minute { two_digit } => LocalePart::Minute { two_digit },
                &LocaleField::Second { two_digit } => LocalePart::Second { two_digit },
                LocaleField::DayPeriod => LocalePart::DayPeriod,
            }).collect(),
            hours: texts(&self.hours),
            day_periods: texts(&self.day_periods),
        })
    }
}

/// `HH:MM:SS` and `YYYY-MM-DD`, for a locale whose own format the page could not express.
fn plain_formats() -> (LocalePattern, LocalePattern) {
    let literal = |text: &str| LocalePart::Literal(units(text));
    let time = vec![LocalePart::Hour, literal(":"), LocalePart::Minute { two_digit: true }, literal(":"), LocalePart::Second { two_digit: true }];
    let date = vec![LocalePart::Year, literal("-"), LocalePart::Month { two_digit: true }, literal("-"), LocalePart::Day { two_digit: true }];
    (LocalePattern { parts: time, hours: (0..24).map(|hour| units(&format!("{hour:02}"))).collect(), ..LocalePattern::default() },
        LocalePattern { parts: date, ..LocalePattern::default() })
}

/// The local time a send reads: the captured offsets, held before and after the captured span.
fn send_time(time: LocalTime, formats: Option<&LocaleFormats>) -> LocalTime {
    let LocalTime { mut zone, .. } = time;
    if let Some(first) = zone.transitions.first_mut() { first.0 = f64::NEG_INFINITY; }
    zone.end = f64::INFINITY;
    let (time, date) = plain_formats();
    let captured = |format: Option<&LocaleFormat>| format.and_then(LocaleFormat::pattern);
    LocalTime {
        zone,
        time_format: Some(captured(formats.and_then(|formats| formats.time.as_ref())).unwrap_or(time)),
        date_format: Some(captured(formats.and_then(|formats| formats.date.as_ref())).unwrap_or(date)),
    }
}

/// `getModelInfo` of an id no model has, or of none.
fn unknown_model(id: Option<&[u16]>, budget: &Budget) -> Result<Value, StageError> {
    let id = id.unwrap_or_default();
    let unknown = units("Unknown");
    let name = if id.is_empty() { &unknown[..] } else { id };
    let mut fields = OwnedVec::new(budget)?;
    for (key, value) in [("id", id), ("name", name), ("shortName", name), ("internalID", id)] {
        fields.push((Text::from_str(key, budget)?, Value::Text(Text::from_units(value, budget)?)))?;
    }
    // LLMProvider.AsIs, LLMFormat.OpenAICompatible and LLMTokenizer.Unknown.
    for (key, value) in [("provider", Value::Number(4.0)), ("format", Value::Number(0.0)), ("flags", Value::Array(OwnedVec::new(budget)?)),
        ("tokenizer", Value::Number(0.0))] {
        fields.push((Text::from_str(key, budget)?, value))?;
    }
    Ok(Value::Object(fields))
}

/// The registrations that read the page's environment.
pub(crate) fn send_declines(host: Option<&CbsHost>) -> Vec<&'static str> {
    if host.is_some() { Vec::new() } else { vec!["screenwidth", "screenheight", "metadata"] }
}

/// What the input stage and a send read, with the page's environment and `getModelInfo` of a model without a record.
pub(crate) fn send_snapshot(user: Units, mut database: Database, host: Option<&CbsHost>, budget: &Budget) -> Result<Snapshot, StageError> {
    if let Some(host) = host {
        database.viewport = (host.screen_width, host.screen_height);
        database.trigger_id = host.trigger_id.as_deref().map(units);
        database.language = Some(units(&host.language));
        database.platform = Platform { tauri: true, app_version: units(&host.app_version), browser_language: units(&host.browser_language) };
    }
    if database.model_info.is_none() { database.model_info = Some(unknown_model(database.model.as_deref(), budget)?); }
    database.local_time = database.local_time.map(|time| send_time(time, host.and_then(|host| host.locale_formats.as_ref())));
    Ok(Snapshot { user, source: Source::Database(Box::new(database)), declined: send_declines(host), ..Snapshot::default() })
}

/// The most local offset changes a capture holds; a zone with more declines what reads it.
const MAX_TRANSITIONS: usize = 1024;

/// A captured local time zone: at least one start, in increasing order before `end`, each a valid time value, and
/// offsets within a day, as the local time conversion assumes; any other capture declines what reads it.
pub(crate) fn local_time_zone(transitions: &[(i64, i64)], end: i64) -> Option<TimeZone> {
    let time = |t: i64| t.unsigned_abs() <= 8_640_000_000_000_000;
    let valid = transitions.len() <= MAX_TRANSITIONS && time(end)
        && transitions.iter().all(|&(start, offset)| time(start) && offset.unsigned_abs() < 86_400_000)
        && transitions.windows(2).all(|pair| pair[0].0 < pair[1].0) && transitions.last().is_some_and(|last| last.0 < end);
    valid.then(|| TimeZone { transitions: transitions.iter().map(|&(start, offset)| (start as f64, offset as f64)).collect(),
        end: end as f64 })
}

/// A stored value read as text: a primitive in its string form, an array or object as empty text, None when nullish.
pub(crate) fn optional(value: Option<&Value>, budget: &Budget) -> Result<Option<Units>, StageError> {
    Ok(value.unwrap_or(&Value::Undefined).stored_text(budget)?.as_ref().map(text_units))
}

/// Each field of a stored object whose value reads as text.
pub(crate) fn strings(value: Option<&Value>, budget: &Budget) -> Result<HashMap<Units, Units>, StageError> {
    let mut strings = HashMap::new();
    for (key, value) in value.unwrap_or(&Value::Undefined).stored_fields() {
        budget.work(key.len_units().saturating_add(1))?;
        if let Some(value) = optional(Some(value), budget)? { strings.insert(text_units(key), value); }
    }
    Ok(strings)
}

/// A stored list copied entry by entry; None when nullish.
pub(crate) fn values(value: Option<&Value>, budget: &Budget) -> Result<Option<Vec<Value>>, StageError> {
    match value {
        None | Some(Value::Null | Value::Undefined) => Ok(None),
        Some(entries) => entries.stored_list().iter().map(|entry| copy(entry, budget)).collect::<Result<_, _>>().map(Some),
    }
}

/// An asset list or a lorebook, which stays unread when the record only refers to it.
#[derive(Debug)]
struct Pinned(Arc<dyn PromptAssetList>);

impl risunest_cbs_experimental::cbs::processor::AssetReader for Pinned {
    fn read(&self, visit: &mut dyn FnMut(&Value) -> bool) -> Result<(), StageError> { self.0.read(visit) }
}

fn assets(input: &PromptInput, value: Option<&Value>, lists: Option<&AssetLists>, budget: &Budget) -> Result<Option<AssetEntries>, StageError> {
    if let Some(list) = pinned_assets(&input.assets, value, budget)? {
        return Ok(Some(AssetEntries::Stored(Arc::new(Pinned(list.clone())))));
    }
    if let Some(entries) = stored_entries(value, lists, budget)? { return Ok(Some(entries)); }
    Ok(values(value, budget)?.map(AssetEntries::Loaded))
}

/// Only the fields read by moduleenabled and moduleassetlist, in getModules() order.
fn modules<'a>(input: &PromptInput, selected: impl IntoIterator<Item = &'a Value>, lists: Option<&AssetLists>, budget: &Budget) -> Result<Vec<Module>, StageError> {
    selected.into_iter().map(|module| {
        let namespace = module.get(b"namespace", budget)?.map(|value| copy(value, budget)).transpose()?;
        Ok(Module { namespace: namespace.unwrap_or(Value::Undefined), assets: assets(input, module.get(b"assets", budget)?, lists, budget)? })
    }).collect()
}

/// The records of `input` as the send's CBS reads them, with `getModelInfo(db.aiModel)` from `model_info`, which gets the
/// resolved settings and the stored `aiModel`. The database leaves the host state at its defaults: no window size, no
/// local time and no platform. `lore` also reads the lorebooks of the character, the chat and the selected modules.
/// `lists` has the lists the records refer to.
pub(crate) fn read(input: &PromptInput, lists: Option<&AssetLists>, lore: bool, budget: &Budget,
    model_info: impl FnOnce(&Settings<'_>, Option<&Value>) -> Result<Option<Value>, StageError>) -> Result<Records, StageError> {
    let root = Root::new(&input.root)?;
    let preset = input.preset.as_ref().map(Preset::new).transpose()?;
    let settings = Settings::derive(root, preset, budget)?;
    let character = Character::new(&input.character)?;
    let conversation = Conversation::new(&input.conversation)?;
    let binding = risunest_records::author_note::Binding::from_records(&input.root, &input.conversation, budget)?;
    let note = risunest_records::author_note::resolve(binding.as_ref(), conversation.get("note", budget)?, budget)?
        .map(|note| copy(note, budget)).transpose()?;
    let field = |name: &str| character.get(name, budget);
    let setting = |name: &str| settings.get(name, budget);
    let field_text = |name: &str| optional(field(name)?, budget);
    let setting_text = |name: &str| optional(setting(name)?, budget);
    let (user, persona_prompt) = match persona::bound(root, conversation, budget)? {
        Some(bound) => (
            optional(bound.get("name", budget)?, budget)?.unwrap_or_default(),
            optional(bound.get("personaPrompt", budget)?, budget)?.unwrap_or_default(),
        ),
        None => (setting_text("username")?.unwrap_or_else(|| units("User")), setting_text("personaPrompt")?.unwrap_or_default()),
    };
    let mut author_notes = Vec::new();
    for card in setting("promptTemplate")?.unwrap_or(&Value::Undefined).stored_list() {
        if !is_text(card.get(b"type", budget)?, "authornote") { continue; }
        if let Some(note) = optional(card.get(b"defaultText", budget)?, budget)?.filter(|note| !note.is_empty()) {
            author_notes.push(note);
            break;
        }
    }
    let max_context = settings.number("maxContext", budget)?.filter(|value| value.is_finite()).unwrap_or(4000.0);
    let mut variables = HashMap::new();
    for (key, value) in conversation.get("scriptstate", budget)?.unwrap_or(&Value::Undefined).stored_fields() {
        budget.work(key.len_units().saturating_add(1))?;
        let mut key = key.units();
        if key.next() != Some(0x24) { continue; }
        if let Some(value) = optional(Some(value), budget)? { variables.insert(key.collect(), value); }
    }
    let first_message_index = match conversation.greeting_index(budget)? {
        Some(index) => index,
        None => character.fields().number("firstMsgIndex", budget)?.unwrap_or(-1.0),
    };
    let messages = if input.history.is_some() { Vec::new() } else {
        conversation.get("message", budget)?.unwrap_or(&Value::Undefined).stored_list()
            .iter().map(|row| copy(row, budget)).collect::<Result<_, _>>()?
    };
    let alternate_greetings = character.alternate_greetings(budget)?.iter()
        .map(|greeting| optional(Some(greeting), budget).map(Option::unwrap_or_default)).collect::<Result<_, _>>()?;
    let lorebook = |value: Option<&Value>| if lore { assets(input, value, lists, budget).map(Option::unwrap_or_default) } else { Ok(AssetEntries::default()) };
    let card = Card {
        id: field_text("chaId")?.unwrap_or_default(),
        name: field_text("name")?.unwrap_or_default(),
        nickname: field_text("nickname")?.unwrap_or_default(),
        personality: Some(field_text("personality")?.unwrap_or_default()),
        description: Some(field_text("desc")?.unwrap_or_default()),
        scenario: Some(field_text("scenario")?.unwrap_or_default()),
        example_message: Some(field_text("exampleMessage")?.unwrap_or_default()),
        first_message: Some(field_text("firstMessage")?.unwrap_or_default()),
        alternate_greetings,
        default_variables: field_text("defaultVariables")?.unwrap_or_default(),
        global_lore: lorebook(field("globalLore")?)?,
        emotion_images: assets(input, field("emotionImages")?, lists, budget)?,
        additional_assets: assets(input, field("additionalAssets")?, lists, budget)?,
        prebuilt_asset_command: character.truthy("prebuiltAssetCommand", budget)?,
        prebuilt_asset_exclude: values(field("prebuiltAssetExclude")?, budget)?,
        chat: Chat {
            id: optional(conversation.get("id", budget)?, budget)?,
            first_message_index,
            note,
            variables,
            unreadable_variables: Default::default(),
            local_variables: strings(conversation.get("GLGlobalVariables", budget)?, budget)?,
            messages,
            history_source: input.history.clone(),
            local_lore: lorebook(conversation.get("localLore", budget)?)?,
            window_start: input.history_start,
        },
    };
    let model_value = setting("aiModel")?;
    let model = optional(model_value, budget)?;
    let model_info = model_info(&settings, model_value)?;
    let sources = ModuleSources::for_conversation(&input.root, &input.character, &input.conversation, budget)?;
    let selected = select_conversation_modules_with_integration(&sources, setting("moduleIntergration")?, budget)?;
    static ZERO_TOGGLES: LastDefaults = LastDefaults::new();
    let zero_toggles = ZERO_TOGGLES.read(setting("customPromptTemplateToggle")?, selected.iter().copied(), field("customModuleToggle")?, budget)?;
    let module_lorebooks = selected.iter().map(|module| lorebook(module.get(b"lorebook", budget)?)).collect::<Result<_, StageError>>()?;
    let database = Database {
        modules: modules(input, selected, lists, budget)?,
        module_lorebooks,
        character: Some(card),
        persona_prompt,
        main_prompt: setting_text("mainPrompt")?,
        jailbreak: setting_text("jailbreak")?,
        global_note: setting_text("globalNote")?,
        author_notes,
        template_default_variables: setting_text("templateDefaultVariables")?.unwrap_or_default(),
        global_variables: strings(setting("globalChatVariables")?, budget)?,
        zero_toggles,
        model,
        sub_model: setting_text("subModel")?,
        jailbreak_toggle: settings.truthy("jailbreakToggle", budget)?,
        max_context,
        model_info,
        ..Database::default()
    };
    Ok(Records { user, database })
}
