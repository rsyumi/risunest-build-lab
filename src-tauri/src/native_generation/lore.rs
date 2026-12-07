use super::rng::SharedRng;
use super::scripts::SharedText;
use risunest_ir::stage::{Effect, HostReply, LoreOutput, LoreSelector, StageError, Step, TokenCounter};
use risunest_ir::{Budget, OwnedVec, Text, Value};
use risunest_lorebook::selector::{LoreFailureSite, LoreInput, LorePolicy, LoreSelection};
use risunest_prompt::machine::PromptInput;
use risunest_records::{modules::{module_lorebooks, SelectedModules, strict_equals}, preset::Preset, root::{copy, Root}, settings::Settings};
use risunest_regex::engine::JsPatternEngine;
use std::borrow::Cow;
use std::sync::{Arc, Mutex, PoisonError};

pub(super) struct CapturedLore { input: Option<LoreInput> }

impl CapturedLore { pub(super) fn bearing(&self) -> bool { self.input.is_some() } }

pub(super) fn capture(input: &PromptInput, modules: &SelectedModules, budget: &Budget) -> Result<CapturedLore, StageError> {
    let settings = Settings::derive(Root::new(&input.root)?, input.preset.as_ref().map(Preset::new).transpose()?, budget)?;
    let mut root = copy(&input.root, budget)?;
    for name in ["templateDefaultVariables"] {
        let value = settings.get(name, budget)?.map(|value| copy(value, budget)).transpose()?.unwrap_or(Value::Undefined);
        root.define(Text::from_str(name, budget)?, value, budget)?;
    }
    let selected = modules.records().iter().collect::<Vec<_>>();
    let mut bearing = !module_lorebooks(&selected, budget)?.is_empty();
    for list in [input.character.get(b"globalLore", budget)?, input.conversation.get(b"localLore", budget)?] {
        bearing |= list.is_some_and(|value| !value.stored_list().is_empty());
    }
    let input = if bearing {
        // The stored root has no character library; the selected card is the captured speaker lookup.
        let id = input.character.get(b"chaId", budget)?;
        for message in input.conversation.get(b"message", budget)?.and_then(Value::array).unwrap_or_default() {
            let named = message.get(b"name", budget)?.is_some_and(|name| !matches!(name, Value::Undefined | Value::Null));
            if let Some(saying) = message.get(b"saying", budget)?.filter(|saying| saying.truthy()) {
                if !named && !id.is_some_and(|id| strict_equals(id, saying)) {
                    return Err(StageError::Unsupported(Cow::Borrowed("historySpeakerLookup")));
                }
            }
        }
        let mut characters = OwnedVec::new(budget)?;
        characters.push(copy(&input.character, budget)?)?;
        root.define(Text::from_str("characters", budget)?, Value::Array(characters), budget)?;
        let mut lore = LoreInput::from_records_with_modules(&root, &input.character, &input.conversation, modules, budget)?;
        lore.history_start = input.history_start.unwrap_or_default();
        Some(lore)
    } else { None };
    Ok(CapturedLore { input })
}

#[derive(Clone, Default)]
pub(super) struct LoreFailureTrace(Arc<Mutex<Option<LoreFailureSite>>>);
impl LoreFailureTrace {
    pub(super) fn site(&self) -> Option<LoreFailureSite> { *self.0.lock().unwrap_or_else(PoisonError::into_inner) }
}

struct Selection<C> { selector: Option<LoreSelection<SharedText, C, JsPatternEngine, SharedRng>>, failure: LoreFailureTrace }
impl<C: TokenCounter> Selection<C> {
    fn result(&self, result: Result<Step<LoreOutput>, StageError>) -> Result<Step<LoreOutput>, StageError> {
        if result.is_err() {
            let mut site = self.failure.0.lock().unwrap_or_else(PoisonError::into_inner);
            if site.is_none() { *site = self.selector.as_ref().and_then(LoreSelection::failure_site); }
        }
        result.map_err(|error| match error {
            StageError::Limit(ref name) if name == "cbs-draws" => StageError::Unsupported(Cow::Borrowed("cbs.random-draws")),
            error => error,
        })
    }
}
impl<C: TokenCounter> LoreSelector for Selection<C> {
    fn apply_preparation_effect(&mut self, effect: &Effect, budget: &Budget) -> Result<(), StageError> {
        if let Some(selector) = &mut self.selector { selector.apply_preparation_effect(effect, budget)?; }
        Ok(())
    }
    fn select(&mut self, budget: &Budget) -> Result<Step<LoreOutput>, StageError> {
        let result = match self.selector.as_mut() {
            Some(selector) => selector.select(budget),
            None => Ok(Step::Done(LoreOutput { fragments: Vec::new(), effects: Vec::new(), match_log: Vec::new() })),
        };
        self.result(result)
    }
    fn resume(&mut self, reply: HostReply, budget: &Budget) -> Result<Step<LoreOutput>, StageError> {
        let result = match self.selector.as_mut() {
            Some(selector) => selector.resume(reply, budget),
            None => Err(StageError::Invalid(Cow::Borrowed("resume"))),
        };
        self.result(result)
    }
    fn take_effects(&mut self) -> Vec<Effect> { self.selector.as_mut().map_or_else(Vec::new, LoreSelection::take_effects) }
}

pub(super) fn stage<C: TokenCounter + Send + 'static>(capture: CapturedLore, text: SharedText, counter: C, rng: SharedRng,
    failure: LoreFailureTrace) -> Box<dyn LoreSelector + Send> {
    let selector = capture.input.map(|input| LoreSelection::with_policy(input, text, counter,
        JsPatternEngine::default(), rng, LorePolicy::Owned));
    Box::new(Selection { selector, failure })
}
