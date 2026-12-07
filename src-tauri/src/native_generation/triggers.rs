//! Start and buffered output triggers through the native runner over the send's records.

use super::cbs::{HostCapture, ScopedText};
use super::rng::{RunEntropy, SharedRng};
use risunest_ir::rng::OsEntropy;
use risunest_ir::stage::{
    Effect, HostReply, HostRequest, StageError, Step, TokenCounter, TokenInput, TriggerCbsVariables, TriggerMode,
    TriggerOutput, TriggerRequest, TriggerRunner,
};
use risunest_ir::{Budget, OwnedVec, Text, Value};
use risunest_prompt::{machine::PromptInput, response::OutputTriggers};
use risunest_records::{modules::SelectedModules, preset::Preset, root::{copy, Root}, settings::Settings};
use risunest_regex::engine::JsPatternEngine;
use risunest_triggers::input::{RandomIds, TriggerInput};
use risunest_triggers::runner::{self, Dependencies, TriggerRun};
use std::borrow::Cow;

// The request the prompt machine runs the start trigger with.
fn start() -> TriggerRequest {
    TriggerRequest { mode: TriggerMode::Start, display: None, manual_name: None, display_mode: false, temp_vars: None,
        trigger_id: None, cbs_variables: TriggerCbsVariables::TriggerScope }
}

/// What the run reads: the character and conversation as the machine holds them, the triggers of the modules the
/// effective `moduleIntergration` selects, the effective `templateDefaultVariables`, and stored author-note presets.
fn trigger_root(input: &PromptInput, budget: &Budget) -> Result<Value, StageError> {
    let preset = input.preset.as_ref().map(Preset::new).transpose()?;
    let settings = Settings::derive(Root::new(&input.root)?, preset, budget)?;
    let mut root = Value::Object(OwnedVec::new(budget)?);
    if let Some(template) = settings.get("templateDefaultVariables", budget)? {
        root.define(Text::from_str("templateDefaultVariables", budget)?, copy(template, budget)?, budget)?;
    }
    Ok(root)
}

pub(super) fn input(input: &PromptInput, modules: &SelectedModules, budget: &Budget) -> Result<TriggerInput, StageError> {
    let root = trigger_root(input, budget)?;
    let mut triggers = TriggerInput::from_records_with_modules(&root, &input.character, &input.conversation, modules, budget)?;
    triggers.history_start = input.history_start.unwrap_or_default();
    triggers.author_note_binding = risunest_records::author_note::Binding::from_records(&input.root, &input.conversation, budget)?;
    Ok(triggers)
}

pub(super) fn has_card_output(character: &serde_json::Value) -> bool {
    super::lua_admission::has_output_trigger(character)
        || super::inputs::array(&character["triggerscript"]).iter().any(|trigger| {
            trigger["type"] == "output" && super::inputs::array(&trigger["effect"]).first()
                .is_some_and(|first| first["type"] != "triggerlua")
        })
}

fn output_character(character: &Value, lua: bool, budget: &Budget) -> Result<Value, StageError> {
    let mut card = copy(character, budget)?;
    let mut output = OwnedVec::new(budget)?;
    if let Some(triggers) = character.get(b"triggerscript", budget)?.and_then(Value::array) {
        for trigger in triggers {
            let Some(first) = trigger.get(b"effect", budget)?.and_then(Value::array).and_then(|effects| effects.first()) else { continue };
            let selected = if risunest_records::root::is_text(first.get(b"type", budget)?, "triggerlua") {
                lua
            } else {
                risunest_records::root::is_text(trigger.get(b"type", budget)?, "output")
            };
            if selected {
                output.push(copy(trigger, budget)?)?;
            }
        }
    }
    card.define(Text::from_str("triggerscript", budget)?, Value::Array(output), budget)?;
    Ok(card)
}

fn output() -> TriggerRequest {
    TriggerRequest { mode: TriggerMode::Output, ..start() }
}

pub(super) struct BufferedOutput {
    input: PromptInput,
    modules: Option<SelectedModules>,
    host: Option<HostCapture>,
    runtime: RunEntropy,
    lua: bool,
}

impl BufferedOutput {
    pub(super) fn capture(input: &PromptInput, modules: Option<SelectedModules>, host: Option<&HostCapture>, runtime: RunEntropy,
        lua: bool, budget: &Budget) -> Result<Self, StageError> {
        Ok(Self { input: PromptInput {
            root: copy(&input.root, budget)?,
            preset: input.preset.as_ref().map(|preset| copy(preset, budget)).transpose()?,
            character: output_character(&input.character, lua, budget)?,
            conversation: Value::Undefined,
            history_start: input.history_start,
            history_ended_at_all_before: input.history_ended_at_all_before,
            continue_instruction: input.continue_instruction,
        }, modules, host: host.cloned(), runtime, lua })
    }

    pub(super) fn admit_selected(input: &PromptInput, modules: Option<&SelectedModules>, host: Option<&HostCapture>, lua: bool,
        budget: &Budget) -> Result<(), StageError> {
        let character = output_character(&input.character, lua, budget)?;
        let trigger = output_input(input, &character, &input.conversation, modules, budget)?;
        runner::admit_buffered_output(&trigger, &output(), &mut JsPatternEngine::default(), lua, budget).map_err(route_error)?;
        for list in &trigger.lists {
            super::cbs::admit_output_trigger_sources(input, host, &list.triggers, budget).map_err(route_error)?;
        }
        Ok(())
    }
}

fn output_input(input: &PromptInput, card: &Value, conversation: &Value, modules: Option<&SelectedModules>, budget: &Budget)
    -> Result<TriggerInput, StageError> {
    let root = trigger_root(input, budget)?;
    let mut triggers = match modules {
        Some(modules) => TriggerInput::from_records_with_modules(&root, card, conversation, modules, budget)?,
        None => TriggerInput::from_card_records(&root, card, conversation, budget)?,
    };
    triggers.history_start = input.history_start.unwrap_or_default();
    triggers.author_note_binding = risunest_records::author_note::Binding::from_records(&input.root, conversation, budget)?;
    Ok(triggers)
}

impl OutputTriggers for BufferedOutput {
    fn admit(&mut self, _: &Value, conversation: &Value, module_triggers: &[Value], budget: &Budget) -> Result<(), StageError> {
        if self.modules.is_none() && !module_triggers.is_empty() { return Err(StageError::Unsupported(Cow::Borrowed("modules"))); }
        let trigger = output_input(&self.input, &self.input.character, conversation, self.modules.as_ref(), budget)?;
        runner::admit_buffered_output(&trigger, &output(), &mut JsPatternEngine::default(), self.lua, budget).map_err(route_error)
    }

    fn runner(&mut self, conversation: &Value, budget: &Budget) -> Result<Box<dyn TriggerRunner + Send>, StageError> {
        self.input.conversation = copy(conversation, budget)?;
        let trigger = output_input(&self.input, &self.input.character, conversation, self.modules.as_ref(), budget)?;
        let text = super::cbs::scoped_processor(&self.input, budget, self.runtime.rng.clone(),
            self.runtime.clock.clone(), self.host.as_ref())?;
        let run = TriggerRun::new(trigger, text, NoOutputTokens, JsPatternEngine::default(), self.runtime.rng.clone(), RandomIds(OsEntropy))
            .for_buffered_output(self.input.history_start.is_none());
        let run = if self.lua { run.with_lua() } else { run };
        Ok(Box::new(run))
    }
}

struct NoOutputTokens;

impl TokenCounter for NoOutputTokens {
    fn count(&mut self, _: TokenInput<'_>, _: &Budget) -> Result<Step<u32>, StageError> {
        Err(StageError::Unsupported(Cow::Borrowed("triggers")))
    }

    fn resume(&mut self, _: HostReply, _: &Budget) -> Result<Step<u32>, StageError> {
        Err(StageError::Invalid(Cow::Borrowed("resume")))
    }
}

/// Whether the run counts tokens: a reachable `v2Tokenize` branches on its count and a system prompt adds one, so the
/// admission that reserves the send counts exactly. A decline the stored triggers decide is the send's decline.
pub(super) fn reaches_counts(input: &TriggerInput, budget: &Budget) -> Result<bool, StageError> {
    runner::reaches_counts(input, &start(), budget).map_err(route_error)
}

/// The declines the machine's admission of the start trigger gives before the run, with the dependencies [`stage`]
/// wires: Lua, and no search or model host.
pub(super) fn admit_start(input: &TriggerInput, budget: &Budget) -> Result<(), StageError> {
    runner::admit(input, &start(), Dependencies { lua: true, ..Dependencies::default() }, budget).map_err(route_error)
}

/// The start trigger stage: CBS through the prompt's snapshot under the trigger's variables, `Math.random()` from the
/// prompt's draws, the route's token counts, and appended message IDs from operating-system entropy, as TS draws them
/// with `v4()`. The route answers no model or embedding request, so a run that can reach a low-level model call or a
/// similarity search declines before it starts. A `triggerlua` effect asks the owner for its Lua call. A run that sets
/// `stopSending` ends the send with its writes stored. `probe` is the admission's run, whose Lua calls run nothing.
pub(super) fn stage<C: TokenCounter + Send + 'static>(input: TriggerInput, text: ScopedText, counter: C, rng: SharedRng,
    probe: bool) -> Box<dyn TriggerRunner + Send> {
    let run = TriggerRun::new(input, text, counter, JsPatternEngine::default(), rng, RandomIds(OsEntropy)).with_lua();
    Box::new(StartTrigger { run, probe, lua: false })
}

/// The runner with its declines named as route refusals. The runner counts a Lua request as a write, so a decline after
/// one fails the run under the decline's name; the probe's Lua replies ran nothing, so there it stays the decline.
struct StartTrigger<R> { run: R, probe: bool, lua: bool }
impl<R> StartTrigger<R> {
    fn settle(&mut self, step: Result<Step<TriggerOutput>, StageError>) -> Result<Step<TriggerOutput>, StageError> {
        match step {
            Ok(Step::NeedsHost(request)) => {
                self.lua |= matches!(request, HostRequest::Lua { .. });
                Ok(Step::NeedsHost(request))
            }
            Err(StageError::Invalid(name)) if self.probe && self.lua => Err(route_error(StageError::Unsupported(name))),
            step => step.map_err(route_error),
        }
    }
}
impl<R: TriggerRunner> TriggerRunner for StartTrigger<R> {
    fn run(&mut self, request: TriggerRequest, budget: &Budget) -> Result<Step<TriggerOutput>, StageError> {
        let step = self.run.run(request, budget);
        self.settle(step)
    }
    fn resume(&mut self, reply: HostReply, budget: &Budget) -> Result<Step<TriggerOutput>, StageError> {
        let step = self.run.resume(reply, budget);
        self.settle(step)
    }
    fn admit(&self, request: &TriggerRequest, budget: &Budget) -> Result<(), StageError> {
        self.run.admit(request, budget).map_err(route_error)
    }
    fn apply(&mut self, effect: &Effect, budget: &Budget) -> Result<(), StageError> {
        self.run.apply(effect, budget).map_err(route_error)
    }
    fn take_effects(&mut self) -> Vec<Effect> { self.run.take_effects() }
}

// A CBS refusal of the scoped processor, a tokenizer guard and a failure of the Lua host keep their names; any other
// effect, condition or regular expression the stage does not run is `triggers`. More `Math.random()` draws than an admission records is
// `cbs.random-draws`, as in the prompt's CBS.
fn route_error(error: StageError) -> StageError {
    match error {
        StageError::Limit(name) if name == "cbs-draws" => StageError::Unsupported(Cow::Borrowed("cbs.random-draws")),
        StageError::Unsupported(name) if name.starts_with("cbs") || name.starts_with("tokenizer-") || name.starts_with("lua-host") =>
            StageError::Unsupported(name),
        StageError::Unsupported(_) => StageError::Unsupported(Cow::Borrowed("triggers")),
        error => error,
    }
}
