use super::rng::SharedRng;
use super::scripts::SharedText;
use super::triggers::LimitedPattern;
use risunest_ir::stage::{Effect, HostReply, LoreOutput, LoreSelector, Pattern, PatternEngine, PatternMatch, StageError, Step, TokenCounter};
use risunest_ir::{Budget, OwnedVec, Text, Value};
use risunest_lorebook::selector::{LoreInput, LorePolicy, LoreSelection};
use risunest_prompt::machine::PromptInput;
use risunest_records::{modules::{module_lorebooks, SelectedModules}, preset::Preset, root::{copy, Root}, settings::Settings};
use risunest_regex::{engine::JsPatternEngine, runner::{OutputLimits, Untold}};
use std::borrow::Cow;
use std::sync::Arc;

/// The patterns of lorebook keys. A key past a native limit matches nothing for the rest of the run, as a script rule
/// past one is left out, and the notice of `limits` tells of it, or else the reply of the run.
pub(crate) struct KeyPatterns { engine: JsPatternEngine, limits: Arc<OutputLimits>, untold: Untold }

impl KeyPatterns {
    pub(crate) fn new(limits: Arc<OutputLimits>) -> Self { Self { engine: JsPatternEngine::default(), limits, untold: Untold::default() } }
    pub(crate) fn with_untold(self, untold: &Untold) -> Self { Self { untold: untold.clone(), ..self } }
}

struct KeyPattern { pattern: Option<LimitedPattern> }

impl Pattern for KeyPattern {
    fn exec_units(&self, input: &[u16], last_index: usize, budget: &Budget) -> Result<Option<PatternMatch>, StageError> {
        let Some(pattern) = &self.pattern else { return Ok(None) };
        match pattern.exec_units(input, last_index, budget) {
            Err(StageError::Limit(name)) if name.starts_with("regex-") => Ok(None),
            result => result,
        }
    }
    fn group_names(&self) -> &[(Text, usize)] { self.pattern.as_ref().map_or(&[], |pattern| pattern.group_names()) }
}

impl PatternEngine for KeyPatterns {
    fn compile(&mut self, source: &Text, flags: &Text, budget: &Budget) -> Result<Box<dyn Pattern + Send>, StageError> {
        let pattern = match self.engine.compile(source, flags, budget) {
            Ok(pattern) => Some(LimitedPattern::new(pattern, source, flags, self.limits.clone(), self.untold.clone())),
            Err(StageError::Unsupported(_)) => { self.limits.tell(&self.untold); None }
            Err(error) => return Err(error),
        };
        Ok(Box::new(KeyPattern { pattern }))
    }
}

pub(super) struct CapturedLore { input: Option<LoreInput> }

impl CapturedLore {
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

struct Selection<C> { selector: Option<LoreSelection<SharedText, C, KeyPatterns, SharedRng>> }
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

pub(super) fn stage<C: TokenCounter + Send + 'static>(capture: CapturedLore, text: SharedText, counter: C, rng: SharedRng,
    limits: Arc<OutputLimits>) -> Box<dyn LoreSelector + Send> {
    let selector = capture.input.map(|input| LoreSelection::with_policy(input, text, counter,
        KeyPatterns::new(limits), rng, LorePolicy::Owned));
    Box::new(Selection { selector })
}
