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

impl CapturedLore { pub(super) fn bearing(&self) -> bool { self.input.is_some() } }

/// Whether the send selects lore, refusing a stored message the selection cannot name: `rows` are the stored
/// messages of `input`'s conversation and `character` its stored character.
pub(super) fn admit(input: &PromptInput, modules: &SelectedModules, rows: &[serde_json::Value], character: &serde_json::Value,
    budget: &Budget) -> Result<bool, StageError> {
    let selected = modules.records().iter().collect::<Vec<_>>();
    let mut bearing = !module_lorebooks(&selected, budget)?.is_empty();
    for list in [input.character.get(b"globalLore", budget)?, input.conversation.get(b"localLore", budget)?] {
        bearing |= list.is_some_and(|value| !value.stored_list().is_empty());
    }
    if !bearing { return Ok(false); }
    // The stored root has no character library; the selected card is the captured speaker lookup. A message named by
    // its `saying` alone needs it, unless `saying` is the card's own `chaId` (`===`).
    let id = character.get("chaId");
    for message in rows {
        let named = message.get("name").is_some_and(|name| !name.is_null());
        let saying = &message["saying"];
        if !named && super::inputs::truth(saying) && !id.is_some_and(|id| strict_equals(id, saying)) {
            return Err(StageError::Unsupported(Cow::Borrowed("historySpeakerLookup")));
        }
    }
    Ok(true)
}

// `===` between two stored values: objects and arrays are distinct records here, so never equal.
fn strict_equals(left: &serde_json::Value, right: &serde_json::Value) -> bool {
    use serde_json::Value as Json;
    match (left, right) {
        (Json::Null, Json::Null) => true,
        (Json::Bool(left), Json::Bool(right)) => left == right,
        (Json::Number(left), Json::Number(right)) => left.as_f64() == right.as_f64(),
        (Json::String(left), Json::String(right)) => left == right,
        _ => false,
    }
}

pub(super) fn capture(input: &PromptInput, modules: &SelectedModules, rows: &[serde_json::Value], character: &serde_json::Value,
    budget: &Budget) -> Result<CapturedLore, StageError> {
    let settings = Settings::derive(Root::new(&input.root)?, input.preset.as_ref().map(Preset::new).transpose()?, budget)?;
    let mut root = copy(&input.root, budget)?;
    for name in ["templateDefaultVariables"] {
        let value = settings.get(name, budget)?.map(|value| copy(value, budget)).transpose()?.unwrap_or(Value::Undefined);
        root.define(Text::from_str(name, budget)?, value, budget)?;
    }
    let input = if admit(input, modules, rows, character, budget)? {
        let mut characters = OwnedVec::new(budget)?;
        characters.push(copy(&input.character, budget)?)?;
        root.define(Text::from_str("characters", budget)?, Value::Array(characters), budget)?;
        let mut lore = LoreInput::from_records_with_modules(&root, &input.character, &input.conversation, modules, budget)?;
        lore.history_start = input.history_start.unwrap_or_default();
        Some(lore)
    } else { None };
    Ok(CapturedLore { input })
}

struct Selection<C> { selector: Option<LoreSelection<SharedText, C, JsPatternEngine, SharedRng>> }
impl<C: TokenCounter> Selection<C> {
    fn result(&self, result: Result<Step<LoreOutput>, StageError>) -> Result<Step<LoreOutput>, StageError> {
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

pub(super) fn stage<C: TokenCounter + Send + 'static>(capture: CapturedLore, text: SharedText, counter: C, rng: SharedRng)
    -> Box<dyn LoreSelector + Send> {
    let selector = capture.input.map(|input| LoreSelection::with_policy(input, text, counter,
        JsPatternEngine::default(), rng, LorePolicy::Owned));
    Box::new(Selection { selector })
}
