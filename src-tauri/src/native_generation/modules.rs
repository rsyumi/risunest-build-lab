use super::lua_admission::ModuleLua;
use risunest_ir::{Budget, OwnedVec, Text, Value, stage::StageError};
use risunest_prompt::{machine::{admit_selected_modules, PromptInput}, notes::calls_trigger};
use risunest_records::{modules::{ModuleSources, SelectedModules}, preset::Preset, root::Root, settings::Settings};

pub(crate) struct Evaluation {
    pub(super) input: PromptInput,
    pub(super) modules: SelectedModules,
    pub(super) module_lua: OwnedVec<(Text, bool)>,
    pub(super) embedded_module_lua: OwnedVec<(Text, bool)>,
    pub(super) module_start: bool,
    pub(super) module_request: bool,
    pub(super) module_output: bool,
    /// Whether the reply can reach triggers of the card and the modules outside its own mode.
    pub(super) output_calls: bool,
    pub(super) output_tokens: Option<super::prepare::Tokens>,
    pub(super) output_trigger_calls: super::triggers::OutputCalls,
    pub(super) module_manual_targets: OwnedVec<Text>,
    pub(super) dynamic_assets: bool,
}

impl Evaluation {
    pub(super) fn capture(input: PromptInput, budget: &Budget) -> Result<Self, StageError> {
        let settings = Settings::derive(Root::new(&input.root)?, input.preset.as_ref().map(Preset::new).transpose()?, budget)?;
        let sources = ModuleSources::for_conversation(&input.root, &input.character, &input.conversation, budget)?;
        let modules = SelectedModules::capture(&sources, settings.get("moduleIntergration", budget)?, budget)?;
        let triggers = admit_selected_modules(&modules, budget)?;
        let card = input.character.get(b"triggerscript", budget)?.map_or(&[][..], Value::stored_list);
        let output_calls = triggers.output_calls || calls_trigger(card, "output", budget)?;
        Ok(Self { input, modules, module_lua: triggers.lua, embedded_module_lua: triggers.embedded_lua, module_start: triggers.declarative_start,
            module_request: triggers.declarative_request, module_output: triggers.declarative_output, output_calls,
            module_manual_targets: triggers.manual_targets, dynamic_assets: false, output_tokens: None,
            output_trigger_calls: Default::default() })
    }

    pub(super) fn lua(&self) -> ModuleLua<'_> {
        ModuleLua { listeners: self.module_lua.as_slice(), embedded: self.embedded_module_lua.as_slice() }
    }

    /// Whether the output triggers read the modules' own.
    pub(super) fn output_modules(&self) -> bool { !self.lua().is_empty() || self.module_output || self.output_calls }

    /// Whether the output triggers can run a script.
    pub(super) fn output_lua(&self, character: &serde_json::Value) -> bool {
        !self.lua().is_empty() || super::lua_admission::output_runs_lua(character)
            || self.output_calls && super::lua_admission::has_lua(character)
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
