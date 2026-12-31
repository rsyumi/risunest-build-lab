//! Start and terminal output triggers through the native runner over the send's records.

use super::aux_request::{self, AuxPlan, Overrides};
use super::cbs::{HostCapture, LuaSeed, ScopedText};
use super::inputs::{PreparationError, PreparationSnapshot};
use super::modules::Evaluation;
use super::rng::{RunEntropy, SharedRng};
use super::trigger_similarity;
use risunest_ir::rng::OsEntropy;
use risunest_ir::stage::{
    Effect, HostReply, Pattern, PatternEngine, PatternMatch, StageError, Step, TextProcessor, TokenCounter, TokenInput, TriggerCbsVariables, TriggerMode,
    TriggerOutput, TriggerRequest, TriggerRunner,
};
use risunest_ir::{Budget, OwnedVec, Text, Value};
use risunest_prompt::{machine::PromptInput, response::OutputTriggers};
use risunest_records::{modules::SelectedModules, preset::Preset, root::{copy, is_text, Root}, settings::Settings};
use risunest_regex::{engine::JsPatternEngine, runner::{OutputLimits, Untold}};
use risunest_triggers::input::{RandomIds, TriggerInput};
use risunest_triggers::runner::{self, Dependencies, SimilaritySearch, TriggerRun};
use std::borrow::Cow;
use std::sync::{Arc, OnceLock};

/// The patterns of a trigger run. One past what the engine compiles acts as one that JavaScript rejects. One that a
/// search limit stopped fails its later searches at once. The notice of `limits` tells of both, or else the reply of the run
/// with the stops in `untold`.
pub(crate) struct Patterns { engine: JsPatternEngine, limits: Arc<OutputLimits>, untold: Untold }

impl Patterns {
    pub(crate) fn new(limits: Option<Arc<OutputLimits>>) -> Self {
        let limits = limits.unwrap_or_else(|| crate::render_display_regex::run_limits(None));
        Self { engine: JsPatternEngine::default(), limits, untold: Untold::default() }
    }

    pub(crate) fn with_untold(self, untold: &Untold) -> Self { Self { untold: untold.clone(), ..self } }
}

impl PatternEngine for Patterns {
    fn compile(&mut self, source: &Text, flags: &Text, budget: &Budget) -> Result<Box<dyn Pattern + Send>, StageError> { let _span = risunest_ir::hot!("triggers.compile-pattern");
        match self.engine.compile(source, flags, budget) {
            Ok(pattern) => Ok(Box::new(LimitedPattern::new(pattern, source, flags, self.limits.clone(), self.untold.clone()))),
            Err(StageError::Unsupported(_)) => {
                self.limits.tell(&self.untold);
                Err(StageError::Invalid(Cow::Borrowed("regex-syntax")))
            }
            Err(error) => Err(error),
        }
    }
}

/// A pattern that `limits` leave out once a search of it went past one: from then on every search fails with a limit. A search
/// that ran out of time in an earlier run fails for its text alone.
pub(super) struct LimitedPattern {
    pattern: Box<dyn Pattern + Send>,
    source: Vec<u16>,
    flags: String,
    limits: Arc<OutputLimits>,
    untold: Untold,
}

impl LimitedPattern {
    pub(super) fn new(pattern: Box<dyn Pattern + Send>, source: &Text, flags: &Text, limits: Arc<OutputLimits>, untold: Untold) -> Self {
        Self { pattern, source: source.units().collect(), flags: String::from_utf16_lossy(&flags.units().collect::<Vec<_>>()), limits, untold }
    }
}

impl Pattern for LimitedPattern {
    fn exec_units(&self, input: &[u16], last_index: usize, budget: &Budget) -> Result<Option<PatternMatch>, StageError> {
        let later = last_index > 0;
        if self.limits.skips_pattern(&self.source, &self.flags, input, later, &self.untold) {
            return Err(StageError::Limit(Cow::Borrowed("regex-left-out")));
        }
        self.pattern.exec_units(input, last_index, budget).inspect_err(|error| {
            if !matches!(error, StageError::Limit(name) if name.starts_with("regex-")) { return; }
            self.limits.record_pattern(&self.source, &self.flags, input, later, error, &self.untold);
        })
    }
    fn group_names(&self) -> &[(Text, usize)] { self.pattern.group_names() }
}

// The request the prompt machine runs the start trigger with.
pub(super) fn start() -> TriggerRequest {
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

pub(super) fn input(input: &PromptInput, modules: &SelectedModules, budget: &Budget) -> Result<TriggerInput, StageError> { let _span = risunest_ir::span!("triggers.input");
    conversation_input(input, &input.character, &input.conversation, Some(modules), budget)
}

/// The persona fields the persona effects read: the stored personas and the root `personaPrompt` as the load resolves
/// it from the selected persona.
fn read_personas(triggers: &mut TriggerInput, input: &PromptInput, conversation: &Value, budget: &Budget) -> Result<(), StageError> {
    let preset = input.preset.as_ref().map(Preset::new).transpose()?;
    let settings = Settings::derive(Root::new(&input.root)?, preset, budget)?;
    let prompt = settings.get("personaPrompt", budget)?.map(|prompt| copy(prompt, budget)).transpose()?.unwrap_or(Value::Undefined);
    triggers.read_personas(&input.root, conversation, &prompt, budget)
}

/// Whether `canRunTrigger` lets this effect lead a trigger in every mode. `triggercode` itself runs nothing.
pub(super) fn is_script(effect: &serde_json::Value) -> bool {
    matches!(effect["type"].as_str(), Some("triggerlua" | "triggercode"))
}

/// `canRunTrigger`: a trigger led by a script runs in every mode, any other only in its own.
pub(super) fn runs_in(trigger: &serde_json::Value, mode: &str) -> bool {
    super::inputs::array(&trigger["effect"]).first().is_some_and(|first| is_script(first) || trigger["type"] == mode)
}

/// Whether a card trigger runs an effect other than a script in `mode`.
pub(super) fn runs_card_effects(character: &serde_json::Value, mode: &str) -> bool { runs_effects(&character["triggerscript"], mode) }

pub(super) fn runs_effects(triggers: &serde_json::Value, mode: &str) -> bool {
    super::inputs::array(triggers).iter().filter(|trigger| runs_in(trigger, mode))
        .flat_map(|trigger| super::inputs::array(&trigger["effect"])).any(|effect| !is_script(effect))
}

pub(super) fn has_card_request(character: &serde_json::Value) -> bool { runs_card_effects(character, "request") }

pub(super) fn has_card_output(character: &serde_json::Value) -> bool {
    super::lua_admission::has_output_trigger(character) || runs_card_effects(character, "output")
}

// The card as the output run reads it. A trigger called by name can be any stored one.
fn output_character(character: &Value, lua: bool, calls: bool, budget: &Budget) -> Result<Value, StageError> {
    let mut card = copy(character, budget)?;
    if calls { return Ok(card); }
    let mut output = OwnedVec::new(budget)?;
    if let Some(triggers) = character.get(b"triggerscript", budget)?.and_then(Value::array) {
        for trigger in triggers {
            let Some(first) = trigger.get(b"effect", budget)?.and_then(Value::array).and_then(|effects| effects.first()) else { continue };
            let first = first.get(b"type", budget)?;
            let selected = if is_text(first, "triggerlua") {
                lua
            } else {
                is_text(first, "triggercode") || is_text(trigger.get(b"type", budget)?, "output")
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

/// What the output triggers need of the reply's owner.
#[derive(Default)]
pub(super) struct OutputNeeds {
    pub page: bool,
    pub tokenize: bool,
    /// The record fields they may write.
    pub fields: Vec<&'static str>,
    pub calls: OutputCalls,
}

/// The models and searches the output triggers can ask for.
#[derive(Clone, Copy, Default)]
pub(crate) struct OutputCalls { pub(super) models: bool, pub(super) search: bool }

pub(super) struct BufferedOutput {
    input: PromptInput,
    modules: SelectedModules,
    has_module_triggers: bool,
    keep_failed_variables: bool,
    lua_seed: Option<Arc<OnceLock<LuaSeed>>>,
    host: Option<HostCapture>,
    runtime: RunEntropy,
    tokens: Option<super::prepare::Tokens>,
    refresh: Option<runner::RefreshSink>,
    limits: Option<Arc<OutputLimits>>,
    models: bool,
    search: Option<Box<dyn SimilaritySearch + Send>>,
    /// The persona prompt that another writer changed before the run.
    persona: Option<Effect>,
    gate: Option<OutputGate>,
}

/// Sees the conversation with the finished reply before the output triggers start, and can refuse them.
pub(super) type OutputGate = Box<dyn FnMut(&Value, Option<&risunest_ir::history::HistoryRef>, &Budget) -> Result<(), StageError> + Send>;

impl BufferedOutput {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn capture(input: &PromptInput, modules: SelectedModules, has_module_triggers: bool, calls: bool,
        keep_failed_variables: bool, lua_seed: Option<Arc<OnceLock<LuaSeed>>>, host: Option<&HostCapture>, runtime: RunEntropy,
        tokens: Option<super::prepare::Tokens>, refresh: Option<runner::RefreshSink>, limits: Option<Arc<OutputLimits>>, budget: &Budget)
        -> Result<Self, StageError> {
        Ok(Self { input: PromptInput {
            assets: input.assets.clone(),
            history: None,
            root: copy(&input.root, budget)?,
            preset: input.preset.as_ref().map(|preset| copy(preset, budget)).transpose()?,
            character: output_character(&input.character, lua_seed.is_some(), calls, budget)?,
            conversation: Value::Undefined,
            history_start: input.history_start,
            history_ended_at_all_before: input.history_ended_at_all_before,
            continue_instruction: input.continue_instruction,
        }, modules, has_module_triggers, keep_failed_variables, lua_seed, host: host.cloned(), runtime, tokens, refresh, limits,
            models: false, search: None, persona: None, gate: None })
    }

    /// The owner answers the model requests, and those of `search`.
    pub(super) fn with_calls(mut self, search: Option<Box<dyn SimilaritySearch + Send>>) -> Self {
        self.models = true;
        self.search = search;
        self
    }

    pub(super) fn with_gate(mut self, gate: OutputGate) -> Self {
        self.gate = Some(gate);
        self
    }

    fn trigger_modules(&self) -> Option<&SelectedModules> {
        self.has_module_triggers.then_some(&self.modules)
    }

    pub(super) fn admit_selected(evaluation: &Evaluation, snapshot: &PreparationSnapshot, db: &serde_json::Value, lua: bool, budget: &Budget)
        -> Result<OutputNeeds, StageError> {
        let input = &evaluation.input;
        let modules = evaluation.output_modules().then_some(&evaluation.modules);
        let character = output_character(&input.character, lua, evaluation.output_calls, budget)?;
        let trigger = conversation_input(input, &character, &input.conversation, modules, budget)?;
        let page = admit_output(&trigger, lua, snapshot.host.as_ref().is_some_and(|host| host.page_calls), budget)?;
        let tokenize = runner::reaches_tokenize(&trigger, &output(), budget).map_err(route_error)?;
        let fields = runner::record_writes(&trigger, &output(), budget).map_err(route_error)?;
        let model_page = admit_llm(&trigger, &output(), snapshot, db, budget)?;
        let search = trigger_similarity::reached(&trigger, &output(), budget)?;
        Ok(OutputNeeds { page: page || model_page == Some(true), tokenize, fields, calls: OutputCalls { models: model_page.is_some(), search } })
    }

    fn output_runner(&mut self, trigger: TriggerInput, text: ScopedText, counter: impl TokenCounter + Send + 'static)
        -> Box<dyn TriggerRunner + Send> {
        let run = TriggerRun::new(trigger, text, counter, Patterns::new(self.limits.clone()), self.runtime.rng.clone(), RandomIds(OsEntropy))
            .for_buffered_output(self.keep_failed_variables).with_records().with_loop_pauses();
        let run = if self.lua_seed.is_some() { run.with_lua() } else { run };
        let run = if self.host.as_ref().is_some_and(|host| host.page_calls) { run.with_page_calls() } else { run };
        let run = if self.models { run.with_llm() } else { run };
        let run = match self.search.take() { Some(search) => run.with_similarity(search), None => run };
        let run = match &self.refresh { Some(refresh) => run.with_refresh_sink(refresh.clone()), None => run };
        Box::new(run)
    }
}

/// The output triggers with what the reply's owner answers. Returns whether the run can reach a page call.
fn admit_output(trigger: &TriggerInput, lua: bool, page_calls: bool, budget: &Budget) -> Result<bool, StageError> {
    let page = runner::reaches_page_calls(trigger, &output(), budget).map_err(route_error)?;
    if page && !page_calls { return Err(StageError::Invalid(Cow::Borrowed("page-calls"))); }
    runner::admit_buffered_output(trigger, &output(),
        Dependencies { lua, llm: true, similarity: true, page: true, records: true, ..Dependencies::default() }, budget)
        .map_err(route_error)
}

fn conversation_input(input: &PromptInput, card: &Value, conversation: &Value, modules: Option<&SelectedModules>, budget: &Budget)
    -> Result<TriggerInput, StageError> {
    let root = trigger_root(input, budget)?;
    let mut triggers = if let Some(source) = &input.history {
        TriggerInput::from_records_on_history(&root, card, conversation, modules, source.clone(), budget)?
    } else {
        let mut triggers = match modules {
            Some(modules) => TriggerInput::from_records_with_modules(&root, card, conversation, modules, budget)?,
            None => TriggerInput::from_card_records(&root, card, conversation, budget)?,
        };
        triggers.history_start = input.history_start.unwrap_or_default();
        triggers
    };
    triggers.author_note_binding = risunest_records::author_note::Binding::from_records(&input.root, conversation, budget)?;
    read_personas(&mut triggers, input, conversation, budget)?;
    Ok(triggers)
}

impl OutputTriggers for BufferedOutput {
    fn admit(&mut self, _: &Value, conversation: &Value, module_triggers: &[Value], budget: &Budget) -> Result<(), StageError> {
        let modules = self.trigger_modules();
        if modules.is_none() && !module_triggers.is_empty() { return Err(StageError::Invalid(Cow::Borrowed("module-triggers"))); }
        let trigger = conversation_input(&self.input, &self.input.character, conversation, modules, budget)?;
        admit_output(&trigger, self.lua_seed.is_some(), self.host.as_ref().is_some_and(|host| host.page_calls), budget).map(|_| ())
    }

    fn apply_record(&mut self, effect: &Effect, budget: &Budget) -> Result<(), StageError> {
        if matches!(effect, Effect::PersonaPrompt { .. }) { self.persona = Some(effect.copy(budget)?); }
        risunest_prompt::machine::apply_character_effect(&mut self.input.character, effect, budget)
    }

    fn set_history(&mut self, source: risunest_ir::history::HistoryRef) { self.input.history = Some(source); }

    fn runner(&mut self, conversation: &Value, budget: &Budget) -> Result<Box<dyn TriggerRunner + Send>, StageError> {
        if let Some(gate) = &mut self.gate { gate(conversation, self.input.history.as_ref(), budget)?; }
        self.input.conversation = copy(conversation, budget)?;
        if let Some(lua_seed) = &self.lua_seed {
            // The appended reply and current-chat parser edits are now visible to onOutput.
            let seed = LuaSeed::capture(&self.input, &self.modules, self.runtime.rng.clone(), self.runtime.clock.clone(),
                self.host.as_ref(), budget)?;
            lua_seed.set(seed).map_err(|_| StageError::Invalid(Cow::Borrowed("lua-output-records")))?;
        }
        let mut trigger = conversation_input(&self.input, &self.input.character, conversation, self.trigger_modules(), budget)?;
        let mut text = super::cbs::scoped_processor(&self.input, budget, self.runtime.rng.clone(),
            self.runtime.clock.clone(), self.host.as_ref())?;
        self.input.history = None;
        if let Some(persona) = &self.persona {
            trigger.apply(persona, budget)?;
            if !trigger.persona_bound_elsewhere { text.apply(persona, budget)?; }
        }
        Ok(match self.tokens.take() {
            Some(tokens) => self.output_runner(trigger, text, tokens),
            None => self.output_runner(trigger, text, NoOutputTokens),
        })
    }
}

pub(super) struct NoOutputTokens;

impl TokenCounter for NoOutputTokens {
    fn count(&mut self, _: TokenInput<'_>, _: &Budget) -> Result<Step<u32>, StageError> {
        Err(StageError::Invalid(Cow::Borrowed("trigger-tokens")))
    }

    fn resume(&mut self, _: HostReply, _: &Budget) -> Result<Step<u32>, StageError> {
        Err(StageError::Invalid(Cow::Borrowed("resume")))
    }
}

/// Whether the run counts tokens: a reachable `v2Tokenize` branches on its count and a system prompt adds one, so the
/// run screens the counter's input limits. A decline the stored triggers decide is the send's decline.
pub(super) fn reaches_counts(input: &TriggerInput, budget: &Budget) -> Result<bool, StageError> {
    runner::reaches_counts(input, &start(), budget).map_err(route_error)
}

/// The declines the machine's admission of the start trigger gives before the run, with the dependencies [`stage`]
/// wires: Lua, the similarity search, the page's dialogs when `page_calls` says the page answers them, the record writes
/// the send stores, and the owner's auxiliary requests. `Ok(true)` when the run can reach a page call.
pub(super) fn admit_start(input: &TriggerInput, page_calls: bool, budget: &Budget) -> Result<bool, StageError> {
    let page = runner::reaches_page_calls(input, &start(), budget).map_err(route_error)?;
    if page && !page_calls { return Err(StageError::Invalid(Cow::Borrowed("page-calls"))); }
    runner::admit(input, &start(), Dependencies { lua: true, llm: true, similarity: true, page: true, records: true, ..Dependencies::default() },
        budget).map_err(route_error)?;
    Ok(page)
}

fn llm_error(error: PreparationError) -> StageError {
    match error {
        PreparationError::Unsupported(name) => StageError::Unsupported(Cow::Owned(name)),
        _ => StageError::Invalid(Cow::Borrowed("trigger-llm-config")),
    }
}

pub(super) fn llm_plan(snapshot: &PreparationSnapshot, db: &serde_json::Value, model: &Text, streaming: bool, user_agent: &str)
    -> Result<AuxPlan, StageError> {
    let options = Overrides { no_multi_gen: true, use_streaming: streaming, ..Default::default() };
    aux_request::resolve_script(aux_request::request_mode(model), options, snapshot, db, snapshot.host.as_ref(), user_agent).map_err(llm_error)
}

/// Screens the selected hooks once and each distinct request profile once, only when the program calls a model, and
/// returns whether one of its calls needs the page. A buffered trigger can need an after-request handler even when the
/// primary streams.
pub(super) fn admit_llm(input: &TriggerInput, request: &TriggerRequest, snapshot: &PreparationSnapshot, db: &serde_json::Value, budget: &Budget)
    -> Result<Option<bool>, StageError> {
    let mut seen = Vec::new();
    let mut needs_port = false;
    runner::visit_llm_requests(input, request, budget, |model, streaming| {
        let key = (aux_request::request_mode(model), streaming);
        if seen.contains(&key) { return Ok(()); }
        if seen.is_empty() { aux_request::screen_request(snapshot, db).map_err(llm_error)?; }
        needs_port |= llm_plan(snapshot, db, model, streaming, "")?.needs_plugin_port();
        seen.push(key);
        Ok(())
    })?;
    Ok((!seen.is_empty()).then_some(needs_port))
}

/// The record fields a start trigger run can write, which the reservation's guard holds.
pub(super) fn record_writes(input: &TriggerInput, budget: &Budget) -> Result<Vec<&'static str>, StageError> {
    runner::record_writes(input, &start(), budget).map_err(route_error)
}

/// The start trigger stage: CBS through the prompt's snapshot under the trigger's variables, `Math.random()` from the
/// prompt's draws, the route's token counts, and appended message IDs from operating-system entropy, as TS draws them
/// with `v4()`. The owner sends model requests and a similarity search runs through `search`. A `triggerlua`
/// effect asks the owner for its Lua call, an alert effect asks the page for its dialog when `page_calls` is set, and
/// `v2Wait` asks the owner for its timer. A run that sets `stopSending` ends the send with its writes stored.
pub(super) fn stage<C: TokenCounter + Send + 'static>(input: TriggerInput, text: ScopedText, counter: C, rng: SharedRng,
    search: Option<Box<dyn SimilaritySearch + Send>>, page_calls: bool, refresh: runner::RefreshSink, limits: Option<Arc<OutputLimits>>)
    -> Box<dyn TriggerRunner + Send> {
    let run = TriggerRun::new(input, text, counter, Patterns::new(limits), rng, RandomIds(OsEntropy)).with_lua().with_records().with_llm()
        .with_refresh_sink(refresh);
    let run = match search { Some(search) => run.with_similarity(search), None => run };
    // Without a page nobody can change what a loop waits for.
    let run = if page_calls { run.with_page_calls().with_loop_pauses() } else { run };
    Box::new(StartTrigger { run })
}

/// The runner with its declines named as route refusals. The runner counts a Lua request as a write, so a decline after
/// one fails the run under the decline's name.
struct StartTrigger<R> { run: R }
impl<R: TriggerRunner> TriggerRunner for StartTrigger<R> {
    fn run(&mut self, request: TriggerRequest, budget: &Budget) -> Result<Step<TriggerOutput>, StageError> {
        self.run.run(request, budget).map_err(route_error)
    }
    fn resume(&mut self, reply: HostReply, budget: &Budget) -> Result<Step<TriggerOutput>, StageError> {
        self.run.resume(reply, budget).map_err(route_error)
    }
    fn admit(&self, request: &TriggerRequest, budget: &Budget) -> Result<(), StageError> {
        self.run.admit(request, budget).map_err(route_error)
    }
    fn apply(&mut self, effect: &Effect, budget: &Budget) -> Result<(), StageError> {
        self.run.apply(effect, budget).map_err(route_error)
    }
    fn take_effects(&mut self) -> Vec<Effect> { self.run.take_effects() }
    fn observe(&mut self, effect: &Effect, budget: &Budget) -> Result<(), StageError> { self.run.observe(effect, budget).map_err(route_error) }
    fn pauses_loop(&self) -> bool { self.run.pauses_loop() }
    fn held(&self) -> Vec<&Effect> { self.run.held() }
}

// A CBS refusal of the scoped processor, a tokenizer guard and a failure of the Lua host are refusals. The owner wires
// everything else a trigger reaches, so any other one is a fault.
pub(super) fn route_error(error: StageError) -> StageError {
    match error {
        StageError::Unsupported(name) if !(name.starts_with("cbs") || name.starts_with("tokenizer-") || name.starts_with("lua-host")) =>
            StageError::Invalid(name),
        error => error,
    }
}

#[test]
fn output_trigger_reads_the_post_parse_history_and_releases_the_pre_request_source() {
    use risunest_records::history::stored;
    use risunest_records::modules::ModuleSources;
    use std::sync::atomic::AtomicBool;

    let budget = Budget::new(super::prepare::PREPARATION_LIMITS, Arc::new(AtomicBool::new(false))).unwrap();
    let parse = |s| risunest_ir::parse_json(s, &budget).unwrap();
    let mut records = PromptInput {
        assets: Default::default(),
        root: parse("{}"),
        preset: None,
        character: parse(r#"{"chaId":"synthetic","name":"Card","triggerscript":[
            {"type":"output","comment":"read","conditions":[],"effect":[
                {"type":"v2GetMessageAtIndex","index":"0","indexType":"value","outputVar":"first","indent":0},
                {"type":"v2GetLastMessage","outputVar":"last","indent":0}]}]}"#),
        conversation: parse(r#"{"id":"chat","message":[{"role":"user","data":"question"}]}"#),
        history: Some(stored(parse(r#"[{"role":"char","data":"before"},{"role":"user","data":"question"}]"#), 0)),
        history_start: Some(1),
        history_ended_at_all_before: false,
        continue_instruction: false,
    };
    let old = Arc::downgrade(records.history.as_ref().unwrap());
    let sources = ModuleSources::for_conversation(&records.root, &records.character, &records.conversation, &budget).unwrap();
    let modules = SelectedModules::capture(&sources, None, &budget).unwrap();
    let runtime = RunEntropy::new(&super::cbs::Draws::Fresh);
    let mut buffered = BufferedOutput::capture(&records, modules, false, false, true, None, None, runtime,
        None, None, None, &budget).unwrap();
    buffered.admit(&records.character, &records.conversation, &[], &budget).unwrap();
    drop(records.history.take());
    assert!(old.upgrade().is_none());
    let rows = parse(r#"[{"role":"char","data":"parsed"},{"role":"user","data":"question"},{"role":"char","data":"reply"}]"#);
    buffered.set_history(stored(rows, 0));
    let conversation = parse(r#"{"id":"chat","message":[{"role":"user","data":"question"},{"role":"char","data":"reply"}]}"#);
    let mut run = buffered.runner(&conversation, &budget).unwrap();
    let Step::Done(result) = run.run(output(), &budget).unwrap() else { panic!("unexpected host request") };
    assert!(matches!(result.effects.as_slice(), [
        Effect::ChatVariable { name: first, value: Value::Text(original) },
        Effect::ChatVariable { name: last, value: Value::Text(reply) },
    ] if first.equals_ascii(b"first") && original.equals_ascii(b"parsed") && last.equals_ascii(b"last") && reply.equals_ascii(b"reply")),
        "{:?}", result.effects);
}
