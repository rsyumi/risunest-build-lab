//! The stored regex scripts of a chat-screen script run as `processScriptFull` gathers them, and the emotion images its
//! `@@emo` rules look up. The input stage and the display regex pass read the scripts here; the send route reads its
//! module scripts and emotion images here.

use crate::asset_lists::{AssetLists, AssetOwner, AssetSource};
use risunest_ir::stage::StageError;
use risunest_ir::{Budget, Text, Value as Ir};
use risunest_prompt::machine::PromptInput;
use risunest_records::modules::{ModuleSources, SelectedModules};
use risunest_records::root::{is_text, Root};
use risunest_records::{preset::Preset, settings::Settings};
use risunest_regex::script::CustomScript;

/// The modules `getModules()` selects for the conversation.
pub(crate) fn selected_modules(input: &PromptInput, budget: &Budget) -> Result<SelectedModules, StageError> {
    let settings = Settings::derive(Root::new(&input.root)?, input.preset.as_ref().map(Preset::new).transpose()?, budget)?;
    let sources = ModuleSources::for_conversation(&input.root, &input.character, &input.conversation, budget)?;
    SelectedModules::capture(&sources, settings.get("moduleIntergration", budget)?, budget)
}

/// `getModuleRegexScripts()`: each selected module's `regex` entries in module order.
pub(crate) fn module_scripts<'a>(modules: &'a SelectedModules, budget: &Budget) -> Result<Vec<&'a Ir>, StageError> {
    let mut records = Vec::new();
    for module in modules.records() {
        if let Some(list) = module.get(b"regex", budget)? { records.extend(list.stored_list().iter()); }
    }
    Ok(records)
}

/// `presetRegex`, the character's scripts and the module scripts in that order, or only the character's scripts when
/// the start excludes regex.
pub(crate) fn stored_scripts(input: &PromptInput, modules: &SelectedModules, regex_excluded: bool, budget: &Budget)
    -> Result<Vec<CustomScript>, StageError> {
    let settings = Settings::derive(Root::new(&input.root)?, input.preset.as_ref().map(Preset::new).transpose()?, budget)?;
    let mut records = Vec::new();
    if !regex_excluded {
        if let Some(list) = settings.get("presetRegex", budget)? { records.extend(list.stored_list().iter()); }
    }
    if let Some(list) = input.character.get(b"customscript", budget)? { records.extend(list.stored_list().iter()); }
    if !regex_excluded { records.extend(module_scripts(modules, budget)?); }
    records.into_iter().map(|record| CustomScript::from_value(record, budget)).collect()
}

/// `(name, image)` of each `char.emotionImages` entry `@@emo` can match, or `None` for a simple character.
pub(crate) fn emotion_images(character: &Ir, budget: &Budget) -> Result<Option<Vec<(Text, Text)>>, StageError> {
    if is_text(character.get(b"type", budget)?, "simple") { return Ok(None); }
    let Some(images) = character.get(b"emotionImages", budget)?.and_then(Ir::array) else { return Ok(None) };
    let mut emotions = Vec::new();
    for image in images {
        if let Some([Ir::Text(name), Ir::Text(path), ..]) = image.array() {
            emotions.push((name.copy(budget)?, path.copy(budget)?));
        }
    }
    Ok(Some(emotions))
}

/// As [`emotion_images`], but of a list the record only refers to just the images the `@@emo` scripts name.
pub(crate) fn named_emotions(character: &Ir, scripts: &[CustomScript], lists: Option<&AssetLists>, budget: &Budget)
    -> Result<Option<Vec<(Text, Text)>>, StageError> {
    let images = character.get(b"emotionImages", budget)?;
    if AssetOwner::of(images, budget)?.is_none() || is_text(character.get(b"type", budget)?, "simple") { return emotion_images(character, budget); }
    let mut emotions = Vec::new();
    for script in scripts {
        if !script.replacement.units().take(6).eq("@@emo ".encode_utf16()) { continue; }
        let Some(source) = AssetSource::of(images, budget)? else { break };
        let name = script.replacement.slice(6, script.replacement.len_units(), budget)?.trim(budget)?;
        if let Some(path) = source.list(lists)?.image(&name, budget)? { emotions.push((name, path)); }
    }
    Ok(Some(emotions))
}
