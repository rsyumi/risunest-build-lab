use super::lua_admission::ModuleLua;
use risunest_ir::{Budget, OwnedVec, Text, Value, stage::StageError};
use risunest_prompt::machine::{admit_selected_modules, PromptInput};
use risunest_records::{modules::{ModuleSources, SelectedModules}, preset::Preset, root::Root, settings::Settings};

pub(crate) struct Evaluation {
    pub(super) input: PromptInput,
    pub(super) modules: SelectedModules,
    pub(super) module_lua: OwnedVec<(Text, bool)>,
    pub(super) embedded_module_lua: OwnedVec<(Text, bool)>,
    pub(super) module_start: bool,
    pub(super) module_request: bool,
    pub(super) module_output: bool,
    pub(super) output_tokens: Option<super::prepare::Tokens>,
    pub(super) module_manual_targets: OwnedVec<Text>,
    pub(super) dynamic_assets: bool,
}

impl Evaluation {
    pub(super) fn capture(input: PromptInput, budget: &Budget) -> Result<Self, StageError> {
        let settings = Settings::derive(Root::new(&input.root)?, input.preset.as_ref().map(Preset::new).transpose()?, budget)?;
        let sources = ModuleSources::for_conversation(&input.root, &input.character, &input.conversation, budget)?;
        let modules = SelectedModules::capture(&sources, settings.get("moduleIntergration", budget)?, budget)?;
        let triggers = admit_selected_modules(&modules, budget)?;
        Ok(Self { input, modules, module_lua: triggers.lua, embedded_module_lua: triggers.embedded_lua, module_start: triggers.declarative_start,
            module_request: triggers.declarative_request, module_output: triggers.declarative_output,
            module_manual_targets: triggers.manual_targets, dynamic_assets: false, output_tokens: None })
    }

    pub(super) fn lua(&self) -> ModuleLua<'_> {
        ModuleLua { listeners: self.module_lua.as_slice(), embedded: self.embedded_module_lua.as_slice() }
    }
}

pub(super) fn copy_triggers(modules: &SelectedModules, budget: &Budget) -> Result<Vec<Value>, StageError> {
    let mut triggers = Vec::new();
    for module in modules.records() {
        for trigger in module.get(b"trigger", budget)?.map_or(&[][..], Value::stored_list) {
            triggers.push(risunest_records::root::copy(trigger, budget)?);
        }
    }
    Ok(triggers)
}
