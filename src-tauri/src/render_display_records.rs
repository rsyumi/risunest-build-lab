//! The fields of the stored records the display engines name. A display reads these alone, so an engine that names one
//! more adds it here.

use super::{DisplayReadError, DisplayTarget};
use crate::persistent_store::{named_fields::FieldRecord, PersistentStore};
use risunest_records::preset::{protection_flag, MIRRORS};
use serde_json::Value;

/// The root fields read outside the preset settings.
pub(crate) const ROOT_FIELDS: [&str; 18] = ["username", "personaPrompt", "personas", "selectedPersona", "globalChatVariables",
    "jailbreakToggle", "language", "customModels", "authorNotePresets", "modules", "enabledModules", "dynamicAssets",
    "dynamicAssetsEditDisplay", "legacyMediaFindings", "assetMaxDifference", "loreBookDepth", "loreBookToken", "protectedPresetValues"];
/// The settings a preset replaces, by their root names.
pub(crate) const PRESET_SETTINGS: [&str; 12] = ["mainPrompt", "jailbreak", "globalNote", "maxContext", "aiModel", "subModel",
    "promptTemplate", "templateDefaultVariables", "moduleIntergration", "customFlags", "enableCustomFlags", "presetRegex"];
pub(crate) const CHARACTER_FIELDS: [&str; 24] = ["type", "chaId", "name", "nickname", "personality", "desc", "scenario",
    "exampleMessage", "firstMessage", "alternateGreetings", "firstMsgIndex", "defaultVariables", "emotionImages",
    "additionalAssets", "prebuiltAssetCommand", "prebuiltAssetExclude", "globalLore", "loreSettings", "modules",
    "customscript", "triggerscript", "lowLevelAccess", "replaceGlobalNote", "backgroundHTML"];
/// The conversation without its messages and its long-term memory.
pub(crate) const CONVERSATION_FIELDS: [&str; 9] = ["id", "note", "authorNotePreset", "fmIndex", "scriptstate", "GLGlobalVariables",
    "modules", "bindedPersona", "localLore"];

/// The named fields of a display's records at one revision.
pub(super) struct StoredFields {
    pub(super) root: Value,
    pub(super) preset: Option<Value>,
    pub(super) character: Value,
    pub(super) conversation: Value,
    pub(super) total: usize,
}

impl StoredFields {
    pub(super) fn read(store: &PersistentStore, target: &DisplayTarget<'_>, lease: Option<&str>) -> Result<Self, DisplayReadError> {
        let fields = |record, names: &[&str], missing| -> Result<Value, DisplayReadError> {
            Ok(Value::Object(store.read_named_fields(record, names, lease)?.ok_or(DisplayReadError::Missing(missing))?))
        };
        let preset = target.preset_id.map(|id| {
            let names: Vec<_> = MIRRORS.iter().filter(|(setting, _)| PRESET_SETTINGS.contains(setting)).map(|(_, field)| *field).collect();
            fields(FieldRecord::Preset(id), &names, "preset")
        }).transpose()?;
        // A setting the preset leaves out or a flag protects keeps its root value.
        let root: Vec<_> = ROOT_FIELDS.into_iter().chain(PRESET_SETTINGS)
            .chain(PRESET_SETTINGS.into_iter().filter_map(protection_flag)).collect();
        let root = fields(FieldRecord::Root, &root, "root")?;
        let character = fields(FieldRecord::Character(target.character_id), &CHARACTER_FIELDS, "character")?;
        let conversation = store.read_conversation_selection(target.character_id, target.conversation_id,
            &CONVERSATION_FIELDS.map(String::from), &[], lease)?.ok_or(DisplayReadError::Missing("conversation"))?;
        Ok(Self { root, preset, character, conversation: Value::Object(conversation.fields),
            total: usize::try_from(conversation.total_messages).map_err(|_| DisplayReadError::Missing("length"))? })
    }
}
