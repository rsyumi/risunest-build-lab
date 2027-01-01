//! The fields of the stored records the display engines name. A display reads these alone, so an engine that names one
//! more adds it here.

use super::{record, DisplayReadError, DisplayTarget};
use crate::native_generation::root_defaults;
use crate::persistent_store::{named_fields::FieldRecord, PersistentStore};
use crate::rule_lists::{character_lists, settings_lists};
use risunest_ir::Budget;
use risunest_records::modules::{select_conversation_modules_with_integration, ModuleSources};
use risunest_records::preset::{Preset, MIRRORS};
use risunest_records::{root::Root, settings::Settings};
use serde_json::Value;
use std::sync::Arc;

/// The root fields read outside the preset settings.
pub(crate) const ROOT_FIELDS: [&str; 17] = ["username", "personaPrompt", "personas", "selectedPersona", "globalChatVariables",
    "jailbreakToggle", "language", "customModels", "authorNotePresets", "modules", "enabledModules", "dynamicAssets",
    "dynamicAssetsEditDisplay", "legacyMediaFindings", "assetMaxDifference", "loreBookDepth", "loreBookToken"];
/// The settings a preset replaces, by their root names.
pub(crate) const PRESET_SETTINGS: [&str; 13] = ["mainPrompt", "jailbreak", "globalNote", "maxContext", "aiModel", "subModel",
    "promptTemplate", "templateDefaultVariables", "moduleIntergration", "customPromptTemplateToggle", "customFlags",
    "enableCustomFlags", "presetRegex"];
pub(crate) const CHARACTER_FIELDS: [&str; 24] = ["type", "chaId", "name", "nickname", "personality", "desc", "scenario",
    "exampleMessage", "firstMessage", "alternateGreetings", "firstMsgIndex", "defaultVariables", "emotionImages",
    "additionalAssets", "prebuiltAssetCommand", "prebuiltAssetExclude", "globalLore", "loreSettings", "modules",
    "customscript", "triggerscript", "lowLevelAccess", "replaceGlobalNote", "customModuleToggle"];
/// The conversation without its messages and its long-term memory.
pub(crate) const CONVERSATION_FIELDS: [&str; 9] = ["id", "note", "authorNotePreset", "fmIndex", "scriptstate", "GLGlobalVariables",
    "modules", "bindedPersona", "localLore"];

/// The fields of a module that a display reads.
const MODULE_FIELDS: [&str; 8] = ["id", "namespace", "lowLevelAccess", "assets", "lorebook", "regex", "trigger", "customModuleToggle"];

/// The records to read. Without its id a record is empty, and so is a conversation without its character.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct RecordTarget {
    pub(crate) character_id: Option<String>,
    pub(crate) conversation_id: Option<String>,
    pub(crate) preset_id: Option<String>,
}

impl From<&DisplayTarget<'_>> for RecordTarget {
    fn from(target: &DisplayTarget<'_>) -> Self {
        Self { character_id: Some(target.character_id.to_owned()), conversation_id: Some(target.conversation_id.to_owned()),
            preset_id: target.preset_id.map(str::to_owned) }
    }
}

/// The named fields of a display's records at one revision.
pub(super) struct StoredFields {
    pub(super) root: Value,
    pub(super) preset: Option<Value>,
    pub(super) character: Value,
    pub(super) conversation: Value,
    pub(super) total: usize,
}

impl StoredFields {
    /// `beside_lists` leaves a reference in place of each long list.
    pub(super) fn read(store: &PersistentStore, target: &RecordTarget, beside_lists: bool, lease: Option<&str>) -> Result<Self, DisplayReadError> {
        let fields = |record, names: &[&str], missing| -> Result<Value, DisplayReadError> {
            let fields = if beside_lists { store.read_fields_beside_lists(record, names, lease)? } else { store.read_named_fields(record, names, lease)? };
            Ok(Value::Object(fields.ok_or(DisplayReadError::Missing(missing))?))
        };
        let preset = target.preset_id.as_deref().map(|id| {
            let names: Vec<_> = MIRRORS.iter().filter(|(setting, _)| PRESET_SETTINGS.contains(setting)).map(|(_, field)| *field).collect();
            fields(FieldRecord::Preset(id), &names, "preset")
        }).transpose()?;
        let mut root = ROOT_FIELDS.to_vec();
        // No flag protects these settings, so a preset replaces every one of them.
        if preset.is_none() { root.extend(PRESET_SETTINGS); }
        let root = root_defaults::read_filled(&root, |names| fields(FieldRecord::Root, names, "root"))?;
        let mut character = match &target.character_id {
            Some(id) => fields(FieldRecord::Character(id), &CHARACTER_FIELDS, "character")?,
            None => Value::Object(Default::default()),
        };
        let (mut conversation, total) = match (&target.character_id, &target.conversation_id) {
            (Some(character_id), Some(conversation_id)) => {
                let selected = if beside_lists { store.read_conversation_beside_lists(character_id, conversation_id, &CONVERSATION_FIELDS, lease)? }
                    else { store.read_conversation_selection(character_id, conversation_id, &CONVERSATION_FIELDS.map(String::from), &[], lease)? };
                let selected = selected.ok_or(DisplayReadError::Missing("conversation"))?;
                (Value::Object(selected.fields), usize::try_from(selected.total_messages).map_err(|_| DisplayReadError::Missing("length"))?)
            }
            _ => (Value::Object(Default::default()), 0),
        };
        root_defaults::load_lorebooks(&mut character, &mut conversation);
        Ok(Self { root, preset, character, conversation, total })
    }

    /// Leaves out what no display reads and each row would parse: the modules the conversation does not select, the other
    /// fields of a module, the prompt cards that hold no author's note, the greetings the conversation does not show
    /// unless a script names the function that reads them, and the regex rules that change no display.
    pub(super) fn keep_display_fields(&mut self) -> Result<(), DisplayReadError> {
        for settings in [Some(&mut self.root), self.preset.as_mut()].into_iter().flatten() {
            if let Some(cards) = settings.get_mut("promptTemplate").and_then(Value::as_array_mut) { cards.retain(|card| card["type"] == "authornote"); }
        }
        self.keep_selected_modules()?;
        let selected = [&self.conversation["fmIndex"], &self.character["firstMsgIndex"]].into_iter().find(|index| !index.is_null());
        // An index that is no number stays with its readers.
        if let Some(selected) = selected.map_or(Some(-1.0), Value::as_f64).filter(|_| !self.reads_greetings()) {
            for (index, greeting) in self.character.get_mut("alternateGreetings").and_then(Value::as_array_mut).into_iter().flatten().enumerate() {
                if index as f64 != selected { *greeting = "".into(); }
            }
        }
        for module in self.root["modules"].as_array_mut().into_iter().flatten().filter_map(Value::as_object_mut) {
            module.retain(|name, _| MODULE_FIELDS.contains(&name.as_str()));
        }
        for rules in self.rule_lists().into_iter().filter_map(Value::as_array_mut) {
            rules.retain(|rule| !rule.is_object() || rule["type"] == "editdisplay");
        }
        Ok(())
    }

    /// The places that can hold regex rules.
    pub(super) fn rule_lists(&mut self) -> Vec<&mut Value> {
        let mut lists = settings_lists(&mut self.root);
        lists.extend(self.preset.as_mut().and_then(|preset| preset.get_mut("regex")));
        lists.extend(character_lists(&mut self.character));
        lists
    }

    /// Whether a script of the character or of a module kept here can read a greeting the conversation does not show.
    fn reads_greetings(&self) -> bool {
        let modules = self.root["modules"].as_array().into_iter().flatten().map(|module| &module["trigger"]);
        std::iter::once(&self.character["triggerscript"]).chain(modules)
            .flat_map(|triggers| triggers.as_array().into_iter().flatten())
            .flat_map(|trigger| trigger["effect"].as_array().into_iter().flatten())
            .any(|effect| effect["code"].as_str().is_some_and(|code| code.contains("getCharacterFirstMessage")))
    }

    fn keep_selected_modules(&mut self) -> Result<(), DisplayReadError> {
        let budget = Budget::new(risunest_ir::Limits {
            max_owned_bytes: 64 << 20, max_json_bytes: 64 << 20, max_text_units: 16 << 20, max_values: 1 << 20, max_depth: 128, max_work: 1 << 31,
        }, Arc::default())?;
        // Only what the selection compares, so a large module costs nothing here.
        let names = |record: &Value, names: &[&str]| -> Value {
            names.iter().filter_map(|name| Some(((*name).to_owned(), record.get(name)?.clone()))).collect::<serde_json::Map<_, _>>().into()
        };
        let mut root = names(&self.root, &["enabledModules", "moduleIntergration"]);
        for (list, kept) in [("modules", &["id", "namespace"][..]), ("personas", &["id"])] {
            root[list] = self.root[list].as_array().into_iter().flatten()
                .map(|record| if record.is_object() { names(record, kept) } else if record.is_null() { Value::Null } else { false.into() }).collect();
        }
        let root = record(&root, &budget)?;
        let preset = self.preset.as_ref().map(|preset| record(&names(preset, &["moduleIntergration"]), &budget)).transpose()?;
        let settings = Settings::derive(Root::new(&root)?, preset.as_ref().map(Preset::new).transpose()?, &budget)?;
        let (character, conversation) = (record(&names(&self.character, &["modules"]), &budget)?, record(&names(&self.conversation, &["modules", "bindedPersona"]), &budget)?);
        let sources = ModuleSources::for_conversation(&root, &character, &conversation, &budget)?;
        let selected = select_conversation_modules_with_integration(&sources, settings.get("moduleIntergration", &budget)?, &budget)?;
        let stored = root.get(b"modules", &budget)?.map(risunest_ir::Value::stored_list).unwrap_or_default();
        let mut keep = stored.iter().map(|module| selected.iter().any(|selected| std::ptr::eq(*selected, module)));
        if let Some(modules) = self.root.get_mut("modules").and_then(Value::as_array_mut) { modules.retain(|_| keep.next().unwrap_or(true)); }
        let stored = root.get(b"personas", &budget)?.map(risunest_ir::Value::stored_list).unwrap_or_default();
        for (persona, stored) in self.root.get_mut("personas").and_then(Value::as_array_mut).into_iter().flatten().zip(stored) {
            // Only the module of the persona that the conversation is bound to joins the selected ones.
            if sources.bound_persona.is_some_and(|bound| std::ptr::eq(bound, stored)) { continue; }
            if let Some(rules) = persona.get_mut("embeddedModule").and_then(|module| module.get_mut("regex")) { *rules = Value::Array(Vec::new()); }
        }
        Ok(())
    }
}
