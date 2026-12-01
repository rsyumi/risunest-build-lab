//! The route's start trigger: `runTrigger(char, 'start')` (`src/ts/process/triggers.ts`) through the native trigger
//! runner over the records the send reads.

use super::cbs::{HostCapture, ScopedText};
use super::rng::SharedRng;
use risunest_ir::rng::OsEntropy;
use risunest_ir::stage::{
    Effect, HostReply, HostRequest, Pattern, PatternEngine, StageError, Step, TokenCounter, TriggerCbsVariables, TriggerMode,
    TriggerOutput, TriggerRequest, TriggerRunner,
};
use risunest_ir::{Budget, OwnedVec, Text, Value};
use risunest_prompt::machine::PromptInput;
use risunest_records::{modules::SelectedModules, preset::Preset, root::{copy, Root}, settings::Settings};
use risunest_regex::engine::JsPatternEngine;
use risunest_triggers::input::{RandomIds, TriggerInput};
use risunest_triggers::runner::{self, TriggerRun};
use std::borrow::Cow;

// The request the prompt machine runs the start trigger with.
fn start() -> TriggerRequest {
    TriggerRequest { mode: TriggerMode::Start, display: None, manual_name: None, display_mode: false, temp_vars: None,
        trigger_id: None, cbs_variables: TriggerCbsVariables::TriggerScope }
}

/// What the run reads: the character and conversation as the machine holds them, the triggers of the modules the
/// effective `moduleIntergration` selects, the effective `templateDefaultVariables`, and stored author-note presets.
/// Case mapping follows the host capture as the CBS stage does.
pub(super) fn input(input: &PromptInput, modules: &SelectedModules, host: Option<&HostCapture>, budget: &Budget)
    -> Result<TriggerInput, StageError> {
    let preset = input.preset.as_ref().map(Preset::new).transpose()?;
    let settings = Settings::derive(Root::new(&input.root)?, preset, budget)?;
    let mut root = Value::Object(OwnedVec::new(budget)?);
    if let Some(template) = settings.get("templateDefaultVariables", budget)? {
        root.define(Text::from_str("templateDefaultVariables", budget)?, copy(template, budget)?, budget)?;
    }
    let mut triggers = TriggerInput::from_records_with_modules(&root, &input.character, &input.conversation, modules, budget)?;
    triggers.author_note_binding = risunest_records::author_note::Binding::from_records(&input.root, &input.conversation, budget)?;
    triggers.tailored_case = host.is_none_or(HostCapture::tailored_case);
    triggers.case_tables = HostCapture::trigger_case_tables(host);
    Ok(triggers)
}

/// Whether the run counts tokens: a reachable `v2Tokenize` branches on its count and a system prompt adds one, so the
/// admission that reserves the send counts exactly. A decline the stored triggers decide is the send's decline.
pub(super) fn reaches_counts(input: &TriggerInput, budget: &Budget) -> Result<bool, StageError> {
    runner::reaches_counts(input, &start(), budget).map_err(route_error)
}

/// The start trigger stage: CBS through the prompt's snapshot under the trigger's variables, `Math.random()` from the
/// prompt's draws, the route's token counts, and appended message IDs from operating-system entropy, as TS draws them
/// with `v4()`. The route answers no model or embedding request, so a run that can reach a low-level model call or a
/// similarity search declines before it starts. A `triggerlua` effect asks the owner for its Lua call. A run that sets
/// `stopSending` ends the send with its writes stored. `probe` is the admission's run, whose Lua calls run nothing.
pub(super) fn stage<C: TokenCounter + Send + 'static>(input: TriggerInput, text: ScopedText, counter: C, rng: SharedRng,
    host: Option<&HostCapture>, probe: bool) -> Box<dyn TriggerRunner + Send> {
    let patterns = Patterns { engine: JsPatternEngine::default(), foreign: host.is_none_or(HostCapture::foreign_regex_unicode) };
    let run = TriggerRun::new(input, text, counter, patterns, rng, RandomIds(OsEntropy)).with_lua();
    Box::new(StartTrigger { run, probe, lua: false })
}

/// `new RegExp(source, flags)` for the regular expression effects. A pattern whose result follows the Unicode version
/// declines when the WebView's RegExp tables are not the Unicode 17 ones the engine reproduces.
struct Patterns { engine: JsPatternEngine, foreign: bool }
impl PatternEngine for Patterns {
    fn compile(&mut self, source: &Text, flags: &Text, budget: &Budget) -> Result<Box<dyn Pattern + Send>, StageError> {
        budget.work(source.len_units().saturating_add(flags.len_units()))?;
        if self.foreign && risunest_regex::unicode::depends_on_version(&source.units().collect::<Vec<_>>(),
            &String::from_utf16_lossy(&flags.units().collect::<Vec<_>>())) {
            return Err(StageError::Unsupported(Cow::Borrowed("triggers")));
        }
        self.engine.compile(source, flags, budget)
    }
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
// effect, record shape or regular expression the stage does not run is `triggers`. More `Math.random()` draws than an admission records is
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
