use super::rng::SharedRng;
use super::scripts::SharedText;
use risunest_ir::stage::{Effect, HostReply, LoreOutput, LoreSelector, StageError, Step, TokenCounter};
use risunest_ir::{Budget, OwnedVec, Text, Value};
use risunest_lorebook::selector::{LoreInput, LorePolicy, LoreSelection};
use risunest_prompt::machine::PromptInput;
use risunest_records::{modules::{module_lorebooks, SelectedModules}, preset::Preset, root::{copy, Root}, settings::Settings};
use risunest_regex::engine::JsPatternEngine;
use std::borrow::Cow;

pub(super) struct CapturedLore { input: Option<LoreInput> }

impl CapturedLore {
    pub(super) fn bearing(&self) -> bool { self.input.is_some() }

    /// The index of the oldest of `total` messages that a scan can read, or `total` when nothing scans.
    pub(super) fn start(&self, total: usize, budget: &Budget) -> Result<usize, StageError> {
        let Some(input) = &self.input else { return Ok(total) };
        crate::native_script::lore_start(input, total, budget).map_err(|_| StageError::Invalid("lore-history".into()))
    }
}

pub(super) fn capture(input: &PromptInput, modules: &SelectedModules, budget: &Budget) -> Result<CapturedLore, StageError> {
    let selected = modules.records().iter().collect::<Vec<_>>();
    let mut bearing = !module_lorebooks(&selected, budget)?.is_empty();
    for list in [input.character.get(b"globalLore", budget)?, input.conversation.get(b"localLore", budget)?] {
        bearing |= list.is_some_and(|value| !value.stored_list().is_empty());
    }
    if !bearing { return Ok(CapturedLore { input: None }); }
    let settings = Settings::derive(Root::new(&input.root)?, input.preset.as_ref().map(Preset::new).transpose()?, budget)?;
    let mut root = copy(&input.root, budget)?;
    for name in ["templateDefaultVariables"] {
        let value = settings.get(name, budget)?.map(|value| copy(value, budget)).transpose()?.unwrap_or(Value::Undefined);
        root.define(Text::from_str(name, budget)?, value, budget)?;
    }
    // Only the discarded match log uses speaker names. Lore keys match message data.
    let mut characters = OwnedVec::new(budget)?;
    characters.push(copy(&input.character, budget)?)?;
    root.define(Text::from_str("characters", budget)?, Value::Array(characters), budget)?;
    let mut lore = LoreInput::from_records_with_modules(&root, &input.character, &input.conversation, modules, budget)?;
    lore.history_start = input.history_start.unwrap_or_default();
    Ok(CapturedLore { input: Some(lore) })
}

struct Selection<C> { selector: Option<LoreSelection<SharedText, C, JsPatternEngine, SharedRng>> }
impl<C: TokenCounter> LoreSelector for Selection<C> {
    fn apply_preparation_effect(&mut self, effect: &Effect, budget: &Budget) -> Result<(), StageError> {
        if let Some(selector) = &mut self.selector { selector.apply_preparation_effect(effect, budget)?; }
        Ok(())
    }
    fn select(&mut self, budget: &Budget) -> Result<Step<LoreOutput>, StageError> {
        match self.selector.as_mut() {
            Some(selector) => selector.select(budget),
            None => Ok(Step::Done(LoreOutput { fragments: Vec::new(), effects: Vec::new(), match_log: Vec::new() })),
        }
    }
    fn resume(&mut self, reply: HostReply, budget: &Budget) -> Result<Step<LoreOutput>, StageError> {
        match self.selector.as_mut() {
            Some(selector) => selector.resume(reply, budget),
            None => Err(StageError::Invalid(Cow::Borrowed("resume"))),
        }
    }
    fn take_effects(&mut self) -> Vec<Effect> { self.selector.as_mut().map_or_else(Vec::new, LoreSelection::take_effects) }
}

pub(super) fn stage<C: TokenCounter + Send + 'static>(capture: CapturedLore, text: SharedText, counter: C, rng: SharedRng)
    -> Box<dyn LoreSelector + Send> {
    let selector = capture.input.map(|input| LoreSelection::with_policy(input, text, counter,
        JsPatternEngine::default(), rng, LorePolicy::Owned));
    Box::new(Selection { selector })
}
