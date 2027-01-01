//! The sans-IO `ScriptRunner`.
//!
//! [`Runner`] is `processScriptFullImpl` (`src/ts/process/scripts.ts`) over the scripts in its
//! [`ScriptRunnerConfig`]. Outside a capture context it first yields the Lua edit listeners (`runLuaEditTrigger`, not
//! for `editprocess` or a character without `triggerlua`), runs the owner's live `editdisplay` trigger and then
//! yields each `pluginV2[mode]` hook in registration order.
//! It then parses CBS through the [`TextProcessor`], consults the result cache, and runs the regex execution plan,
//! reading the conversation from the host for each `@@repeat_back` that runs. Dynamic assets return `Unsupported`.
//!
//! The Lua listeners' writes arrive in their reply. The runner feeds each to its processor and returns them first in
//! [`ScriptOutput::effects`], followed by the CBS writes and the `@@inject` edits in the order the rules make them.
//!
//! A rule that fails keeps the data it was given and the run goes on, as the host callback of
//! `processScriptFullImpl` does after `console.error` or a skipped rule; the run records it in
//! [`RunReport::skipped`]. Cancellation, a decline and a limit of the run's own [`Budget`] end the run.
//!
//! The owner runs a declined call in TS, which makes every host call again, so a decline comes before the first
//! host request: what the scripts and the configuration show, including a pattern past the compile limits, is checked
//! before the Lua listeners and hooks. A decline that still arises after a served host request fails the run as
//! `Invalid("<name>-after-host")`.

use crate::cache::{Compiled, PatternCache, PatternLimits, ResultCache, ResultLimits};
use crate::directives::{self, Directive, MoveMatch};
use crate::engine::{ran_out_of_time, regress_engine, CompileError, CompiledPattern, MatchLimits, DEFAULT_MATCH_LIMITS};
use crate::prepared::PreparedScripts;
use crate::replacement::UnitMatch;
use crate::safe_ir::Replaced;
use crate::script::{self, ascii, has_cbs_syntax, has_cbs_syntax_str, mode_name, CustomScript, Held, PlanEntry, Units16};
use crate::timeout_memory::TimeoutMemory;
use risunest_ir::budget::Budget;
use risunest_ir::profile::EngineClass;
use risunest_ir::stage::{
    CbsConditions, ConversationRead, Effect, HostKind, HostReply, HostRequest, LuaMode, LuaReply, LuaTrigger, LuaView, MessageEdit,
    PluginHookKind, ScriptMode, ScriptOutput, ScriptRequest, ScriptRunner, StageError, Step, TextContext, TextProcessor,
};
use risunest_ir::{Text, Value};
use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

fn unsupported(name: &'static str) -> StageError { StageError::Unsupported(Cow::Borrowed(name)) }
fn invalid(name: &'static str) -> StageError { StageError::Invalid(Cow::Borrowed(name)) }

/// How often CBS reads the input or what a rule left, while its own result still changes and holds CBS.
const MAX_SCRIPT_CBS_PASSES: usize = 5;

/// `pluginV2[mode].size` for each mode.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PluginHooks { pub edit_input: usize, pub edit_output: usize, pub edit_process: usize, pub edit_display: usize }

impl PluginHooks {
    pub fn get(&self, mode: ScriptMode) -> usize {
        match mode {
            ScriptMode::EditInput => self.edit_input,
            ScriptMode::EditOutput => self.edit_output,
            ScriptMode::EditProcess => self.edit_process,
            ScriptMode::EditDisplay => self.edit_display,
        }
    }
}

/// What `processScriptFull` reads besides its arguments.
#[derive(Debug)]
pub struct ScriptRunnerConfig {
    /// `presetRegex`, `char.customscript` and the module scripts in that order, or only the character's scripts when
    /// regex is excluded at startup.
    pub scripts: Vec<CustomScript>,
    /// The same scripts as lists that other runners share, in place of `scripts`. Each run is of the mode they were
    /// prepared for. A runner keeps its lists, since the key of a result does not name them.
    pub prepared: Vec<Arc<PreparedScripts>>,
    /// `options.captureContext` is set: no host callbacks, and CBS gets the condition's role.
    pub capture_context: bool,
    /// The display recovery mark is set for the character; it applies to `editdisplay` only.
    pub display_recovery: bool,
    /// The character or a module has a trigger whose first effect is `triggerlua`.
    pub lua_listeners: bool,
    pub plugin_hooks: PluginHooks,
    /// `(name, image)` of `char.emotionImages`; `None` for a simple character.
    pub emotions: Option<Vec<(Text, Text)>>,
    /// `dynamicAssets` is on and the character has additional assets.
    pub dynamic_assets: bool,
    pub dynamic_assets_edit_display: bool,
    /// `options.cache !== 'bypass'`.
    pub result_cache: bool,
    /// Keeps reply text when editoutput CBS cannot evaluate it. Use after dispatch with a processor that rolls back
    /// writes from a failed call, and let the current-chat pass report any remaining deferral.
    pub preserve_unserved_output: bool,
    /// Leaves out a rule this engine declines, as one that fails, and keeps the input text when its CBS declines. For an
    /// owner without another engine; [`RunReport::declined`] tells it.
    pub skip_declined: bool,
    /// Skips a rule whose pattern is past the compile limits, as one whose search is past the match limits. Without it
    /// the run declines before its first host request.
    pub skip_limited: bool,
    pub match_limits: MatchLimits,
    pub pattern_limits: PatternLimits,
    /// The length of the selected chat's `message` array over the whole conversation, which `@@inject` indexes
    /// (`chat.message[chatID].data = data`, which throws for a message that does not exist). The run counts the Lua
    /// listeners' message edits into it; `None` declines a run that could inject into a message.
    pub message_count: Option<usize>,
}

impl ScriptRunnerConfig {
    pub fn new(scripts: Vec<CustomScript>) -> Self {
        Self {
            scripts, prepared: Vec::new(), capture_context: false, display_recovery: false, lua_listeners: false, plugin_hooks: PluginHooks::default(),
            emotions: None, dynamic_assets: false, dynamic_assets_edit_display: false, result_cache: true,
            preserve_unserved_output: false, skip_declined: false, skip_limited: false, match_limits: DEFAULT_MATCH_LIMITS, pattern_limits: PatternLimits::default(), message_count: None,
        }
    }

    pub fn of_prepared(prepared: Vec<Arc<PreparedScripts>>) -> Self { Self { prepared, ..Self::new(Vec::new()) } }

    fn has_scripts(&self) -> bool { !self.scripts.is_empty() || self.prepared.iter().any(|list| !list.is_empty()) }
}

/// The stage an [`EngineUse`] belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineStage {
    LuaEdit,
    /// The plugin hook at this registration index.
    PluginHook(usize),
    /// The script at this index of [`ScriptRunnerConfig::scripts`].
    Script(usize),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineUse { pub stage: EngineStage, pub engine: EngineClass }

/// One matching `@@emo` script with a known emotion image. The owner drops the oldest of more than four stored
/// entries, then appends `[name, image, Date.now()]`.
#[derive(Debug)]
pub struct EmotionEvent { pub name: Text, pub image: Option<Text> }

/// A rule that failed and left the data as it was, or as its directive made it when only the CBS of that text failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedRule {
    /// The index of the script in [`ScriptRunnerConfig::scripts`], the `sourceIndex` TS reports.
    pub rule: usize,
    pub mode: ScriptMode,
    /// A `regex-` limit of the search or the pattern, `Invalid("regex-syntax")` for a pattern the RegExp constructor
    /// rejects, a CBS failure inside the rule, or the `TypeError` of an `@@inject` into a message that does not exist
    /// (`Invalid("inject-message")`) or of a `@@repeat_back` whose source is not text (`Invalid("repeat-back-source")`).
    /// A failed conversation read is `Host`.
    pub error: StageError,
}

/// What the last run did besides its output.
#[derive(Debug, Default)]
pub struct RunReport {
    pub engines: Vec<EngineUse>,
    pub emotions: Vec<EmotionEvent>,
    /// The message of a plugin hook that threw, which fails the run.
    pub host_failure: Option<Text>,
    pub cache_hit: bool,
    pub skipped: Vec<SkippedRule>,
    /// [`ScriptRunnerConfig::skip_declined`] left something out.
    pub declined: bool,
    /// A text kept its CBS because that went past a limit.
    pub cbs_limited: bool,
    /// What the [`OutputLimits`] of the run left out, unless they give a notice.
    pub untold: Untold,
}

struct Pending {
    mode: ScriptMode,
    data: Text,
    chat_index: i64,
    prompt_index: Option<usize>,
    conditions: CbsConditions,
    /// The Lua listeners' writes, already fed to the processor.
    effects: Vec<Effect>,
    /// [`ScriptRunnerConfig::message_count`] after those writes.
    messages: Option<usize>,
    /// The first of those writes the processor refused.
    stale: Option<StageError>,
}

/// A run between two rules, waiting for the `@@repeat_back` source of the rule at `next`.
struct Rules {
    mode: ScriptMode,
    chat_index: i64,
    next: usize,
    /// The input of the rule that waits.
    data: Data,
    key: Option<Units16>,
    state: RunState,
    /// The pattern of the rule that waits.
    compiled: Option<Arc<CompiledPattern>>,
}

enum Phase { Idle, Lua(Pending), Hook(Pending, usize), Rules(Box<Rules>) }

/// One script's share of `generateScriptCacheKey`, around the chat index.
struct KeyPart {
    /// The pattern of a `<cbs>` script, which is parsed into the key on every run.
    cbs_pattern: Option<Vec<u16>>,
    /// The pattern of any other script, then `|||` and the replacement.
    before_chat: Vec<u16>,
    /// `|||`, the flag, `|||` and `ableFlag` as `1` or `0`.
    after_chat: Vec<u16>,
}

/// The execution plan and cache key parts of one mode, kept while the scripts are unchanged like
/// `getRegexExecutionPlan`'s plan cache.
struct ModePlan { entries: Vec<PlanEntry>, key: Vec<KeyPart>, runs_again: bool }

impl ModePlan {
    fn of(config: &ScriptRunnerConfig, mode: ScriptMode, budget: &Budget) -> Result<Self, StageError> {
        if config.prepared.is_empty() { Self::build(&config.scripts, mode, budget) } else { Self::join(&config.prepared, mode) }
    }

    // The key leaves out what is the same in every run: each part but the chat index and the patterns that CBS parses.
    fn join(lists: &[Arc<PreparedScripts>], mode: ScriptMode) -> Result<Self, StageError> {
        let part = |cbs_pattern| KeyPart { cbs_pattern, before_chat: ascii("|||"), after_chat: Vec::new() };
        let (mut entries, mut key, mut start) = (Vec::new(), vec![part(None)], 0);
        for list in lists {
            if list.mode() != mode { return Err(invalid("script-mode")); }
            entries.extend(list.entries().iter().map(|entry| PlanEntry { source_index: start + entry.source_index, ..entry.clone() }));
            key.extend(list.cbs_patterns().map(|pattern| part(Some(pattern.to_vec()))));
            start += list.len();
        }
        Ok(Self { entries: script::ordered(entries), key, runs_again: lists.iter().any(|list| list.runs_again()) })
    }

    fn build(scripts: &[CustomScript], mode: ScriptMode, budget: &Budget) -> Result<Self, StageError> {
        let entries = script::plan(scripts, mode, budget)?;
        let separator = ascii("|||");
        let key = scripts.iter().filter(|script| script.mode == Some(mode)).map(|script| {
            let cbs = parses_cache_pattern(script);
            let mut before_chat: Vec<u16> = if cbs { Vec::new() } else { script.pattern.units().collect() };
            before_chat.extend_from_slice(&separator);
            before_chat.extend(script.replacement.units());
            let mut after_chat = separator.clone();
            after_chat.extend(script.flag.units());
            after_chat.extend_from_slice(&separator);
            after_chat.push(if script.able_flag { 49 } else { 48 });
            KeyPart { cbs_pattern: cbs.then(|| script.pattern.units().collect()), before_chat, after_chat }
        }).collect();
        let runs_again = entries.iter().any(|entry| directives::runs_again(entry));
        Ok(Self { entries, key, runs_again })
    }
}

fn mode_slot(mode: ScriptMode) -> usize {
    match mode {
        ScriptMode::EditInput => 0,
        ScriptMode::EditOutput => 1,
        ScriptMode::EditProcess => 2,
        ScriptMode::EditDisplay => 3,
    }
}

/// A failure `executeScript` throws for one rule, which the rule's caller logs before it goes on with the rule's
/// input. A decline, cancellation and the run's own limits end the run.
fn skips_rule(error: &StageError) -> bool {
    match error {
        StageError::Limit(name) => name.starts_with("regex-"),
        StageError::Invalid(_) | StageError::Host(_) => true,
        _ => false,
    }
}

/// A failure of the processor for one text, which leaves the run's own budget usable.
fn unserved(error: &StageError) -> bool {
    match error {
        StageError::Unsupported(_) => true,
        StageError::Limit(name) => matches!(name.as_ref(), "text-units" | "work" | "owned-bytes"),
        _ => false,
    }
}

/// `ToIntegerOrInfinity` of a relative `slice` or `splice` index, clamped into `0..=length`.
fn relative_index(value: f64, length: usize) -> usize {
    if value.is_nan() { return 0; }
    let integer = value.trunc();
    if integer < 0.0 { (length as f64 + integer).max(0.0) as usize } else { integer.min(length as f64) as usize }
}

/// The length of the `message` array after `effect`, or `None` when the runner cannot tell.
fn messages_after(length: usize, effect: &Effect) -> Option<usize> {
    let edit = match effect {
        Effect::Message(edit) => edit,
        Effect::ChatVariable { .. } | Effect::ChatField { .. } | Effect::CharacterField { .. }
            | Effect::CharacterValue { .. } | Effect::PersonaPrompt { .. } => return Some(length),
        _ => return None,
    };
    match edit {
        MessageEdit::SetData { .. } | MessageEdit::SetRole { .. } => Some(length),
        MessageEdit::Cut { start, end } => {
            let start = relative_index(*start, length);
            Some(end.map_or(length, |end| relative_index(end, length)).saturating_sub(start))
        }
        MessageEdit::Remove { index } => Some(if relative_index(*index, length) < length { length - 1 } else { length }),
        MessageEdit::Append { .. } | MessageEdit::Insert { .. } => Some(length + 1),
        MessageEdit::Replace { messages } => messages.array().map(<[Value]>::len),
        _ => None,
    }
}

/// The source a `@@repeat_back` read returned.
enum Source { Text(Text), Other, Failed(Vec<u16>) }

type DisplayTrigger<P> = fn(&mut P, &Text, &Budget) -> Result<Option<Text>, StageError>;

/// Whether the person was told of a stop.
pub(crate) type Told = Arc<AtomicBool>;

/// The stops a run met that nobody was told of, shared by its clones. A run that ends without a word of them leaves them
/// to a later one.
#[derive(Debug, Default, Clone)]
pub struct Untold(Arc<Mutex<Vec<Told>>>);

impl Untold {
    fn stops(&self) -> MutexGuard<'_, Vec<Told>> { self.0.lock().unwrap_or_else(PoisonError::into_inner) }

    fn add(&self, told: Told) {
        let mut stops = self.stops();
        if !stops.iter().any(|known| Arc::ptr_eq(known, &told)) { stops.push(told); }
    }

    /// Adds what `other` met.
    pub fn append(&self, other: &Self) {
        let met = std::mem::take(&mut *other.stops());
        self.stops().extend(met);
    }

    /// Whether the reply that goes out now has to tell of a stop. After that the person knows of all of these.
    pub fn tell(&self) -> bool { self.stops().iter().fold(false, |tell, told| !told.swap(true, Ordering::Relaxed) || tell) }
}

/// The rules and trigger patterns a limit stopped, shared by the runs of one send or by every display: they stay out of
/// the later rows, stream updates and searches. A search that [`TimeoutMemory`] holds from before stays out as well. The
/// person is told of each stop once, by the notice of these limits or by the reply of a run that has none.
#[derive(Default)]
pub struct OutputLimits {
    skipped: OnceLock<Mutex<Vec<(OutputRule, Told)>>>,
    told: AtomicBool,
    notice: Option<Arc<dyn Fn() + Send + Sync>>,
    memory: Arc<TimeoutMemory>,
}

// The configured rule, as in regexRuleKey. A dynamic expansion and the rule's position can both change.
#[derive(Clone, PartialEq)]
pub(crate) struct OutputRule {
    /// `None` for a pattern that no script holds.
    mode: Option<ScriptMode>,
    pattern: Vec<u16>,
    flags: String,
    replacement: Vec<u16>,
    actions: Vec<Vec<u16>>,
}

impl OutputRule {
    fn script(mode: ScriptMode, entry: &PlanEntry) -> Self {
        Self { mode: Some(mode), pattern: entry.pattern.clone(), flags: entry.flags.clone(), replacement: entry.replacement.clone(),
            actions: entry.actions.clone() }
    }

    pub(crate) fn pattern(pattern: &[u16], flags: &str) -> Self {
        Self { mode: None, pattern: pattern.to_vec(), flags: flags.to_owned(), replacement: Vec::new(), actions: Vec::new() }
    }

    fn is_script(&self, mode: ScriptMode, entry: &PlanEntry) -> bool {
        self.mode == Some(mode) && self.pattern == entry.pattern && self.flags == entry.flags && self.replacement == entry.replacement
            && self.actions == entry.actions
    }

    pub(crate) fn is_pattern(&self, pattern: &[u16], flags: &str) -> bool { self.mode.is_none() && self.pattern == pattern && self.flags == flags }

    pub(crate) fn units(&self) -> usize {
        self.pattern.len() + self.flags.len() + self.replacement.len() + self.actions.iter().map(Vec::len).sum::<usize>()
    }
}

/// The rules that [`OutputLimits`] keeps, as many as the page's `RegexTimeoutMemory`.
pub(crate) const MAX_SKIPPED: usize = 128;

impl OutputLimits {
    pub fn new(notice: Option<Arc<dyn Fn() + Send + Sync>>) -> Self { Self { notice, ..Self::default() } }

    /// Leaves out what `memory` holds and adds to it.
    pub fn with_memory(self, memory: Arc<TimeoutMemory>) -> Self { Self { memory, ..self } }

    pub fn memory(&self) -> Arc<TimeoutMemory> { self.memory.clone() }

    fn find(&self, mut find: impl FnMut(&OutputRule) -> bool) -> Option<Told> {
        self.skipped.get().and_then(|rules| rules.lock().unwrap().iter().find(|(rule, _)| find(rule)).map(|(_, told)| told.clone()))
    }

    /// Leaves `rule` out from now on, in the later runs only on the text of the search that ran out of time.
    fn stop(&self, rule: OutputRule, search: Option<(&[u16], bool)>, untold: &Untold) {
        let told = search.map(|(text, later)| self.memory.remember(rule.clone(), text, later)).unwrap_or_default();
        let mut rules = self.skipped.get_or_init(Mutex::default).lock().unwrap();
        if rules.len() == MAX_SKIPPED { rules.remove(0); }
        rules.push((rule, told.clone()));
        drop(rules);
        self.hear(told, untold);
    }

    /// Meets a stop. The notice of these limits is given once.
    fn hear(&self, told: Told, untold: &Untold) {
        let Some(notice) = &self.notice else { return untold.add(told) };
        if !told.swap(true, Ordering::Relaxed) && !self.told.swap(true, Ordering::Relaxed) { notice(); }
    }

    /// Meets the stop of a rule that one of these runs left out before.
    fn skipped(&self, mode: ScriptMode, entry: &PlanEntry, untold: &Untold) -> bool {
        self.find(|rule| rule.is_script(mode, entry)).map(|told| self.hear(told, untold)).is_some()
    }

    fn record(&self, mode: ScriptMode, entry: &PlanEntry, untold: &Untold) {
        if !self.skipped(mode, entry, untold) { self.stop(OutputRule::script(mode, entry), None, untold); }
    }

    /// Whether [`Self::record_pattern`] was given this pattern, or a search of `input` ran out of time before. `later` tells
    /// a search from inside the text, as a replacement makes them after its first match: a text whose replacement ran out of
    /// time there can still be tested.
    pub fn skips_pattern(&self, pattern: &[u16], flags: &str, input: &[u16], later: bool, untold: &Untold) -> bool {
        self.find(|rule| rule.is_pattern(pattern, flags)).or_else(|| self.memory.holds(|rule| rule.is_pattern(pattern, flags), input, later))
            .map(|told| self.hear(told, untold)).is_some()
    }

    /// Leaves out a pattern that no script holds, after `error` stopped the search that `input` and `later` tell.
    pub fn record_pattern(&self, pattern: &[u16], flags: &str, input: &[u16], later: bool, error: &StageError, untold: &Untold) {
        self.stop(OutputRule::pattern(pattern, flags), ran_out_of_time(error).then_some((input, later)), untold);
    }

    /// Tells of something else that a limit left out.
    pub fn tell(&self, untold: &Untold) { self.hear(Told::default(), untold); }
}

pub struct Runner<P> {
    config: ScriptRunnerConfig,
    display_trigger: Option<DisplayTrigger<P>>,
    output_limits: Option<Arc<OutputLimits>>,
    next_prompt_index: Option<usize>,
    processor: P,
    cache: ResultCache,
    patterns: PatternCache,
    plans: [Option<ModePlan>; 4],
    phase: Phase,
    report: RunReport,
    failed_effects: Vec<Effect>,
    /// The host answered a request of this run.
    served: bool,
}

impl<P: TextProcessor> Runner<P> {
    pub fn new(config: ScriptRunnerConfig, processor: P, cache_limits: ResultLimits) -> Self {
        let patterns = PatternCache::new(config.pattern_limits);
        Self { config, processor, display_trigger: None, output_limits: None, next_prompt_index: None,
            cache: ResultCache::new(cache_limits), patterns, plans: Default::default(), phase: Phase::Idle,
            report: RunReport::default(), failed_effects: Vec::new(), served: false }
    }

    /// Runs the owner's display trigger against the processor's post-Lua view. None keeps the incoming text.
    pub fn with_display_trigger(mut self, trigger: DisplayTrigger<P>) -> Self {
        self.display_trigger = Some(trigger);
        self
    }

    pub fn config(&self) -> &ScriptRunnerConfig { &self.config }
    pub fn set_output_limits(&mut self, limits: Arc<OutputLimits>) { self.output_limits = Some(limits); }

    /// A preview needs its source before the first editoutput run. Keep the plan for that run.
    pub fn needs_repeat_back(&mut self, chat_index: i64, budget: &Budget) -> Result<bool, StageError> {
        let slot = mode_slot(ScriptMode::EditOutput);
        if self.plans[slot].is_none() { self.plans[slot] = Some(ModePlan::of(&self.config, ScriptMode::EditOutput, budget)?); }
        Ok(self.plans[slot].as_ref().expect("plan").entries.iter()
            .any(|entry| !entry.pattern.is_empty() && directives::repeats_back(entry, chat_index)))
    }

    /// The scripts and settings of later runs; `None` while a run waits for the host. The kept plans are rebuilt.
    pub fn config_mut(&mut self) -> Option<&mut ScriptRunnerConfig> {
        if !matches!(self.phase, Phase::Idle) { return None; }
        self.plans = Default::default();
        Some(&mut self.config)
    }
    /// [`ScriptRunnerConfig::message_count`] for later runs, keeping the plans; `false` while a run waits for the host.
    pub fn set_message_count(&mut self, count: Option<usize>) -> bool {
        if !matches!(self.phase, Phase::Idle) { return false; }
        self.config.message_count = count;
        true
    }
    pub fn processor(&mut self) -> &mut P { &mut self.processor }
    pub fn report(&self) -> &RunReport { &self.report }
    pub fn result_cache(&self) -> &ResultCache { &self.cache }

    fn live(&self, mode: ScriptMode) -> bool {
        !self.config.capture_context && !(mode == ScriptMode::EditDisplay && self.config.display_recovery)
    }

    fn next_hook(&mut self, mut pending: Pending, index: usize, budget: &Budget) -> Result<Step<ScriptOutput>, StageError> {
        if pending.mode == ScriptMode::EditDisplay { budget.check()?; }
        if index == 0 && pending.mode == ScriptMode::EditDisplay && self.live(pending.mode) {
            if let Some(error) = pending.stale.take() { return Err(after_host(error, self.served)); }
            if let Some(trigger) = self.display_trigger {
                if let Some(text) = trigger(&mut self.processor, &pending.data, budget).map_err(|error| after_host(error, self.served))? {
                    pending.data = text;
                }
                budget.check()?;
            }
        }
        let count = if self.live(pending.mode) { self.config.plugin_hooks.get(pending.mode) } else { 0 };
        if index < count {
            let payload = Value::Text(pending.data.copy(budget)?);
            let kind = PluginHookKind::Script(pending.mode);
            self.report.engines.push(EngineUse { stage: EngineStage::PluginHook(index), engine: EngineClass::Host(HostKind::PluginHook) });
            self.phase = Phase::Hook(pending, index);
            return Ok(Step::NeedsHost(HostRequest::PluginHook { kind, payload }));
        }
        let served = self.served;
        self.process(pending, budget).map_err(|error| after_host(error, served))
    }

    /// Feeds one Lua listener write to the processor and keeps it for the output.
    fn absorb(&mut self, pending: &mut Pending, effect: Effect, budget: &Budget) -> Result<(), StageError> {
        pending.messages = pending.messages.and_then(|length| messages_after(length, &effect));
        match self.processor.apply(&effect, budget) {
            Ok(()) => {}
            Err(StageError::Unsupported(name)) => { pending.stale.get_or_insert(StageError::Unsupported(name)); }
            Err(error) => return Err(error),
        }
        pending.effects.push(effect);
        Ok(())
    }

    /// The declines a run can show before its first host request.
    fn admit(&mut self, mode: ScriptMode, chat_index: i64, budget: &Budget) -> Result<(), StageError> {
        if (mode == ScriptMode::EditDisplay && self.config.display_recovery) || !self.config.has_scripts() { return Ok(()); }
        let assets = mode == ScriptMode::EditOutput || (mode == ScriptMode::EditDisplay && self.config.dynamic_assets_edit_display);
        if self.config.dynamic_assets && assets { return Err(unsupported("dynamicAssets")); }
        let slot = mode_slot(mode);
        if self.plans[slot].is_none() { self.plans[slot] = Some(ModePlan::of(&self.config, mode, budget)?); }
        let Self { config, patterns, plans, .. } = self;
        let entries = &plans[slot].as_ref().expect("plan").entries;
        // Only the message count tells whether `chat.message[chatID]` exists.
        let unknown_message = !config.capture_context && chat_index >= 0 && config.message_count.is_none();
        for entry in entries.iter().filter(|entry| !entry.pattern.is_empty()) {
            if unknown_message && directives::on_match(entry, chat_index) == Directive::Inject { return Err(unsupported("@@inject")); }
            // A `<cbs>` pattern exists only after CBS parses it.
            if entry.dynamic_pattern { continue; }
            match compiled(patterns, entry, &entry.pattern, budget)? {
                Err(CompileError::Unsupported(declined)) if !config.skip_declined && !config.skip_limited => return Err(unsupported(declined)),
                _ => {}
            }
        }
        Ok(())
    }

    fn process(&mut self, pending: Pending, budget: &Budget) -> Result<Step<ScriptOutput>, StageError> {
        let Pending { mode, data, chat_index, prompt_index, conditions, effects, messages, stale } = pending;
        let role = match (&conditions.chat_role, self.config.capture_context) {
            (Some(role), true) => Some(role.copy(budget)?),
            _ => None,
        };
        let context = TextContext { chat_index, role, run_var: false, rm_var: false, visualize: false, conditions, ..TextContext::default() };
        let recovery = mode == ScriptMode::EditDisplay && self.config.display_recovery;
        let slot = mode_slot(mode);
        if !recovery && self.plans[slot].is_none() { self.plans[slot] = Some(ModePlan::of(&self.config, mode, budget)?); }
        let Self { config, processor, cache, patterns, report, plans, .. } = self;
        let config: &ScriptRunnerConfig = config;
        let has_scripts = !recovery && config.has_scripts();
        let empty = ModePlan { entries: Vec::new(), key: Vec::new(), runs_again: false };
        let plan = if recovery { &empty } else { plans[slot].as_ref().expect("plan") };
        let state = RunState { context, prompt_index, effects, emotion_changed: false, repeated: false, messages, stale };
        let mut run = Run { config, processor, patterns, report, budget, mode, state, output_limits: self.output_limits.as_deref() };
        let mut data = run.parse_script(Data::from_text(data), config.skip_declined || run.preserves_unserved())?;
        let key = if config.result_cache { Some(run.cache_key(plan, mode, &mut data)?) } else {
            for pattern in plan.key.iter().filter_map(|part| part.cbs_pattern.as_ref()) {
                run.parse_key_pattern(pattern)?;
            }
            None
        };
        if let Some(key) = &key {
            if let Some(hit) = cache.get(&key.data) {
                // What such a rule reads or writes can have changed since.
                if plan.runs_again { run.state.repeated = true; } else {
                    let text = Text::from_units(hit, budget)?;
                    run.report.cache_hit = true;
                    return Ok(Step::Done(ScriptOutput { text, emotion_changed: false, effects: run.state.effects }));
                }
            }
        }
        if !has_scripts {
            if let Some(key) = &key { cache.set(&key.data, data.units(budget)?.to_vec()); }
            let RunState { effects, emotion_changed, .. } = run.state;
            return Ok(Step::Done(ScriptOutput { text: data.into_text(budget)?, emotion_changed, effects }));
        }
        let state = run.state;
        self.rules(Box::new(Rules { mode, chat_index, next: 0, data, key, state, compiled: None }), None, budget)
    }

    /// Runs the plan from `rules.next`, first finishing the waiting `@@repeat_back` with its source.
    fn rules(&mut self, mut rules: Box<Rules>, source: Option<Source>, budget: &Budget) -> Result<Step<ScriptOutput>, StageError> {
        let Self { config, processor, cache, patterns, report, plans, phase, failed_effects, .. } = self;
        let config: &ScriptRunnerConfig = config;
        let plan = plans[mode_slot(rules.mode)].as_ref().expect("plan");
        let mode = rules.mode;
        let mut run = Run { config, processor, patterns, report, budget, mode, state: std::mem::take(&mut rules.state),
            output_limits: self.output_limits.as_deref() };
        // An editprocess injection has already changed the conversation even if a later rule or conversion fails.
        let mut preserve = |state: &mut RunState| {
            if mode == ScriptMode::EditProcess { *failed_effects = std::mem::take(&mut state.effects); }
        };
        let mut index = rules.next;
        if let Some(source) = source {
            let entry = &plan.entries[index];
            let compiled = rules.compiled.take().expect("waiting rule");
            match run.repeat_back(entry, &compiled, &mut rules.data, source) {
                Ok(Outcome::Data(next)) => rules.data = next,
                Ok(_) => {}
                Err(error) => run.skip_rule(entry, error).inspect_err(|_| preserve(&mut run.state))?,
            }
            index += 1;
        }
        while let Some(entry) = plan.entries.get(index) {
            match run.execute(entry, &mut rules.data, rules.chat_index) {
                Ok(Outcome::Keep) => {}
                Ok(Outcome::Data(next)) => rules.data = next,
                Ok(Outcome::Read(compiled)) => {
                    run.record(entry, EngineClass::Host(HostKind::Conversation));
                    let chat_index = rules.chat_index;
                    rules.state = run.state;
                    rules.next = index;
                    rules.compiled = Some(compiled);
                    *phase = Phase::Rules(rules);
                    return Ok(Step::NeedsHost(HostRequest::Conversation(ConversationRead::RepeatBackSource { chat_index })));
                }
                Err(error) => {
                    if ran_out_of_time(&error) {
                        if let Ok(units) = rules.data.units(budget) { run.remember(entry, units, &error); }
                    }
                    run.skip_rule(entry, error).inspect_err(|_| preserve(&mut run.state))?;
                }
            }
            index += 1;
        }
        let Rules { mut data, key, .. } = *rules;
        if let Some(key) = &key {
            cache.set(&key.data, data.units(budget).inspect_err(|_| preserve(&mut run.state))?.to_vec());
        }
        let text = data.into_text(budget).inspect_err(|_| preserve(&mut run.state))?;
        let RunState { effects, emotion_changed, .. } = run.state;
        Ok(Step::Done(ScriptOutput { text, emotion_changed, effects }))
    }
}

impl<P: TextProcessor> ScriptRunner for Runner<P> {
    fn take_failure_effects(&mut self) -> Vec<Effect> {
        // Resolving a repeat-back source can fail before the prompt machine resumes us.
        if let Phase::Rules(rules) = &mut self.phase {
            if rules.mode == ScriptMode::EditProcess { return std::mem::take(&mut rules.state.effects); }
        }
        std::mem::take(&mut self.failed_effects)
    }

    fn set_prompt_message(&mut self, count: usize, index: usize) -> bool {
        if !self.set_message_count(Some(count)) { return false; }
        self.next_prompt_index = Some(index);
        true
    }

    fn run(&mut self, request: ScriptRequest, budget: &Budget) -> Result<Step<ScriptOutput>, StageError> {
        if !matches!(self.phase, Phase::Idle) { return Err(invalid("script-runner-busy")); }
        self.report = RunReport::default();
        self.failed_effects.clear();
        self.served = false;
        let ScriptRequest { mode, input, chat_index, conditions } = request;
        let prompt_index = self.next_prompt_index.take();
        self.admit(mode, chat_index, budget)?;
        let live = self.live(mode);
        let pending = Pending { mode, data: input, chat_index, prompt_index, conditions, effects: Vec::new(),
            messages: self.config.message_count, stale: None };
        if live && self.config.lua_listeners && mode != ScriptMode::EditProcess {
            let payload = Value::Text(pending.data.copy(budget)?);
            self.report.engines.push(EngineUse { stage: EngineStage::LuaEdit, engine: EngineClass::Host(HostKind::Lua) });
            self.phase = Phase::Lua(pending);
            // The listeners run before anything else in the call, so the run has no change of its own to list.
            return Ok(Step::NeedsHost(HostRequest::Lua { trigger: LuaTrigger::Edit { index: Some(chat_index) }, mode: LuaMode::Script(mode), payload,
                view: LuaView::default() }));
        }
        self.next_hook(pending, 0, budget)
    }

    fn resume(&mut self, reply: HostReply, budget: &Budget) -> Result<Step<ScriptOutput>, StageError> {
        let served = self.served;
        self.served |= !matches!(reply, HostReply::Unsupported(_) | HostReply::Cancelled);
        match std::mem::replace(&mut self.phase, Phase::Idle) {
            Phase::Idle => Err(invalid("script-runner-resume")),
            // `runLuaEditTriggerBatch` keeps the content when a listener throws or returns nothing, and reads only the
            // result: a stop belongs to the send.
            Phase::Lua(mut pending) => {
                let (value, effects) = match reply {
                    HostReply::Lua(LuaReply { value, effects, .. }) => (value, effects),
                    HostReply::Value(value) => (value, Vec::new()),
                    HostReply::Failed { .. } => (Value::Undefined, Vec::new()),
                    HostReply::Unsupported(name) => return Err(after_host(StageError::Unsupported(name), served)),
                    HostReply::Cancelled => return Err(StageError::Cancelled),
                    _ => return Err(invalid("lua-edit-reply")),
                };
                match value {
                    Value::Text(text) => pending.data = text,
                    Value::Number(_) => pending.data = value.to_text(budget)?,
                    // A listener that returns anything else leaves the reply as it was.
                    _ => {}
                }
                for effect in effects { self.absorb(&mut pending, effect, budget)?; }
                self.next_hook(pending, 0, budget)
            }
            // A hook result other than `null` or `undefined` replaces the data; a hook that throws fails the call.
            Phase::Hook(mut pending, index) => {
                match reply {
                    HostReply::Value(Value::Text(text)) => pending.data = text,
                    HostReply::Value(Value::Undefined | Value::Null) => {}
                    HostReply::Value(_) => return Err(invalid("plugin-hook-result")),
                    HostReply::Failed { message } => {
                        let units = message.units().collect();
                        self.report.host_failure = Some(message);
                        return Err(StageError::Host(units));
                    }
                    HostReply::Unsupported(name) => return Err(after_host(StageError::Unsupported(name), served)),
                    HostReply::Cancelled => return Err(StageError::Cancelled),
                    _ => return Err(invalid("plugin-hook-reply")),
                }
                self.next_hook(pending, index + 1, budget)
            }
            Phase::Rules(rules) => {
                let source = match reply {
                    HostReply::Value(Value::Text(text)) => Source::Text(text),
                    HostReply::Value(_) => Source::Other,
                    HostReply::Failed { message } => Source::Failed(message.units().collect()),
                    other => {
                        if rules.mode == ScriptMode::EditProcess { self.failed_effects = rules.state.effects; }
                        return Err(match other {
                            HostReply::Unsupported(name) => after_host(StageError::Unsupported(name), served),
                            HostReply::Cancelled => StageError::Cancelled,
                            _ => invalid("repeat-back-reply"),
                        });
                    }
                };
                self.rules(rules, Some(source), budget).map_err(|error| after_host(error, true))
            }
        }
    }
}

/// A decline after a served host request fails the run, since the owner's TS fallback would repeat that request.
fn after_host(error: StageError, served: bool) -> StageError {
    match error {
        StageError::Unsupported(name) if served => StageError::Invalid(Cow::Owned(format!("{name}-after-host"))),
        error => error,
    }
}

/// `entry` compiled with `pattern`, which CBS gave for a `<cbs>` rule.
fn compiled(patterns: &mut PatternCache, entry: &PlanEntry, pattern: &[u16], budget: &Budget) -> Result<Compiled, StageError> {
    match &entry.compiled { Some(compiled) => Ok(compiled.clone()), None => Ok(patterns.get_or_compile(pattern, &entry.flags, budget)?.0) }
}

pub(crate) fn parses_cache_pattern(script: &CustomScript) -> bool {
    if let Some(flag) = script.flag.as_unicode() { return flag.contains("<cbs>"); }
    let units: Vec<u16> = script.flag.units().collect();
    script::find(&units, &ascii("<cbs>"), 0).is_some()
}

/// The data between operations, as text, UTF-16 units or both; each form is built only when an operation needs it.
struct Data {
    text: Option<Text>,
    units: Option<Units16>,
    /// [`Self::has_cbs_syntax`], once it was asked.
    cbs: Option<bool>,
}

impl Data {
    fn from_text(text: Text) -> Self { Self { text: Some(text), units: None, cbs: None } }
    fn from_units(units: Vec<u16>, budget: &Budget) -> Result<Self, StageError> { Ok(Self::from_units16(Units16::from_vec(units, budget)?)) }
    fn from_units16(units: Units16) -> Self { Self { text: None, units: Some(units), cbs: None } }

    fn units(&mut self, budget: &Budget) -> Result<&[u16], StageError> {
        if self.units.is_none() { self.units = Some(Units16::of(self.text.as_ref().expect("data"), budget)?); }
        Ok(&self.units.as_ref().expect("units").data)
    }

    fn into_units(mut self, budget: &Budget) -> Result<Units16, StageError> {
        self.units(budget)?;
        Ok(self.units.take().expect("units"))
    }

    fn text(&mut self, budget: &Budget) -> Result<&Text, StageError> {
        if self.text.is_none() { self.text = Some(Text::from_units(&self.units.as_ref().expect("data").data, budget)?); }
        Ok(self.text.as_ref().expect("text"))
    }

    fn into_text(mut self, budget: &Budget) -> Result<Text, StageError> {
        self.text(budget)?;
        Ok(self.text.take().expect("text"))
    }

    fn has_cbs_syntax(&mut self, budget: &Budget) -> Result<bool, StageError> {
        if let Some(known) = self.cbs { return Ok(known); }
        let found = match self.text.as_ref().and_then(Text::as_unicode) {
            Some(view) => has_cbs_syntax_str(view),
            None => has_cbs_syntax(self.units(budget)?),
        };
        self.cbs = Some(found);
        Ok(found)
    }

    /// Whether both hold the same text, compared in a form that both have.
    fn equals(&mut self, other: &mut Self, budget: &Budget) -> Result<bool, StageError> {
        if let (Some(left), Some(right)) = (&self.units, &other.units) { return Ok(left.data == right.data); }
        Ok(self.text(budget)? == other.text(budget)?)
    }

    fn copy(&self, budget: &Budget) -> Result<Self, StageError> {
        let copy = match (&self.text, &self.units) {
            (Some(text), _) => Self::from_text(text.copy(budget)?),
            (None, Some(units)) => {
                budget.work(units.data.len())?;
                let mut copy = Units16::with_capacity(units.data.len(), budget)?;
                copy.data.extend_from_slice(&units.data);
                Self::from_units16(copy)
            }
            (None, None) => unreachable!("data"),
        };
        Ok(Self { cbs: self.cbs, ..copy })
    }
}

/// What a run carries from rule to rule, across a host request too.
#[derive(Default)]
struct RunState {
    context: TextContext,
    prompt_index: Option<usize>,
    effects: Vec<Effect>,
    emotion_changed: bool,
    /// The same text at the same place again. Its emotions were reported then.
    repeated: bool,
    /// [`ScriptRunnerConfig::message_count`] as the run stands; `None` once a Lua listener changed the messages in a way
    /// the runner does not count.
    messages: Option<usize>,
    /// The first Lua listener write the processor refused. CBS after it would read a conversation the processor was
    /// not told of, so the run fails where CBS next runs.
    stale: Option<StageError>,
}

/// What [`Run::execute`] leaves for the rule loop.
enum Outcome { Keep, Data(Data), Read(Arc<CompiledPattern>) }

struct Run<'a, P> {
    config: &'a ScriptRunnerConfig,
    output_limits: Option<&'a OutputLimits>,
    processor: &'a mut P,
    patterns: &'a mut PatternCache,
    report: &'a mut RunReport,
    budget: &'a Budget,
    mode: ScriptMode,
    state: RunState,
}

impl<P: TextProcessor> Run<'_, P> {
    /// Records a failure that skips its rule; any other failure ends the run.
    fn skip_rule(&mut self, entry: &PlanEntry, error: StageError) -> Result<(), StageError> {
        let declined = self.config.skip_declined && matches!(error, StageError::Unsupported(_));
        if !declined && !skips_rule(&error) { return Err(error); }
        self.report.declined |= declined;
        if let (Some(limits), StageError::Limit(_)) = (self.output_limits, &error) { limits.record(self.mode, entry, &self.report.untold); }
        self.report.skipped.push(SkippedRule { rule: entry.source_index, mode: self.mode, error });
        Ok(())
    }

    /// Keeps a search of `text` that ran out of time for the later sends.
    fn remember(&mut self, entry: &PlanEntry, text: &[u16], error: &StageError) {
        if let Some(limits) = self.output_limits.filter(|_| ran_out_of_time(error)) {
            limits.stop(OutputRule::script(self.mode, entry), Some((text, false)), &self.report.untold);
        }
    }

    /// Whether a limit stopped the rule before, on any text of this send or on this one in an earlier send.
    fn left_out(&mut self, entry: &PlanEntry, data: &mut Data) -> Result<bool, StageError> {
        let Some(limits) = self.output_limits else { return Ok(false) };
        if limits.skipped(self.mode, entry, &self.report.untold) { return Ok(true); }
        let holds = limits.memory.holds_rule(|rule| rule.is_script(self.mode, entry));
        Ok(holds && self.ran_out_before(entry, data.units(self.budget)?))
    }

    /// Whether a search of `text` ran out of time in an earlier send.
    fn ran_out_before(&mut self, entry: &PlanEntry, text: &[u16]) -> bool {
        let Some(limits) = self.output_limits else { return false };
        limits.memory.holds(|rule| rule.is_script(self.mode, entry), text, false).map(|told| limits.hear(told, &self.report.untold)).is_some()
    }

    /// `parseCbs(value)`, which returns CBS-free text unchanged.
    fn parse(&mut self, data: Data) -> Result<Data, StageError> {
        self.parse_cbs(data, false)
    }

    fn preserves_unserved(&self) -> bool { self.mode == ScriptMode::EditOutput && self.config.preserve_unserved_output }

    fn parse_output_data(&mut self, data: Data) -> Result<Data, StageError> {
        self.parse_script(data, self.preserves_unserved())
    }

    /// `runScriptCbsPasses`: `value` through CBS again while the result still changes and holds CBS.
    fn parse_script(&mut self, mut data: Data, preserve_unserved: bool) -> Result<Data, StageError> {
        for _ in 0..MAX_SCRIPT_CBS_PASSES {
            let Some(mut next) = self.parse_pass(&mut data, preserve_unserved)? else { return Ok(data) };
            if !next.has_cbs_syntax(self.budget)? || next.equals(&mut data, self.budget)? { return Ok(next); }
            data = next;
        }
        Ok(data)
    }

    /// The pattern of a `<cbs>` rule as the cache key takes it.
    fn parse_key_pattern(&mut self, pattern: &[u16]) -> Result<Data, StageError> {
        self.parse_cbs(Data::from_units(pattern.to_vec(), self.budget)?, self.config.skip_declined || self.preserves_unserved())
    }

    /// The pattern of a `<cbs>` rule as the search takes it. A reply goes on without a rule whose pattern the
    /// processor cannot evaluate, as without a rule past a search limit.
    fn parse_pattern(&mut self, pattern: &[u16]) -> Result<Data, StageError> {
        let pattern = Data::from_units(pattern.to_vec(), self.budget)?;
        let skips = self.preserves_unserved() && self.state.stale.is_none();
        match self.parse(pattern) {
            Err(error) if skips && unserved(&error) => {
                self.budget.work(1)?;
                Err(StageError::Limit(Cow::Borrowed("regex-pattern-cbs")))
            }
            parsed => parsed,
        }
    }

    fn parse_cbs(&mut self, mut data: Data, preserve_unserved: bool) -> Result<Data, StageError> {
        Ok(self.parse_pass(&mut data, preserve_unserved)?.unwrap_or(data))
    }

    /// `parseCbs(value)` as new data; `None` when it stays as it is without a call or because nothing serves its CBS.
    fn parse_pass(&mut self, data: &mut Data, preserve_unserved: bool) -> Result<Option<Data>, StageError> {
        if !data.has_cbs_syntax(self.budget)? { return Ok(None); }
        if let Some(error) = &self.state.stale { return Err(error.clone()); }
        let input = data.text(self.budget)?;
        let output = match self.processor.process(input, &self.state.context, self.budget) {
            Ok(output) => output,
            Err(error) if preserve_unserved && unserved(&error) => {
                self.budget.work(1)?;
                self.report.declined |= self.config.skip_declined;
                self.report.cbs_limited |= matches!(error, StageError::Limit(_));
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        self.state.effects.extend(output.effects);
        Ok(Some(Data::from_text(output.text)))
    }

    /// `generateScriptCacheKey`.
    fn cache_key(&mut self, plan: &ModePlan, mode: ScriptMode, data: &mut Data) -> Result<Units16, StageError> {
        let budget = self.budget;
        let separator = ascii("|||");
        let chat = ascii(&self.state.context.chat_index.to_string());
        let input = data.units(budget)?;
        let mut key = Units16::with_capacity(input.len() + 2 * separator.len() + mode_name(mode).len(), budget)?;
        key.extend(input, budget)?;
        key.extend(&separator, budget)?;
        key.extend(&ascii(mode_name(mode)), budget)?;
        key.extend(&separator, budget)?;
        for part in &plan.key {
            if let Some(pattern) = &part.cbs_pattern {
                let mut pattern = self.parse_key_pattern(pattern)?;
                key.extend(pattern.units(budget)?, budget)?;
            }
            key.extend(&part.before_chat, budget)?;
            key.extend(&chat, budget)?;
            key.extend(&part.after_chat, budget)?;
        }
        Ok(key)
    }

    fn record(&mut self, entry: &PlanEntry, engine: EngineClass) {
        let used = EngineUse { stage: EngineStage::Script(entry.source_index), engine };
        if self.report.engines.last() != Some(&used) { self.report.engines.push(used); }
    }

    fn test(&mut self, entry: &PlanEntry, compiled: &CompiledPattern, data: &mut Data) -> Result<bool, StageError> {
        if compiled.has_safe_plan() {
            if let Some((safe, view)) = compiled.safe_for(data.text(self.budget)?) {
                self.budget.work(view.len())?;
                if let Some(matched) = safe.is_match(view) {
                    self.record(entry, EngineClass::Rust);
                    return Ok(matched);
                }
            }
        }
        let units = data.units(self.budget)?;
        compiled.admit(units)?;
        let matched = compiled.test(units, self.config.match_limits, self.budget)?;
        self.record(entry, regress_engine());
        Ok(matched)
    }

    /// `data.replace(regex, template)` as new data, `None` when nothing matched; `data` itself only gains the forms the
    /// search reads.
    fn replace(&mut self, entry: &PlanEntry, compiled: &CompiledPattern, data: &mut Data, template: &[u16]) -> Result<Option<Data>, StageError> {
        if compiled.has_safe_plan() {
            let replaced = compiled.replace_text(data.text(self.budget)?, template, self.config.match_limits, self.budget)?;
            if !matches!(replaced, Replaced::Declined) { self.record(entry, EngineClass::Rust); }
            match replaced {
                Replaced::Same => return Ok(None),
                Replaced::New(text) => return Ok(Some(Data::from_text(text))),
                Replaced::Declined => {}
            }
        }
        let units = data.units(self.budget)?;
        compiled.admit(units)?;
        let output = compiled.replace_units(units, template, self.config.match_limits, self.budget)?;
        self.record(entry, regress_engine());
        Ok(output.map(Data::from_units16))
    }

    /// The data after a rule replaced its matches in `data`. CBS reads it only when that changed the text.
    fn replaced(&mut self, entry: &PlanEntry, compiled: &CompiledPattern, data: &mut Data) -> Result<Outcome, StageError> {
        let Some(mut replaced) = self.replace(entry, compiled, data, &entry.replacement)? else { return Ok(Outcome::Keep) };
        if replaced.has_cbs_syntax(self.budget)? && replaced.equals(data, self.budget)? { return Ok(Outcome::Keep); }
        self.parse_output_data(replaced).map(Outcome::Data)
    }

    /// The text a directive made of `data`, which CBS reads as the text of a replacement. A failure of that CBS keeps the
    /// text as the directive made it.
    fn directed(&mut self, entry: &PlanEntry, data: &mut Data, mut made: Data) -> Result<Outcome, StageError> {
        if !made.has_cbs_syntax(self.budget)? { return Ok(Outcome::Data(made)); }
        if made.equals(data, self.budget)? { return Ok(Outcome::Keep); }
        let unparsed = made.copy(self.budget)?;
        match self.parse_output_data(made) {
            Ok(parsed) => Ok(Outcome::Data(parsed)),
            Err(error) => self.skip_rule(entry, error).map(|()| Outcome::Data(unparsed)),
        }
    }

    /// The data without the matches of a rule that matches.
    fn removed(&mut self, entry: &PlanEntry, compiled: &CompiledPattern, data: &mut Data) -> Result<Data, StageError> {
        match self.replace(entry, compiled, data, &[])? { Some(replaced) => Ok(replaced), None => data.copy(self.budget) }
    }

    /// `matchAll` for a global pattern, otherwise `[input.match(regex)]`, as `@@move_top`/`@@move_bottom` read it,
    /// with the charge that covers the copies.
    fn move_matches(&mut self, entry: &PlanEntry, compiled: &CompiledPattern, data: &mut Data) -> Result<(Vec<MoveMatch>, Held), StageError> {
        let budget = self.budget;
        let units = data.units(budget)?;
        compiled.admit(units)?;
        let names = compiled.names();
        let mut found = Vec::new();
        let mut held = Held::new(0, budget)?;
        let mut bytes = 0usize;
        compiled.each_match(units, self.config.match_limits, budget, |groups| {
            let view = UnitMatch { input: units, groups, names };
            let captured: usize = groups.iter().flatten().map(|range| range.len()).sum();
            let named: usize = names.iter().map(|(name, _)| name.len() + view.named(name).map_or(0, |range| range.len())).sum();
            budget.work(captured + named + 1)?;
            bytes = bytes.saturating_add(std::mem::size_of::<MoveMatch>() + groups.len() * std::mem::size_of::<Option<Vec<u16>>>()
                + names.len() * std::mem::size_of::<(Vec<u16>, Option<Vec<u16>>)>() + 2 * (captured + named));
            held.cover(bytes.saturating_add(found.capacity().max(1) * std::mem::size_of::<MoveMatch>()), budget)?;
            let values: Vec<Option<Vec<u16>>> = groups.iter().map(|group| group.clone().map(|range| units[range].to_vec())).collect();
            let named = (!names.is_empty())
                .then(|| names.iter().map(|(name, _)| (name.clone(), view.named(name).map(|range| units[range].to_vec()))).collect());
            found.push(MoveMatch { values, groups: named });
            Ok(())
        })?;
        self.record(entry, regress_engine());
        Ok((found, held))
    }

    /// `executeScript` for one plan entry.
    fn execute(&mut self, entry: &PlanEntry, data: &mut Data, chat_index: i64) -> Result<Outcome, StageError> {
        if entry.pattern.is_empty() { return Ok(Outcome::Keep); }
        if self.left_out(entry, data)? { return Ok(Outcome::Keep); }
        let budget = self.budget;
        let pattern = if entry.dynamic_pattern {
            let mut pattern = self.parse_pattern(&entry.pattern)?;
            let pattern = pattern.units(budget)?.to_vec();
            Cow::Owned(pattern)
        } else { Cow::Borrowed(&entry.pattern[..]) };
        let compiled: Arc<CompiledPattern> = match compiled(self.patterns, entry, &pattern, budget)? {
            Ok(compiled) => compiled,
            Err(CompileError::Syntax) => return Err(invalid("regex-syntax")),
            Err(CompileError::Unsupported(name)) if self.config.skip_limited => {
                return Err(StageError::Limit(Cow::Borrowed(if name == "regex_nesting_depth" { "regex-nesting-depth" } else { name })));
            }
            Err(CompileError::Unsupported(name)) => return Err(unsupported(name)),
        };
        let replacement = &entry.replacement;
        if !(script::starts_with(replacement, "@@") || !entry.actions.is_empty()) {
            return self.replaced(entry, &compiled, data);
        }
        if !self.test(entry, &compiled, data)? {
            if directives::repeats_back(entry, chat_index) { return Ok(Outcome::Read(compiled)); }
            return Ok(Outcome::Keep);
        }
        match directives::on_match(entry, chat_index) {
            Directive::Emotion => {
                let name = directives::emotion_name(entry, budget)?;
                let image = match &self.config.emotions {
                    Some(emotions) => emotions.iter().find(|(candidate, _)| candidate.equals(&name))
                        .map(|(_, image)| image.copy(budget)).transpose()?,
                    None => None,
                };
                if image.is_some() && !self.state.repeated {
                    self.state.emotion_changed = true;
                    self.report.emotions.push(EmotionEvent { name, image });
                }
                Ok(Outcome::Keep)
            }
            // `chat.message[chatID].data = data` with the rule input, which throws for a message that does not exist;
            // a capture context writes nothing.
            Directive::Inject => {
                let replaced = self.removed(entry, &compiled, data)?;
                if self.config.capture_context { return self.directed(entry, data, replaced); }
                let index = self.state.prompt_index.or_else(|| usize::try_from(chat_index).ok())
                    .ok_or_else(|| invalid("inject-message"))?;
                let Some(length) = self.state.messages else { return Err(unsupported("@@inject")) };
                if index >= length { return Err(invalid("inject-message")); }
                let input = data.text(budget)?.copy(budget)?;
                let edit = Effect::Message(MessageEdit::SetData { index: index as f64, data: Value::Text(input) });
                // Later rules in the same operation read the edited chat through CBS.
                if self.mode != ScriptMode::EditInput { self.processor.apply(&edit, budget)?; }
                self.state.effects.push(edit);
                self.directed(entry, data, replaced)
            }
            directive @ (Directive::MoveTop | Directive::MoveBottom) => {
                let (found, _held) = self.move_matches(entry, &compiled, data)?;
                let mut current = self.removed(entry, &compiled, data)?.into_units(budget)?;
                for found in &found {
                    let output = directives::move_output(replacement, found);
                    let length = output.len() + current.data.len() + 1;
                    budget.work(length)?;
                    let mut next = Units16::with_capacity(length, budget)?;
                    let (first, second) = if directive == Directive::MoveTop { (&output, &current.data) } else { (&current.data, &output) };
                    next.data.extend_from_slice(first);
                    next.data.push(10);
                    next.data.extend_from_slice(second);
                    current = next;
                }
                self.directed(entry, data, Data::from_units16(current))
            }
            Directive::Replace => self.replaced(entry, &compiled, data),
        }
    }

    /// The rest of a `@@repeat_back` once the host has read `lastChat`:
    /// ```js
    /// const r = await regex('match', lastChat)
    /// if(!r) return
    /// if(!v){ data = data + r[0] }
    /// else if(r[0]){ switch(v){ case 'end': ... case 'start': ... case 'end_nl': ... case 'start_nl': ... } }
    /// ```
    /// A source that is not text and a failed read throw, which keeps the rule input.
    fn repeat_back(&mut self, entry: &PlanEntry, compiled: &CompiledPattern, data: &mut Data, source: Source) -> Result<Outcome, StageError> {
        let budget = self.budget;
        let source = match source {
            Source::Text(text) => Units16::of(&text, budget)?,
            Source::Other => return Err(invalid("repeat-back-source")),
            Source::Failed(message) => return Err(StageError::Host(message)),
        };
        compiled.admit(&source.data)?;
        if self.ran_out_before(entry, &source.data) { return Ok(Outcome::Keep); }
        let found = compiled.exec(&source.data, 0, self.config.match_limits, budget).inspect_err(|error| self.remember(entry, &source.data, error))?;
        self.record(entry, regress_engine());
        let Some(groups) = found else { return Ok(Outcome::Keep) };
        let matched = &source.data[groups[0].clone().expect("whole match")];
        // `outScript.split(' ', 2)[1]`, where an empty position reads as none.
        let position = directives::repeat_back_position(entry).filter(|position| !position.is_empty()).map(String::from_utf16_lossy);
        let (at_start, newline) = match position.as_deref() {
            None => (false, false),
            Some(_) if matched.is_empty() => return Ok(Outcome::Keep),
            Some("end") => (false, false),
            Some("start") => (true, false),
            Some("end_nl") => (false, true),
            Some("start_nl") => (true, true),
            Some(_) => return Ok(Outcome::Keep),
        };
        let current = data.units(budget)?;
        let length = current.len() + matched.len() + usize::from(newline);
        budget.work(length)?;
        let mut next = Units16::with_capacity(length, budget)?;
        let (first, second) = if at_start { (matched, current) } else { (current, matched) };
        next.data.extend_from_slice(first);
        if newline { next.data.push(10); }
        next.data.extend_from_slice(second);
        self.directed(entry, data, Data::from_units16(next))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use risunest_ir::budget::{Limits, OwnedVec};
    use risunest_ir::chat::MessageRole;
    use risunest_ir::stage::TextOutput;
    use sha2::{Digest, Sha256};
    use std::collections::BTreeMap;
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    const CASES: &[u8] = include_bytes!("../../../../tests/fixtures/rust-core/regex/scripts.cases.json");
    const EXPECTED: &[u8] = include_bytes!("../../../../tests/fixtures/rust-core/regex/scripts.expected.json");

    fn budget() -> Budget {
        Budget::new(Limits { max_owned_bytes: 1 << 29, max_json_bytes: 1 << 24, max_text_units: 1 << 23, max_values: 1 << 22,
            max_depth: 64, max_work: 1 << 40 }, Arc::new(AtomicBool::new(false))).unwrap()
    }
    fn units(value: &str) -> Vec<u16> { value.encode_utf16().collect() }

    /// CBS is out of scope for these fixtures, so any CBS text fails the run.
    struct NoCbs;
    impl TextProcessor for NoCbs {
        fn process(&mut self, _: &Text, _: &TextContext, _: &Budget) -> Result<TextOutput, StageError> { Err(unsupported("cbs")) }
        fn apply(&mut self, _: &Effect, _: &Budget) -> Result<(), StageError> { Ok(()) }
    }

    fn field<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
        value.object()?.iter().find(|(name, _)| name.equals_ascii(key.as_bytes())).map(|(_, value)| value)
    }
    fn text_units(value: &Value) -> Vec<u16> { match value { Value::Text(text) => text.units().collect(), other => panic!("not text: {other:?}") } }
    fn string(value: &Value) -> String { String::from_utf16_lossy(&text_units(value)) }
    fn number(value: &Value) -> f64 { match value { Value::Number(number) => *number, other => panic!("not a number: {other:?}") } }
    fn boolean(value: Option<&Value>) -> bool { matches!(value, Some(Value::Bool(true))) }
    fn list(value: Option<&Value>) -> &[Value] { value.and_then(Value::array).unwrap_or(&[]) }
    fn lossy(text: &Text) -> String { String::from_utf16_lossy(&text.units().collect::<Vec<_>>()) }

    fn sha256(units: &[u16]) -> String {
        let bytes: Vec<u8> = units.iter().flat_map(|unit| unit.to_le_bytes()).collect();
        Sha256::digest(&bytes).iter().map(|byte| format!("{byte:02x}")).collect()
    }
    /// The oracle's `record`: the text itself up to 4096 units, otherwise its length and digest. Lone surrogates are
    /// compared through `{:?}` of the units so they cannot collapse into U+FFFD.
    fn recorded(units: &[u16]) -> String {
        if units.len() <= 4096 { format!("{units:?}") } else { format!("{}:{}", units.len(), sha256(units)) }
    }
    fn expected_recorded(value: &Value) -> String {
        match value {
            Value::Text(_) => recorded(&text_units(value)),
            _ => format!("{}:{}", number(field(value, "length").unwrap()), string(field(value, "sha256").unwrap())),
        }
    }

    fn input(value: &Value) -> Vec<u16> {
        match value {
            Value::Text(_) => text_units(value),
            _ => text_units(field(value, "repeat").unwrap()).repeat(number(field(value, "times").unwrap()) as usize),
        }
    }

    fn mode(value: &Value, budget: &Budget) -> ScriptMode { script::parse_mode(&Text::from_units(&text_units(value), budget).unwrap()).unwrap() }

    fn reply(value: Option<&Value>, budget: &Budget) -> HostReply {
        let Some(value) = value else { return HostReply::Value(Value::Undefined) };
        if let Some(text) = field(value, "value") { return HostReply::Value(Value::Text(Text::from_units(&text_units(text), budget).unwrap())); }
        if field(value, "null").is_some() { return HostReply::Value(Value::Null); }
        if let Some(message) = field(value, "throw") { return HostReply::Failed { message: Text::from_units(&text_units(message), budget).unwrap() }; }
        HostReply::Value(Value::Undefined)
    }

    fn text(value: &Value, budget: &Budget) -> Text { Text::from_units(&text_units(value), budget).unwrap() }

    /// The case's `luaEffects` as the Lua host reports them.
    fn lua_effect(value: &Value, budget: &Budget) -> Effect {
        let (name, args) = &value.object().unwrap()[0];
        let arg = |index: usize| &args.array().unwrap()[index];
        Effect::Message(match string(&Value::Text(name.copy(budget).unwrap())).as_str() {
            "setChat" => MessageEdit::SetData { index: number(arg(0)), data: Value::Text(text(arg(1), budget)) },
            "addChat" => MessageEdit::Append { role: if string(arg(0)) == "user" { MessageRole::User } else { MessageRole::Char }, data: Value::Text(text(arg(1), budget)),
                chat_id: Text::from_str("lua", budget).unwrap() },
            "removeChat" => MessageEdit::Remove { index: number(args) },
            "cutChat" => MessageEdit::Cut { start: number(arg(0)), end: args.array().unwrap().get(1).map(number) },
            other => panic!("unknown Lua effect {other}"),
        })
    }

    fn lua_reply(run: &Value, budget: &Budget) -> HostReply {
        let reply = reply(field(run, "lua"), budget);
        let Some(effects) = field(run, "luaEffects") else { return reply };
        let HostReply::Value(value) = reply else { panic!("a Lua reply that throws has no writes") };
        HostReply::Lua(LuaReply { value, effects: list(Some(effects)).iter().map(|effect| lua_effect(effect, budget)).collect(), stop_sending: false })
    }

    /// The selected chat's messages as `(role, data)`, which the replay edits the way the owner applies the effects.
    type Messages = Vec<(String, Vec<u16>)>;

    fn initial_messages(case: &Value) -> Messages {
        let chat = field(case, "chat");
        list(chat.and_then(|chat| field(chat, "messages"))).iter()
            .map(|message| (string(field(message, "role").unwrap()), text_units(field(message, "data").unwrap()))).collect()
    }

    fn slice_index(value: f64, length: usize) -> usize {
        if value.is_nan() { 0 } else if value < 0.0 { (length as f64 + value.trunc()).max(0.0) as usize } else { value.trunc().min(length as f64) as usize }
    }

    fn apply_message_effects(messages: &mut Messages, effects: &[Effect]) {
        for effect in effects {
            let Effect::Message(edit) = effect else { panic!("unexpected effect {effect:?}") };
            match edit {
                MessageEdit::SetData { index, data: Value::Text(data) } => {
                    let message = messages.get_mut(*index as usize).expect("an @@inject index the runner checked");
                    message.1 = data.units().collect();
                }
                MessageEdit::Append { role, data: Value::Text(data), .. } => {
                    messages.push((if *role == MessageRole::User { "user" } else { "char" }.into(), data.units().collect()));
                }
                MessageEdit::Remove { index } => {
                    let index = slice_index(*index, messages.len());
                    if index < messages.len() { messages.remove(index); }
                }
                MessageEdit::Cut { start, end } => {
                    let length = messages.len();
                    let (start, end) = (slice_index(*start, length), end.map_or(length, |end| slice_index(end, length)));
                    *messages = if start < end { messages[start..end].to_vec() } else { Vec::new() };
                }
                other => panic!("unexpected message edit {other:?}"),
            }
        }
    }

    fn recorded_messages(messages: &Messages) -> Vec<String> {
        messages.iter().map(|(role, data)| format!("{role}|{}", recorded(data))).collect()
    }

    fn expected_messages(result: &Value) -> Vec<String> {
        list(field(result, "messages")).iter()
            .map(|message| format!("{}|{}", string(field(message, "role").unwrap()), expected_recorded(field(message, "data").unwrap()))).collect()
    }

    /// The reply to the `n`th conversation read of a run, from what TS found there.
    fn read_reply(result: Option<&Value>, n: usize, budget: &Budget) -> HostReply {
        let Some(read) = result.and_then(|result| list(field(result, "reads")).get(n)) else {
            return HostReply::Unsupported(Cow::Borrowed("oracle-read-tape-exhausted"));
        };
        if let Some(source) = field(read, "source") { return HostReply::Value(Value::Text(text(source, budget))); }
        if let Some(message) = field(read, "error") { return HostReply::Failed { message: text(message, budget) }; }
        HostReply::Value(Value::Undefined)
    }

    type Emotions = Option<Vec<(String, String, f64)>>;

    /// The `CharEmotion` update `processScriptFull` makes for one matching `@@emo` script, with `Date.now()` at 1000.
    fn apply_emotion(state: &mut Emotions, event: &EmotionEvent) {
        let image = event.image.as_ref().expect("emotion event has an image");
        let entries = state.get_or_insert_with(Vec::new);
        if entries.len() > 4 { entries.remove(0); }
        entries.push((lossy(&event.name), lossy(image), 1000.0));
    }

    fn expected_emotions(value: Option<&Value>) -> Emotions {
        match value {
            None | Some(Value::Null) => None,
            Some(value) => Some(list(Some(value)).iter().map(|entry| {
                let entry = entry.array().unwrap();
                (string(&entry[0]), string(&entry[1]), number(&entry[2]))
            }).collect()),
        }
    }

    struct Observed { outcome: Result<ScriptOutput, StageError>, lua: Vec<String>, hooks: Vec<String>, reads: Vec<i64> }

    fn drive(runner: &mut Runner<NoCbs>, run: &Value, result: Option<&Value>, input: Vec<u16>, budget: &Budget) -> Observed {
        let mode = mode(field(run, "mode").unwrap(), budget);
        let chat_index = field(run, "chatIndex").map_or(-1, |value| number(value) as i64);
        let role = field(run, "role").map(|role| Text::from_units(&text_units(role), budget).unwrap());
        let request = ScriptRequest { mode, input: Text::from_units(&input, budget).unwrap(), chat_index,
            conditions: CbsConditions { first_message: None, chat_role: role } };
        let (mut lua, mut hooks, mut reads) = (Vec::new(), Vec::new(), Vec::new());
        let mut hook_index: BTreeMap<&'static str, usize> = BTreeMap::new();
        let mut step = runner.run(request, budget);
        let outcome = loop {
            match step {
                Ok(Step::Done(output)) => break Ok(output),
                Err(error) => break Err(error),
                Ok(Step::NeedsHost(HostRequest::Lua { trigger: LuaTrigger::Edit { index }, mode: LuaMode::Script(mode), payload: Value::Text(payload), .. })) => {
                    let index = index.map_or("undefined".into(), |index| index.to_string());
                    lua.push(format!("{}|{}|{index}", mode_name(mode), recorded(&payload.units().collect::<Vec<_>>())));
                    step = runner.resume(lua_reply(run, budget), budget);
                }
                Ok(Step::NeedsHost(HostRequest::PluginHook { kind: PluginHookKind::Script(mode), payload: Value::Text(payload) })) => {
                    let index = hook_index.entry(mode_name(mode)).or_default();
                    hooks.push(format!("{}|{}|{}", mode_name(mode), *index, recorded(&payload.units().collect::<Vec<_>>())));
                    *index += 1;
                    let replies = list(field(run, "hooks"));
                    step = runner.resume(reply(replies.get(hooks.len() - 1), budget), budget);
                }
                Ok(Step::NeedsHost(HostRequest::Conversation(ConversationRead::RepeatBackSource { chat_index }))) => {
                    reads.push(chat_index);
                    step = runner.resume(read_reply(result, reads.len() - 1, budget), budget);
                }
                Ok(Step::NeedsHost(other)) => panic!("unexpected host request {other:?}"),
            }
        };
        Observed { outcome, lua, hooks, reads }
    }

    fn config(case: &Value, budget: &Budget) -> ScriptRunnerConfig {
        let scripts = list(field(case, "preset")).iter().chain(list(field(case, "scripts")))
            .map(|value| CustomScript::from_value(value, budget).unwrap()).collect();
        let mut config = ScriptRunnerConfig::new(scripts);
        config.capture_context = boolean(field(case, "capture"));
        config.lua_listeners = boolean(field(case, "lua"));
        for (name, count) in field(case, "hooks").and_then(Value::object).unwrap_or(&[]) {
            let count = number(count) as usize;
            match mode(&Value::Text(name.copy(budget).unwrap()), budget) {
                ScriptMode::EditInput => config.plugin_hooks.edit_input = count,
                ScriptMode::EditOutput => config.plugin_hooks.edit_output = count,
                ScriptMode::EditProcess => config.plugin_hooks.edit_process = count,
                ScriptMode::EditDisplay => config.plugin_hooks.edit_display = count,
            }
        }
        config.emotions = match field(case, "emotions") {
            Some(Value::Null) => None,
            value => Some(list(value).iter().map(|pair| {
                let pair = pair.array().unwrap();
                (Text::from_units(&text_units(&pair[0]), budget).unwrap(), Text::from_units(&text_units(&pair[1]), budget).unwrap())
            }).collect()),
        };
        config.result_cache = field(case, "cache").is_none();
        config
    }

    struct Tally { matched_cases: usize, matched_runs: usize, unsupported: BTreeMap<String, usize>, mismatches: Vec<String> }

    fn replay_run(runner: &mut Runner<NoCbs>, run: &Value, result: &Value, emotions: &mut Emotions, messages: &mut Messages, label: &str,
        tally: &mut Tally) -> bool {
        let budget = budget();
        assert!(runner.set_message_count(Some(messages.len())));
        if let Some(fill) = field(run, "fill") {
            let base = input(field(run, "input").unwrap());
            let (mut outputs, mut changed) = (Vec::new(), 0.0);
            for index in 0..number(fill) as usize {
                let observed = drive(runner, run, None, [base.clone(), units(&index.to_string())].concat(), &budget);
                let output = observed.outcome.unwrap_or_else(|error| panic!("{label}: fill run failed: {error:?}"));
                for event in &runner.report().emotions { apply_emotion(emotions, event); }
                let data: Vec<u16> = output.text.units().collect();
                outputs.push(if data.len() <= 4096 { String::from_utf16_lossy(&data) } else { sha256(&data) });
                if output.emotion_changed { changed += 1.0; }
            }
            let actual = (outputs.join("\u{1}"), changed);
            let wanted = (string(field(result, "filled").unwrap()), number(field(result, "emoChangedCount").unwrap()));
            if actual == wanted { tally.matched_runs += 1; return true; }
            tally.mismatches.push(format!("{label}: fill {actual:?} != {wanted:?}"));
            return false;
        }
        let observed = drive(runner, run, Some(result), input(field(run, "input").unwrap()), &budget);
        if let Some(name) = field(run, "unsupported") {
            let name = string(name);
            match &observed.outcome {
                Err(StageError::Unsupported(actual)) if *actual == name => *tally.unsupported.entry(name).or_default() += 1,
                other => tally.mismatches.push(format!("{label}: expected Unsupported({name}), got {:?}", other.as_ref().map(|output| lossy(&output.text)))),
            }
            return false;
        }
        // Every rule runs, in an order of its own.
        if boolean(field(run, "anyOrder")) {
            let sorted = |text: Vec<u16>| { let mut text = text; text.sort_unstable(); text };
            let actual = sorted(observed.outcome.unwrap().text.units().collect());
            if actual == sorted(units(&string(field(result, "data").unwrap()))) { tally.matched_runs += 1; return true; }
            tally.mismatches.push(format!("{label}: other rules ran: {}", String::from_utf16_lossy(&actual)));
            return false;
        }
        for event in &runner.report().emotions { apply_emotion(emotions, event); }
        if let Ok(output) = &observed.outcome { apply_message_effects(messages, &output.effects); }
        let actual = match &observed.outcome {
            Ok(output) => format!("data={} emo={}", recorded(&output.text.units().collect::<Vec<_>>()), output.emotion_changed),
            // The report keeps the same message as the error.
            Err(StageError::Host(message)) if runner.report().host_failure.as_ref().is_some_and(|failure| failure.units().eq(message.iter().copied())) =>
                format!("error={}", String::from_utf16_lossy(message)),
            Err(error) => format!("stage-error={error:?}"),
        };
        let wanted = match field(result, "error") {
            Some(message) => format!("error={}", string(message)),
            None => format!("data={} emo={}", expected_recorded(field(result, "data").unwrap()), boolean(field(result, "emoChanged"))),
        };
        let wanted_lua: Vec<String> = list(field(result, "lua")).iter().map(|call| {
            let index = field(call, "index").map_or("undefined".into(), |index| (number(index) as i64).to_string());
            format!("{}|{}|{index}", string(field(call, "mode").unwrap()), expected_recorded(field(call, "data").unwrap()))
        }).collect();
        let wanted_hooks: Vec<String> = list(field(result, "hooks")).iter().map(|call| format!("{}|{}|{}", string(field(call, "mode").unwrap()),
            number(field(call, "hook").unwrap()), expected_recorded(field(call, "data").unwrap()))).collect();
        let wanted_emotions = expected_emotions(field(result, "emotions"));
        let mut problems = Vec::new();
        if actual != wanted { problems.push(format!("{actual} != {wanted}")); }
        if observed.lua != wanted_lua { problems.push(format!("lua {:?} != {wanted_lua:?}", observed.lua)); }
        if observed.hooks != wanted_hooks { problems.push(format!("hooks {:?} != {wanted_hooks:?}", observed.hooks)); }
        if *emotions != wanted_emotions { problems.push(format!("emotions {emotions:?} != {wanted_emotions:?}")); }
        let (actual_messages, wanted_messages) = (recorded_messages(messages), expected_messages(result));
        if actual_messages != wanted_messages { problems.push(format!("messages {actual_messages:?} != {wanted_messages:?}")); }
        let wanted_reads = list(field(result, "reads")).len();
        if observed.reads.len() != wanted_reads { problems.push(format!("reads {:?} != {wanted_reads} reads", observed.reads)); }
        if problems.is_empty() { tally.matched_runs += 1; return true; }
        tally.mismatches.push(format!("{label}: {}", problems.join("; ")));
        false
    }

    #[test]
    fn replays_process_script_full_oracle() {
        let setup = budget();
        let digest: String = Sha256::digest(CASES).iter().map(|byte| format!("{byte:02x}")).collect();
        let cases = risunest_ir::parse_json(std::str::from_utf8(CASES).unwrap(), &setup).unwrap();
        let expected = risunest_ir::parse_json(std::str::from_utf8(EXPECTED).unwrap(), &setup).unwrap();
        assert_eq!(string(field(&expected, "fixtureSha256").unwrap()), digest, "regenerate the expected file");
        let cases = list(field(&cases, "cases"));
        let expected = list(field(&expected, "cases"));
        assert_eq!(cases.len(), expected.len());
        let mut tally = Tally { matched_cases: 0, matched_runs: 0, unsupported: BTreeMap::new(), mismatches: Vec::new() };
        for (case, expected) in cases.iter().zip(expected) {
            let id = string(field(case, "id").unwrap());
            assert_eq!(string(field(expected, "id").unwrap()), id);
            let limits = if field(case, "profile").is_some() { ResultLimits::LOW_SPEC } else { ResultLimits::NORMAL };
            let mut runner = Runner::new(config(case, &setup), NoCbs, limits);
            let mut emotions = expected_emotions(field(case, "priorEmotions"));
            let mut messages = initial_messages(case);
            let (runs, results) = (list(field(case, "runs")), list(field(expected, "result")));
            assert_eq!(runs.len(), results.len(), "{id}");
            let mut case_ok = true;
            for (index, (run, result)) in runs.iter().zip(results).enumerate() {
                if field(run, "unsupported").is_some() { assert_eq!(index + 1, runs.len(), "{id}: an unsupported run must end its case"); }
                case_ok &= replay_run(&mut runner, run, result, &mut emotions, &mut messages, &format!("{id}#{index}"), &mut tally);
            }
            if case_ok { tally.matched_cases += 1; }
        }
        println!("regex oracle: {} cases, {} fully matched, {} runs matched, unsupported {:?}, {} mismatches",
            cases.len(), tally.matched_cases, tally.matched_runs, tally.unsupported, tally.mismatches.len());
        assert!(tally.mismatches.is_empty(), "{} mismatches:\n{}", tally.mismatches.len(), tally.mismatches.iter().take(40).cloned().collect::<Vec<_>>().join("\n"));
        assert!(tally.matched_cases >= 400, "{} matched cases", tally.matched_cases);
    }

    /// Over the recorded cases, whose rules use the actions, orders and flags that lists can hold.
    #[test]
    fn lists_prepared_apart_run_as_one_list_of_scripts() {
        let setup = budget();
        let parsed = |bytes| risunest_ir::parse_json(std::str::from_utf8(bytes).unwrap(), &setup).unwrap();
        let (cases, expected) = (parsed(CASES), parsed(EXPECTED));
        let mut compared = 0;
        for (case, expected) in list(field(&cases, "cases")).iter().zip(list(field(&expected, "cases"))) {
            for (run, result) in list(field(case, "runs")).iter().zip(list(field(expected, "result"))) {
                if field(run, "fill").is_some() { continue; }
                let budget = budget();
                let observe = |config: ScriptRunnerConfig| {
                    let mut runner = Runner::new(config, NoCbs, ResultLimits::NORMAL);
                    assert!(runner.set_message_count(Some(initial_messages(case).len())));
                    // The second run finds the result of the first where one is kept.
                    [(); 2].map(|()| {
                        let seen = drive(&mut runner, run, Some(result), input(field(run, "input").unwrap()), &budget);
                        let output = seen.outcome.map(|output| {
                            let mut messages = initial_messages(case);
                            apply_message_effects(&mut messages, &output.effects);
                            (lossy(&output.text), output.emotion_changed, messages)
                        });
                        let report = runner.report();
                        let emotions: Vec<_> = report.emotions.iter().map(|event| (lossy(&event.name), event.image.as_ref().map(lossy))).collect();
                        (output, seen.lua, seen.hooks, seen.reads, emotions, report.skipped.clone(), report.engines.clone(), report.cache_hit)
                    })
                };
                let scripts = config(case, &budget);
                let mut prepared = config(case, &budget);
                let mut first = std::mem::take(&mut prepared.scripts);
                let second = first.split_off(first.len() / 2);
                let mode = mode(field(run, "mode").unwrap(), &budget);
                prepared.prepared = [first, second].into_iter()
                    .map(|list| Arc::new(PreparedScripts::read(list.into_iter().map(Ok), mode, &budget).unwrap())).collect();
                assert_eq!(observe(prepared), observe(scripts), "{}", string(field(case, "id").unwrap()));
                compared += 1;
            }
        }
        assert!(compared >= 400, "{compared} compared runs");
    }

    fn plain(pattern: &str, out: &str, mode: ScriptMode, flag: &str, budget: &Budget) -> CustomScript {
        let text = |value: &str| Text::from_str(value, budget).unwrap();
        CustomScript::new(text(pattern), text(out), Some(mode), text(flag), !flag.is_empty())
    }

    fn request(mode: ScriptMode, input: &str, budget: &Budget) -> ScriptRequest {
        ScriptRequest { mode, input: Text::from_str(input, budget).unwrap(), chat_index: -1, conditions: CbsConditions::default() }
    }

    fn finish(step: Result<Step<ScriptOutput>, StageError>) -> ScriptOutput {
        match step { Ok(Step::Done(output)) => output, other => panic!("not done: {other:?}") }
    }

    #[test]
    fn reports_the_engine_of_every_stage() {
        let budget = budget();
        let scripts = vec![plain("ab", "x", ScriptMode::EditOutput, "", &budget), plain("(?<=x)c", "y", ScriptMode::EditOutput, "", &budget)];
        let mut config = ScriptRunnerConfig::new(scripts);
        config.lua_listeners = true;
        config.plugin_hooks.edit_output = 1;
        let mut runner = Runner::new(config, NoCbs, ResultLimits::NORMAL);
        assert!(matches!(runner.run(request(ScriptMode::EditOutput, "abc", &budget), &budget), Ok(Step::NeedsHost(HostRequest::Lua { .. }))));
        assert!(matches!(runner.resume(HostReply::Value(Value::Undefined), &budget), Ok(Step::NeedsHost(HostRequest::PluginHook { .. }))));
        assert_eq!(lossy(&finish(runner.resume(HostReply::Value(Value::Null), &budget)).text), "xy");
        let engines: Vec<_> = runner.report().engines.iter().map(|used| (used.stage.clone(), used.engine.clone())).collect();
        assert_eq!(engines, [
            (EngineStage::LuaEdit, EngineClass::Host(HostKind::Lua)),
            (EngineStage::PluginHook(0), EngineClass::Host(HostKind::PluginHook)),
            (EngineStage::Script(0), EngineClass::Rust),
            (EngineStage::Script(1), regress_engine()),
        ]);
        // Ill-formed input keeps even a safe pattern on the general engine.
        let mut runner = Runner::new(ScriptRunnerConfig::new(vec![plain("ab", "x", ScriptMode::EditOutput, "", &budget)]), NoCbs, ResultLimits::NORMAL);
        let input = Text::from_units(&[0xd800, 97, 98], &budget).unwrap();
        let output = finish(runner.run(ScriptRequest { input, ..request(ScriptMode::EditOutput, "", &budget) }, &budget));
        assert_eq!(output.text.units().collect::<Vec<_>>(), [0xd800, 120]);
        assert_eq!(runner.report().engines[0].engine, regress_engine());
    }

    /// Replaces `{{x}}` with `X` and reports one variable write per call.
    struct MarkCbs { calls: usize }
    impl TextProcessor for MarkCbs {
        fn process(&mut self, input: &Text, context: &TextContext, budget: &Budget) -> Result<TextOutput, StageError> {
            self.calls += 1;
            let role = context.role.as_ref().map_or(String::from("none"), lossy);
            let text = Text::from_str(&lossy(input).replace("{{x}}", "X"), budget)?;
            let name = Text::from_str(&format!("call{}-{role}", self.calls), budget)?;
            Ok(TextOutput { text, effects: vec![Effect::ChatVariable { name, value: Value::Null }] })
        }
        fn apply(&mut self, _: &Effect, _: &Budget) -> Result<(), StageError> { Ok(()) }
    }

    #[test]
    fn forwards_cbs_effects_and_skips_cbs_free_text() {
        let budget = budget();
        let mut config = ScriptRunnerConfig::new(vec![plain("a", "{{x}}", ScriptMode::EditDisplay, "", &budget),
            plain("X", "b", ScriptMode::EditDisplay, "", &budget), plain("{{x}}", "c", ScriptMode::EditDisplay, "g<cbs>", &budget)]);
        config.capture_context = true;
        let mut runner = Runner::new(config, MarkCbs { calls: 0 }, ResultLimits::NORMAL);
        let mut run = request(ScriptMode::EditDisplay, "{{x}}a", &budget);
        run.conditions.chat_role = Some(Text::from_str("user", &budget).unwrap());
        let output = finish(runner.run(run, &budget));
        // The input, the `<cbs>` pattern for the cache key, the first replacement and the pattern again before its search.
        assert_eq!(lossy(&output.text), "bb");
        let names: Vec<String> = output.effects.iter().map(|effect| match effect { Effect::ChatVariable { name, .. } => lossy(name), _ => unreachable!() }).collect();
        assert_eq!(names, ["call1-user", "call2-user", "call3-user", "call4-user"]);
    }

    /// Takes the outer pair of braces out of the text.
    struct PeelCbs;
    impl TextProcessor for PeelCbs {
        fn process(&mut self, input: &Text, _: &TextContext, budget: &Budget) -> Result<TextOutput, StageError> {
            let input = lossy(input);
            let (start, end) = (input.find("{{").unwrap(), input.rfind("}}").unwrap());
            let text = [&input[..start], &input[start + 2..end], &input[end + 2..]].concat();
            Ok(TextOutput { text: Text::from_str(&text, budget)?, effects: Vec::new() })
        }
        fn apply(&mut self, _: &Effect, _: &Budget) -> Result<(), StageError> { Ok(()) }
    }

    fn braces(count: usize, text: &str) -> String { format!("{}{text}{}", "{{".repeat(count), "}}".repeat(count)) }

    #[test]
    fn cbs_reads_only_a_changed_text_and_at_most_five_times() {
        let budget = budget();
        let run = |pattern: &str, out: &str| {
            let rule = plain(pattern, out, ScriptMode::EditOutput, "", &budget);
            let mut runner = Runner::new(ScriptRunnerConfig::new(vec![rule]), PeelCbs, ResultLimits::NORMAL);
            lossy(&finish(runner.run(request(ScriptMode::EditOutput, &braces(7, "x"), &budget), &budget)).text)
        };
        // No match, a match that leaves the same text, and both on the general engine.
        for (pattern, out) in [("z", "-"), ("x", "x"), ("(?=z)z", "-"), ("(?=x)x", "$&")] { assert_eq!(run(pattern, out), braces(2, "x"), "{pattern}"); }
        assert_eq!(run("x", "y"), "y");
        assert_eq!(run("x", &braces(4, "y")), braces(1, "y"));
    }

    #[test]
    fn cbs_reads_what_a_directive_made_of_the_text() {
        let budget = budget();
        for (out, input, expected) in [("@@move_top {{{{y}}}}", "ax".to_string(), "y\na"), ("@@move_bottom {{{{y}}}}", "ax".into(), "a\ny"),
            // The input keeps one pair after its five passes.
            ("@@inject", braces(6, "ax"), "a"), ("@@repeat_back end", "a".into(), "ax")] {
            for capture in [true, false] {
                let pattern = if out.starts_with("@@repeat_back") { "\\{\\{x\\}\\}" } else { "x" };
                let mut config = ScriptRunnerConfig::new(vec![plain(pattern, out, ScriptMode::EditOutput, "", &budget)]);
                config.capture_context = capture;
                config.message_count = Some(1);
                let mut runner = Runner::new(config, PeelCbs, ResultLimits::NORMAL);
                let step = match runner.run(ScriptRequest { chat_index: 0, ..request(ScriptMode::EditOutput, &input, &budget) }, &budget) {
                    Ok(Step::NeedsHost(_)) => runner.resume(HostReply::Value(Value::Text(Text::from_str("{{x}}", &budget).unwrap())), &budget),
                    step => step,
                };
                assert_eq!(lossy(&finish(step).text), expected, "{out}");
            }
        }
    }

    #[test]
    fn leaves_other_stages_to_the_owner() {
        let budget = budget();
        let scripts = || vec![plain("a", "b", ScriptMode::EditOutput, "", &budget), plain("a", "b", ScriptMode::EditDisplay, "", &budget)];
        let mut config = ScriptRunnerConfig::new(scripts());
        config.dynamic_assets = true;
        config.dynamic_assets_edit_display = true;
        config.lua_listeners = true;
        config.plugin_hooks.edit_display = 2;
        let mut runner = Runner::new(config, NoCbs, ResultLimits::NORMAL);
        assert_eq!(runner.run(request(ScriptMode::EditDisplay, "a", &budget), &budget).unwrap_err(), unsupported("dynamicAssets"));
        assert!(matches!(runner.resume(HostReply::Cancelled, &budget), Err(StageError::Invalid(name)) if name == "script-runner-resume"));
        // Dynamic assets decline before the Lua listeners run.
        assert_eq!(runner.run(request(ScriptMode::EditOutput, "a", &budget), &budget).unwrap_err(), unsupported("dynamicAssets"));
        assert!(runner.report().engines.is_empty());
        assert!(matches!(runner.run(request(ScriptMode::EditInput, "a", &budget), &budget), Ok(Step::NeedsHost(_))));
        assert!(matches!(runner.run(request(ScriptMode::EditInput, "a", &budget), &budget), Err(StageError::Invalid(name)) if name == "script-runner-busy"));
        assert_eq!(lossy(&finish(runner.resume(HostReply::Value(Value::Undefined), &budget)).text), "a");
        assert_eq!(lossy(&finish(runner.run(request(ScriptMode::EditProcess, "a", &budget), &budget)).text), "a");
        // A display recovery run skips the host callbacks and every script.
        let mut config = ScriptRunnerConfig::new(scripts());
        config.display_recovery = true;
        config.lua_listeners = true;
        config.plugin_hooks.edit_display = 2;
        let mut runner = Runner::new(config, NoCbs, ResultLimits::NORMAL);
        assert_eq!(lossy(&finish(runner.run(request(ScriptMode::EditDisplay, "a", &budget), &budget)).text), "a");
        assert!(runner.report().engines.is_empty());
    }

    #[test]
    fn declines_come_before_the_first_host_request() {
        let budget = budget();
        let at = |input: &str, chat_index: i64| ScriptRequest { mode: ScriptMode::EditOutput, input: Text::from_str(input, &budget).unwrap(),
            chat_index, conditions: CbsConditions::default() };
        let one = |pattern: &str, out: &str, flag: &str| vec![plain(pattern, out, ScriptMode::EditOutput, flag, &budget)];
        let nested = format!("{}a{}", "(?:".repeat(300), ")".repeat(300));
        // `@@inject` declines when the configuration does not give the message count.
        let cases: [(&dyn Fn() -> Vec<CustomScript>, i64, &str); 2] = [
            (&|| one("b", "@@inject", ""), 0, "@@inject"), (&|| one(&nested, "X", "g"), -1, "regex_nesting_depth")];
        for (scripts, chat_index, name) in cases {
            for (lua, hooks) in [(true, 0), (false, 1)] {
                let mut config = ScriptRunnerConfig::new(scripts());
                config.lua_listeners = lua;
                config.plugin_hooks.edit_output = hooks;
                let mut runner = Runner::new(config, NoCbs, ResultLimits::NORMAL);
                assert_eq!(runner.run(at("abc", chat_index), &budget).unwrap_err(), unsupported(name), "{name}");
                assert!(runner.report().engines.is_empty(), "{name}");
            }
        }
        // A run that yields nothing declines only where TS would need another stage.
        let scripts = vec![plain("a", "X", ScriptMode::EditOutput, "gi", &budget), plain("z", "@@inject", ScriptMode::EditOutput, "", &budget)];
        let mut config = ScriptRunnerConfig::new(scripts);
        config.message_count = Some(1);
        let mut runner = Runner::new(config, NoCbs, ResultLimits::NORMAL);
        assert_eq!(lossy(&finish(runner.run(at("abc", 0), &budget)).text), "Xbc");
        // Chat index -1 replaces `@@inject` literally and needs no message count.
        assert!(runner.set_message_count(None));
        assert_eq!(lossy(&finish(runner.run(at("abc", -1), &budget)).text), "Xbc");
    }

    #[test]
    fn a_decline_after_a_served_host_request_fails_the_run() {
        let budget = budget();
        let runner = || {
            // The `<cbs>` pattern needs CBS, which `NoCbs` declines.
            let mut config = ScriptRunnerConfig::new(vec![plain("{{x}}", "Y", ScriptMode::EditOutput, "g<cbs>", &budget)]);
            config.lua_listeners = true;
            config.plugin_hooks.edit_output = 1;
            let mut runner = Runner::new(config, NoCbs, ResultLimits::NORMAL);
            assert!(matches!(runner.run(request(ScriptMode::EditOutput, "a", &budget), &budget), Ok(Step::NeedsHost(HostRequest::Lua { .. }))));
            runner
        };
        let after = |name: &str| StageError::Invalid(Cow::Owned(format!("{name}-after-host")));
        // A host that cannot serve the first request leaves the call to TS.
        assert_eq!(runner().resume(HostReply::Unsupported(Cow::Borrowed("lua-x")), &budget).unwrap_err(), unsupported("lua-x"));
        let mut served = runner();
        assert!(matches!(served.resume(HostReply::Value(Value::Undefined), &budget), Ok(Step::NeedsHost(HostRequest::PluginHook { .. }))));
        assert_eq!(served.resume(HostReply::Unsupported(Cow::Borrowed("hook-x")), &budget).unwrap_err(), after("hook-x"));
        let mut served = runner();
        assert!(matches!(served.resume(HostReply::Failed { message: Text::from_str("e", &budget).unwrap() }, &budget), Ok(Step::NeedsHost(_))));
        assert_eq!(served.resume(HostReply::Value(Value::Undefined), &budget).unwrap_err(), after("cbs"));
    }

    fn describe(effect: &Effect) -> String {
        match effect {
            Effect::Message(MessageEdit::SetData { index, data: Value::Text(data) }) => format!("set {index} {}", lossy(data)),
            Effect::Message(MessageEdit::Replace { messages }) => format!("replace {:?}", messages.array().map(<[Value]>::len)),
            Effect::Message(MessageEdit::Cut { start, end }) => format!("cut {start} {end:?}"),
            Effect::ChatVariable { name, .. } => format!("var {}", lossy(name)),
            other => format!("{other:?}"),
        }
    }

    fn set(index: f64, data: &str, budget: &Budget) -> Effect { Effect::Message(MessageEdit::SetData { index, data: Value::Text(Text::from_str(data, budget).unwrap()) }) }

    /// A Lua reply that keeps the content, makes `effects` and stops the send.
    fn lua_writes(effects: Vec<Effect>) -> HostReply { HostReply::Lua(LuaReply { value: Value::Undefined, effects, stop_sending: true }) }

    /// [`MarkCbs`] that keeps every write it is given and refuses the message edits when `refuse` is set.
    struct ApplyCbs { mark: MarkCbs, applied: Vec<String>, refuse: bool }
    impl TextProcessor for ApplyCbs {
        fn process(&mut self, input: &Text, context: &TextContext, budget: &Budget) -> Result<TextOutput, StageError> {
            self.mark.process(input, context, budget)
        }
        fn apply(&mut self, effect: &Effect, _: &Budget) -> Result<(), StageError> {
            self.applied.push(describe(effect));
            if self.refuse && matches!(effect, Effect::Message(_)) { return Err(unsupported("effect")); }
            Ok(())
        }
    }

    #[test]
    fn display_trigger_reads_lua_edits_before_the_hooks_and_injection_reaches_later_cbs() {
        struct Row(Text);
        impl TextProcessor for Row {
            fn apply(&mut self, edit: &Effect, budget: &Budget) -> Result<(), StageError> {
                let Effect::Message(MessageEdit::SetData { data: Value::Text(text), .. }) = edit else { return Err(unsupported("edit")) };
                self.0 = text.copy(budget)?;
                Ok(())
            }
            fn process(&mut self, input: &Text, _: &TextContext, budget: &Budget) -> Result<TextOutput, StageError> {
                assert_eq!(lossy(input), "{{lastmessage}}");
                Ok(TextOutput { text: self.0.copy(budget)?, effects: vec![] })
            }
        }
        let budget = budget();
        let mode = ScriptMode::EditDisplay;
        let mut config = ScriptRunnerConfig::new(vec![plain("secret", "@@inject", mode, "", &budget),
            plain("visible", "{{lastmessage}}", mode, "", &budget)]);
        config.message_count = Some(1);
        config.lua_listeners = true;
        config.plugin_hooks.edit_display = 2;
        let mut runner = Runner::new(config, Row(Text::from_str("stored", &budget).unwrap()), ResultLimits::NORMAL)
            .with_display_trigger(|row, input, budget| {
                Ok(Some(Text::from_str(&format!("{} {}", lossy(input), lossy(&row.0)), budget)?))
            });
        let value = |s| Value::Text(Text::from_str(s, &budget).unwrap());
        let run = ScriptRequest { chat_index: 0, ..request(mode, "original", &budget) };
        assert!(matches!(runner.run(run, &budget), Ok(Step::NeedsHost(HostRequest::Lua { .. }))));
        let lua = HostReply::Lua(LuaReply { value: value("lua"), effects: vec![set(0.0, "edited", &budget)], stop_sending: false });
        for reply in [lua, HostReply::Value(Value::Null)] {
            let Step::NeedsHost(HostRequest::PluginHook { payload: Value::Text(input), .. }) = runner.resume(reply, &budget).unwrap()
                else { panic!("expected display hook") };
            assert_eq!(lossy(&input), "lua edited");
        }
        let output = finish(runner.resume(HostReply::Value(value("visiblesecret")), &budget));
        assert_eq!(lossy(&output.text), "visiblesecret");
        assert_eq!(output.effects.iter().map(describe).collect::<Vec<_>>(), ["set 0 edited", "set 0 visiblesecret"]);
    }

    #[test]
    fn display_trigger_declines_only_before_serving_lua_and_skips_capture_and_recovery() {
        let cancel = Arc::new(AtomicBool::new(false));
        let budget = budget_with(1 << 26, 1 << 29, cancel.clone());
        let mut runner = Runner::new(ScriptRunnerConfig::new(vec![]), NoCbs, ResultLimits::NORMAL)
            .with_display_trigger(|_, _, _| Err(unsupported("display-test")));
        let run = || request(ScriptMode::EditDisplay, "incoming", &budget);
        assert_eq!(runner.run(run(), &budget).unwrap_err(), unsupported("display-test"));
        runner.config_mut().unwrap().lua_listeners = true;
        for (capture, recovery) in [(true, false), (false, true)] {
            let config = runner.config_mut().unwrap();
            config.capture_context = capture;
            config.display_recovery = recovery;
            assert_eq!(lossy(&finish(runner.run(run(), &budget)).text), "incoming");
        }
        runner.config_mut().unwrap().display_recovery = false;
        assert!(matches!(runner.run(run(), &budget), Ok(Step::NeedsHost(HostRequest::Lua { .. }))));
        assert_eq!(runner.resume(lua_writes(vec![]), &budget).unwrap_err(), invalid("display-test-after-host"));
        assert!(matches!(runner.run(run(), &budget), Ok(Step::NeedsHost(HostRequest::Lua { .. }))));
        cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(runner.resume(lua_writes(vec![]), &budget).unwrap_err(), StageError::Cancelled);
    }

    #[test]
    fn inject_counts_the_lua_writes() {
        let budget = budget();
        let runner = |count: usize| {
            let mut config = ScriptRunnerConfig::new(vec![plain("b", "@@inject", ScriptMode::EditOutput, "", &budget)]);
            config.lua_listeners = true;
            config.message_count = Some(count);
            let mut runner = Runner::new(config, NoCbs, ResultLimits::NORMAL);
            let run = ScriptRequest { chat_index: 1, ..request(ScriptMode::EditOutput, "abc", &budget) };
            assert!(matches!(runner.run(run, &budget), Ok(Step::NeedsHost(HostRequest::Lua { .. }))));
            runner
        };
        let array = |length: usize| {
            let mut values = OwnedVec::new(&budget).unwrap();
            for _ in 0..length { values.push(Value::Null).unwrap(); }
            Value::Array(values)
        };
        // A full replacement with two messages makes index 1 exist.
        let output = finish(runner(1).resume(lua_writes(vec![Effect::Message(MessageEdit::Replace { messages: array(2) })]), &budget));
        assert_eq!(lossy(&output.text), "ac");
        assert_eq!(output.effects.iter().map(describe).collect::<Vec<_>>(), ["replace Some(2)", "set 1 abc"]);
        // A cut down to one message leaves index 1 past the end, which keeps the rule input.
        let mut cut = runner(2);
        let output = finish(cut.resume(lua_writes(vec![Effect::Message(MessageEdit::Cut { start: 1.0, end: None })]), &budget));
        assert_eq!(lossy(&output.text), "abc");
        assert_eq!(output.effects.iter().map(describe).collect::<Vec<_>>(), ["cut 1 None"]);
        assert_eq!(skipped(&cut), [(0, invalid("inject-message"))]);
        // After a write the runner cannot count, an `@@inject` fails the run: TS has already run the listeners.
        let unknown = vec![Effect::Message(MessageEdit::Replace { messages: Value::Null })];
        assert_eq!(runner(1).resume(lua_writes(unknown), &budget).unwrap_err(), StageError::Invalid(Cow::Borrowed("@@inject-after-host")));
    }

    #[test]
    fn lua_writes_reach_the_processor_and_lead_the_output() {
        let budget = budget();
        let runner = |scripts: Vec<CustomScript>, refuse: bool| {
            let mut config = ScriptRunnerConfig::new(scripts);
            config.lua_listeners = true;
            config.message_count = Some(1);
            let mut runner = Runner::new(config, ApplyCbs { mark: MarkCbs { calls: 0 }, applied: Vec::new(), refuse }, ResultLimits::NORMAL);
            let run = ScriptRequest { chat_index: 0, ..request(ScriptMode::EditOutput, "ab", &budget) };
            assert!(matches!(runner.run(run, &budget), Ok(Step::NeedsHost(HostRequest::Lua { .. }))));
            runner
        };
        let scripts = || vec![plain("a", "{{x}}", ScriptMode::EditOutput, "", &budget), plain("b", "@@inject", ScriptMode::EditOutput, "", &budget)];
        let variable = || Effect::ChatVariable { name: Text::from_str("lua", &budget).unwrap(), value: Value::Null };
        // The listeners' writes come first, then the CBS writes and the `@@inject` edits in rule order; a stop is ignored.
        let mut cbs = runner(scripts(), false);
        let output = finish(cbs.resume(lua_writes(vec![set(0.0, "L", &budget), variable()]), &budget));
        assert_eq!(lossy(&output.text), "X");
        assert_eq!(output.effects.iter().map(describe).collect::<Vec<_>>(), ["set 0 L", "var lua", "var call1-none", "set 0 Xb"]);
        assert_eq!(cbs.processor().applied, ["set 0 L", "var lua", "set 0 Xb"]);
        // A write the processor refuses fails the run only where a rule would read or write after it.
        let mut cbs_free = runner(vec![plain("b", "B", ScriptMode::EditOutput, "", &budget)], true);
        let output = finish(cbs_free.resume(lua_writes(vec![set(0.0, "L", &budget), variable()]), &budget));
        assert_eq!(lossy(&output.text), "aB");
        assert_eq!(output.effects.iter().map(describe).collect::<Vec<_>>(), ["set 0 L", "var lua"]);
        let mut refused = runner(scripts(), true);
        assert_eq!(refused.resume(lua_writes(vec![set(0.0, "L", &budget)]), &budget).unwrap_err(),
            StageError::Invalid(Cow::Borrowed("effect-after-host")));
        assert_eq!(refused.processor().mark.calls, 0);
    }

    /// The reply a user paid for stays when a listener returns something that is no text.
    #[test]
    fn a_listener_result_that_is_no_text_leaves_the_reply() {
        let budget = budget();
        for (value, expected) in [(Value::Bool(false), "reply"), (Value::Array(risunest_ir::OwnedVec::new(&budget).unwrap()), "reply"), (Value::Number(2.5), "2.5")] {
            let mut config = ScriptRunnerConfig::new(Vec::new());
            config.lua_listeners = true;
            let mut runner = Runner::new(config, NoCbs, ResultLimits::NORMAL);
            let run = ScriptRequest { chat_index: 0, ..request(ScriptMode::EditOutput, "reply", &budget) };
            assert!(matches!(runner.run(run, &budget), Ok(Step::NeedsHost(HostRequest::Lua { .. }))));
            let lua = HostReply::Lua(LuaReply { value, effects: Vec::new(), stop_sending: false });
            assert_eq!(lossy(&finish(runner.resume(lua, &budget)).text), expected);
        }
    }

    #[test]
    fn repeat_back_reads_the_source_from_the_host() {
        let budget = budget();
        let runner = |lua: bool, hooks: usize, scripts: Vec<CustomScript>| {
            let mut config = ScriptRunnerConfig::new(scripts);
            config.lua_listeners = lua;
            config.plugin_hooks.edit_output = hooks;
            Runner::new(config, NoCbs, ResultLimits::NORMAL)
        };
        let scripts = || vec![plain("q\\d", "@@repeat_back end", ScriptMode::EditOutput, "", &budget), plain("c", "C", ScriptMode::EditOutput, "", &budget)];
        let at = || ScriptRequest { chat_index: 3, ..request(ScriptMode::EditOutput, "abc", &budget) };
        let is_read = |step: Result<Step<ScriptOutput>, StageError>| {
            matches!(step, Ok(Step::NeedsHost(HostRequest::Conversation(ConversationRead::RepeatBackSource { chat_index: 3 }))))
        };
        let source = |value: &str| HostReply::Value(Value::Text(Text::from_str(value, &budget).unwrap()));
        // The read comes after the Lua listeners and the hooks, and holds the runner until the host answers.
        let mut waiting = runner(true, 1, scripts());
        assert!(matches!(waiting.run(at(), &budget), Ok(Step::NeedsHost(HostRequest::Lua { .. }))));
        assert!(matches!(waiting.resume(HostReply::Value(Value::Undefined), &budget), Ok(Step::NeedsHost(HostRequest::PluginHook { .. }))));
        assert!(is_read(waiting.resume(HostReply::Value(Value::Undefined), &budget)));
        assert!(waiting.config_mut().is_none());
        assert!(!waiting.set_message_count(Some(1)));
        assert_eq!(waiting.run(at(), &budget).unwrap_err(), invalid("script-runner-busy"));
        assert_eq!(lossy(&finish(waiting.resume(source("x q5 q6"), &budget)).text), "abCq5");
        let read = EngineUse { stage: EngineStage::Script(0), engine: EngineClass::Host(HostKind::Conversation) };
        assert!(waiting.report().engines.contains(&read));
        // A source that is not text, a failed read and a source without a match keep the rule input; the last is no failure.
        for (reply, errors) in [(HostReply::Value(Value::Undefined), vec![(0, invalid("repeat-back-source"))]),
            (HostReply::Failed { message: Text::from_str("gone", &budget).unwrap() }, vec![(0, StageError::Host(units("gone")))]),
            (source("none"), vec![])] {
            let mut kept = runner(false, 0, scripts());
            assert!(is_read(kept.run(at(), &budget)));
            assert_eq!(lossy(&finish(kept.resume(reply, &budget)).text), "abC");
            assert_eq!(skipped(&kept), errors);
        }
        // An unsupported first read is a decline; after a served request it fails the run, as a later decline does.
        let mut first = runner(false, 0, scripts());
        assert!(is_read(first.run(at(), &budget)));
        assert_eq!(first.resume(HostReply::Unsupported(Cow::Borrowed("read-x")), &budget).unwrap_err(), unsupported("read-x"));
        let mut served = runner(true, 0, scripts());
        assert!(matches!(served.run(at(), &budget), Ok(Step::NeedsHost(HostRequest::Lua { .. }))));
        assert!(is_read(served.resume(HostReply::Value(Value::Undefined), &budget)));
        assert_eq!(served.resume(HostReply::Unsupported(Cow::Borrowed("read-x")), &budget).unwrap_err(),
            StageError::Invalid(Cow::Borrowed("read-x-after-host")));
        let mut later = runner(false, 0, vec![plain("q\\d", "@@repeat_back end", ScriptMode::EditOutput, "", &budget),
            plain("c", "{{x}}", ScriptMode::EditOutput, "", &budget)]);
        assert!(is_read(later.run(at(), &budget)));
        assert_eq!(later.resume(source("q1"), &budget).unwrap_err(), StageError::Invalid(Cow::Borrowed("cbs-after-host")));
        let mut wrong = runner(false, 0, scripts());
        assert!(is_read(wrong.run(at(), &budget)));
        assert_eq!(wrong.resume(HostReply::Tokens(Vec::new()), &budget).unwrap_err(), invalid("repeat-back-reply"));
        let mut cancelled = runner(false, 0, scripts());
        assert!(is_read(cancelled.run(at(), &budget)));
        assert_eq!(cancelled.resume(HostReply::Cancelled, &budget).unwrap_err(), StageError::Cancelled);
    }

    #[test]
    fn runner_is_send() {
        fn send<T: Send>() {}
        send::<Runner<NoCbs>>();
    }

    fn budget_with(max_work: usize, max_owned_bytes: usize, cancel: Arc<AtomicBool>) -> Budget {
        Budget::new(Limits { max_owned_bytes, max_json_bytes: 1 << 24, max_text_units: 1 << 23, max_values: 1 << 22, max_depth: 64, max_work },
            cancel).unwrap()
    }

    /// `(?=a)(?:a+)+$` backtracks exponentially on this input. The lookahead keeps it on the general engine.
    fn catastrophic() -> String { format!("{}!", "a".repeat(40)) }

    fn skipped(runner: &Runner<impl TextProcessor>) -> Vec<(usize, StageError)> {
        runner.report().skipped.iter().map(|skip| { assert_eq!(skip.mode, ScriptMode::EditOutput); (skip.rule, skip.error.clone()) }).collect()
    }

    #[test]
    fn a_search_limit_skips_its_rule_and_later_rules_run() {
        let budget = budget();
        let scripts = vec![plain("(?=a)(?:a+)+$", "X", ScriptMode::EditOutput, "", &budget), plain("!", "?", ScriptMode::EditOutput, "", &budget),
            plain("(?=a)(a|b)*[c-z]", "Y", ScriptMode::EditOutput, "", &budget)];
        let mut config = ScriptRunnerConfig::new(scripts);
        // The first rule tries every way to divide a short run; the third keeps an entry for every character.
        config.match_limits = MatchLimits { work_units: 100_000, allocation_bytes: 1 << 16, ..DEFAULT_MATCH_LIMITS };
        let mut runner = Runner::new(config, NoCbs, ResultLimits::NORMAL);
        let input = format!("{}{}", catastrophic(), "ab".repeat(2000));
        let output = finish(runner.run(request(ScriptMode::EditOutput, &input, &budget), &budget));
        assert_eq!(lossy(&output.text), input.replace('!', "?"));
        assert_eq!(skipped(&runner), [(0, StageError::Limit(Cow::Borrowed("regex-work"))), (2, StageError::Limit(Cow::Borrowed("regex-allocation")))]);
    }

    /// Replaces `{{x}}` with `X`, failing on the listed calls.
    struct FailingCbs { calls: usize, fail: Vec<(usize, StageError)> }
    impl TextProcessor for FailingCbs {
        fn process(&mut self, input: &Text, _: &TextContext, budget: &Budget) -> Result<TextOutput, StageError> {
            self.calls += 1;
            if let Some((_, error)) = self.fail.iter().find(|(call, _)| *call == self.calls) { return Err(error.clone()); }
            Ok(TextOutput { text: Text::from_str(&lossy(input).replace("{{x}}", "X"), budget)?, effects: Vec::new() })
        }
        fn apply(&mut self, _: &Effect, _: &Budget) -> Result<(), StageError> { Ok(()) }
    }

    #[test]
    fn a_cbs_failure_inside_a_rule_keeps_the_rule_input() {
        let budget = budget();
        let scripts = vec![plain("a", "{{x}}", ScriptMode::EditOutput, "", &budget), plain("{{x}}", "Y", ScriptMode::EditOutput, "g<cbs>", &budget),
            plain("b", "B", ScriptMode::EditOutput, "", &budget)];
        // The cache key parses the `<cbs>` pattern first; the replacement and the pattern before its search fail.
        let host = StageError::Host(units("boom"));
        let fail = vec![(2, host.clone()), (3, StageError::Invalid(Cow::Borrowed("cbs-test")))];
        let mut runner = Runner::new(ScriptRunnerConfig::new(scripts), FailingCbs { calls: 0, fail }, ResultLimits::NORMAL);
        assert_eq!(lossy(&finish(runner.run(request(ScriptMode::EditOutput, "ab", &budget), &budget)).text), "aB");
        assert_eq!(skipped(&runner), [(0, host), (1, StageError::Invalid(Cow::Borrowed("cbs-test")))]);
        // The text of a directive stays without its CBS, which the next change reads again.
        let scripts = || vec![plain("a", "@@move_top {{x}}", ScriptMode::EditOutput, "", &budget), plain("z", "Z", ScriptMode::EditOutput, "", &budget)];
        for (input, expected) in [("ab", "{{x}}\nb"), ("abz", "X\nbZ")] {
            let fail = vec![(1, StageError::Host(units("boom")))];
            let mut runner = Runner::new(ScriptRunnerConfig::new(scripts()), FailingCbs { calls: 0, fail }, ResultLimits::NORMAL);
            assert_eq!(lossy(&finish(runner.run(request(ScriptMode::EditOutput, input, &budget), &budget)).text), expected);
            assert_eq!(skipped(&runner), [(0, StageError::Host(units("boom")))]);
        }
        // A decline from CBS still ends the run.
        let scripts = vec![plain("a", "{{x}}", ScriptMode::EditOutput, "", &budget)];
        let fail = vec![(1, unsupported("cbs"))];
        let mut runner = Runner::new(ScriptRunnerConfig::new(scripts), FailingCbs { calls: 0, fail }, ResultLimits::NORMAL);
        assert_eq!(runner.run(request(ScriptMode::EditOutput, "ab", &budget), &budget).unwrap_err(), unsupported("cbs"));
    }

    #[test]
    fn a_reply_goes_on_without_a_rule_whose_pattern_cbs_cannot_run() {
        let budget = budget();
        for error in [unsupported("cbs"), StageError::Limit(Cow::Borrowed("work"))] {
            // The first call parses the pattern for the cache key, or for a preview without one; the second for the search.
            for cache in [true, false] {
                let mut config = ScriptRunnerConfig::new(vec![plain("{{x}}", "Y", ScriptMode::EditOutput, "g<cbs>", &budget),
                    plain("b", "B", ScriptMode::EditOutput, "", &budget)]);
                config.preserve_unserved_output = true;
                config.result_cache = cache;
                let fail = vec![(1, error.clone()), (2, error.clone())];
                let mut runner = Runner::new(config, FailingCbs { calls: 0, fail }, ResultLimits::NORMAL);
                assert_eq!(lossy(&finish(runner.run(request(ScriptMode::EditOutput, "ab", &budget), &budget)).text), "aB", "{error:?}");
                assert_eq!(skipped(&runner), [(0, StageError::Limit(Cow::Borrowed("regex-pattern-cbs")))]);
            }
        }
    }

    #[test]
    fn the_run_budget_reaches_into_a_search() {
        // The search would stop at its own limit and skip the rule; the run's work limit ends the run first.
        let budget = budget_with(200_000, 1 << 26, Arc::new(AtomicBool::new(false)));
        let mut runner = Runner::new(ScriptRunnerConfig::new(vec![plain("(?=a)(?:a+)+$", "X", ScriptMode::EditOutput, "", &budget)]), NoCbs,
            ResultLimits::NORMAL);
        assert_eq!(runner.run(request(ScriptMode::EditOutput, &catastrophic(), &budget), &budget).unwrap_err(), StageError::Limit(Cow::Borrowed("work")));
        assert!(runner.report().skipped.is_empty());
        // Cancellation stops a search that would otherwise run to its own limit and skip the rule.
        let cancel = Arc::new(AtomicBool::new(false));
        let budget = budget_with(1 << 40, 1 << 26, cancel.clone());
        let mut config = ScriptRunnerConfig::new(vec![plain("(?=a)(?:a+)+$", "X", ScriptMode::EditOutput, "", &budget)]);
        config.match_limits = MatchLimits { work_units: 1 << 26, ..DEFAULT_MATCH_LIMITS };
        let mut runner = Runner::new(config, NoCbs, ResultLimits::NORMAL);
        let memory = Arc::new(TimeoutMemory::default());
        let limits = || Arc::new(OutputLimits::default().with_memory(memory.clone()));
        runner.set_output_limits(limits());
        let outcome = std::thread::scope(|scope| {
            scope.spawn(|| { std::thread::sleep(std::time::Duration::from_millis(10)); cancel.store(true, std::sync::atomic::Ordering::Relaxed); });
            runner.run(request(ScriptMode::EditOutput, &catastrophic(), &budget), &budget)
        });
        assert_eq!(outcome.unwrap_err(), StageError::Cancelled);
        // The next send searches the same text again.
        let budget = budget_with(1 << 40, 1 << 26, Arc::default());
        runner.config_mut().unwrap().match_limits.time = Duration::ZERO;
        runner.set_output_limits(limits());
        finish(runner.run(request(ScriptMode::EditOutput, &catastrophic(), &budget), &budget));
        assert_eq!(skipped(&runner), [(0, StageError::Limit(Cow::Borrowed("regex-deadline")))]);
    }

    #[test]
    fn a_compile_limit_declines_or_skips_its_rule_and_a_syntax_error_skips_it() {
        let budget = budget();
        let words = (0..300).map(|index| format!("w{index}")).collect::<Vec<_>>().join("|");
        let scripts = |first: &str| vec![plain(first, "X", ScriptMode::EditOutput, "", &budget), plain("(", "X", ScriptMode::EditOutput, "", &budget),
            plain("w1", "Y", ScriptMode::EditOutput, "", &budget)];
        // JavaScript runs the long pattern, so the run declines before the Lua listeners.
        let limited = |skip: bool| {
            let mut config = ScriptRunnerConfig::new(scripts(&words));
            config.pattern_limits.compile.max_pattern_units = 64;
            config.lua_listeners = !skip;
            config.skip_limited = skip;
            Runner::new(config, NoCbs, ResultLimits::NORMAL)
        };
        let mut runner = limited(false);
        assert_eq!(runner.run(request(ScriptMode::EditOutput, "w1 w2", &budget), &budget).unwrap_err(), unsupported("regex-pattern-units"));
        assert!(runner.report().engines.is_empty());
        let mut runner = limited(true);
        assert_eq!(lossy(&finish(runner.run(request(ScriptMode::EditOutput, "w1 w2", &budget), &budget)).text), "Y w2");
        assert_eq!(skipped(&runner), [(0, StageError::Limit(Cow::Borrowed("regex-pattern-units"))), (1, invalid("regex-syntax"))]);
        let mut runner = Runner::new(ScriptRunnerConfig::new(scripts("w2")), NoCbs, ResultLimits::NORMAL);
        assert_eq!(lossy(&finish(runner.run(request(ScriptMode::EditOutput, "w1 w2", &budget), &budget)).text), "Y X");
        assert_eq!(skipped(&runner), [(1, invalid("regex-syntax"))]);
    }

    #[test]
    fn an_owner_without_another_engine_keeps_the_rules_that_run() {
        let budget = budget();
        let words = (0..300).map(|index| format!("w{index}")).collect::<Vec<_>>().join("|");
        let mut config = ScriptRunnerConfig::new([(words.as_str(), "X"), ("a", "{{x}}"), ("b", "B")]
            .map(|(pattern, out)| plain(pattern, out, ScriptMode::EditDisplay, "", &budget)).into());
        config.pattern_limits.compile.max_pattern_units = 64;
        config.skip_declined = true;
        // The CBS of the input, then that of the second rule's output.
        let fail = vec![(1, unsupported("cbs")), (2, unsupported("cbs"))];
        let mut runner = Runner::new(config, FailingCbs { calls: 0, fail }, ResultLimits::NORMAL);
        assert_eq!(lossy(&finish(runner.run(request(ScriptMode::EditDisplay, "{{y}}ab", &budget), &budget)).text), "{{y}}aB");
        let skipped: Vec<_> = runner.report().skipped.iter().map(|skipped| (skipped.rule, skipped.error.clone())).collect();
        assert_eq!(skipped, [(0, unsupported("regex-pattern-units")), (1, unsupported("cbs"))]);
        assert!(runner.report().declined);
        // What a rule does wrong by itself is no decline.
        let mut config = ScriptRunnerConfig::new(vec![plain("(", "X", ScriptMode::EditDisplay, "", &budget)]);
        config.skip_declined = true;
        let mut runner = Runner::new(config, NoCbs, ResultLimits::NORMAL);
        assert_eq!(lossy(&finish(runner.run(request(ScriptMode::EditDisplay, "ab", &budget), &budget)).text), "ab");
        assert!(!runner.report().declined);
    }

    /// CBS that prints the same text for any input.
    struct Prints(&'static str);
    impl TextProcessor for Prints {
        fn process(&mut self, _: &Text, _: &TextContext, budget: &Budget) -> Result<TextOutput, StageError> {
            Ok(TextOutput { text: Text::from_str(self.0, budget)?, effects: Vec::new() })
        }
        fn apply(&mut self, _: &Effect, _: &Budget) -> Result<(), StageError> { Ok(()) }
    }

    #[test]
    fn output_limits_follow_the_configured_rule_across_snapshots() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let budget = budget();
        let mode = ScriptMode::EditOutput;
        let notices = Arc::new(AtomicUsize::new(0));
        let observed = notices.clone();
        let limits = Arc::new(OutputLimits::new(Some(Arc::new(move || { observed.fetch_add(1, Ordering::Relaxed); }))));
        let run_as = |mode, pattern: &'static str, scripts| {
            let mut config = ScriptRunnerConfig::new(scripts);
            config.pattern_limits.compile.max_pattern_units = 4;
            config.skip_limited = true;
            let mut runner = Runner::new(config, Prints(pattern), ResultLimits::NORMAL);
            runner.set_output_limits(limits.clone());
            lossy(&finish(runner.run(request(mode, "ab!", &budget), &budget)).text)
        };
        let run = |pattern, scripts| run_as(mode, pattern, scripts);
        let dynamic = |out| plain("{{x}}", out, mode, "g<cbs>", &budget);
        let later = || plain("!", "?", mode, "", &budget);
        assert_eq!(run("(", vec![dynamic("X"), later()]), "ab?");
        assert_eq!(notices.load(Ordering::Relaxed), 0);
        assert_eq!(run("a|b|c", vec![dynamic("X"), dynamic("Y"), later()]), "ab?");
        assert_eq!(notices.load(Ordering::Relaxed), 1);
        // The cache key still evaluates CBS, but the skipped rule makes no second variable write.
        let mut runner = Runner::new(ScriptRunnerConfig::new(vec![dynamic("X")]), MarkCbs { calls: 0 }, ResultLimits::NORMAL);
        runner.set_output_limits(limits.clone());
        assert_eq!(finish(runner.run(request(mode, "ab!", &budget), &budget)).effects.len(), 1);
        // The final pass has a different expansion and order. Only a changed rule can replace the text.
        assert_eq!(run("a", vec![later(), plain("b", "B", mode, "", &budget), dynamic("X"), dynamic("Z")]), "ZB?");
        // A rule of another type is another rule.
        let process = ScriptMode::EditProcess;
        assert_eq!(run_as(process, "a", vec![plain("{{x}}", "X", process, "g<cbs>", &budget)]), "Xb!");
    }

    #[test]
    fn patterns_run_on_the_regress_tables() {
        let budget = budget();
        // Property classes and non-ASCII ignore case use the engine tables even for patterns built by CBS.
        let run = |pattern: &str, flag: &str| -> Result<String, StageError> {
            let mut config = ScriptRunnerConfig::new(vec![plain(pattern, "X", ScriptMode::EditOutput, flag, &budget)]);
            config.lua_listeners = true;
            let mut runner = Runner::new(config, Prints("é"), ResultLimits::NORMAL);
            let step = match runner.run(request(ScriptMode::EditOutput, "aé", &budget), &budget)? {
                Step::NeedsHost(_) => runner.resume(HostReply::Value(Value::Undefined), &budget)?,
                done => done,
            };
            Ok(lossy(&finish(Ok(step)).text))
        };
        let ok = |value: &str| Ok(value.to_string());
        assert_eq!(run("\\p{L}", "gu"), ok("XX"));
        assert_eq!(run("É", "gi"), ok("aX"));
        assert_eq!(run("{{x}}", "gi<cbs>"), ok("aX"));
        assert_eq!(run("A", "gi"), ok("Xé"));
    }

    #[test]
    fn stored_scripts_of_another_type_read_by_the_stored_value_rule() {
        let budget = budget();
        let run = |scripts: &str, input: &str| -> Result<String, StageError> {
            let scripts = risunest_ir::parse_json(scripts, &budget).unwrap();
            let scripts = scripts.stored_list().iter().map(|script| CustomScript::from_value(script, &budget)).collect::<Result<Vec<_>, _>>()?;
            let mut runner = Runner::new(ScriptRunnerConfig::new(scripts), NoCbs, ResultLimits::NORMAL);
            Ok(lossy(&finish(runner.run(request(ScriptMode::EditOutput, input, &budget), &budget)).text))
        };
        let ok = |value: &str| Ok(value.to_string());
        // An entry that is not an object never runs; a number or boolean field reads in its string form.
        assert_eq!(run(r#"[null, 7, "s", [], {"in": 7, "out": 8, "type": "editoutput"}]"#, "a7b7"), ok("a8b8"));
        assert_eq!(run(r#"[{"in": true, "out": false, "type": "editoutput"}]"#, "true!"), ok("false!"));
        // An array or object reads as empty text: an empty pattern never runs, and an empty replacement removes.
        assert_eq!(run(r#"[{"in": {"a": 1}, "out": "X", "type": "editoutput"}, {"in": [1, 2], "out": "Y", "type": "editoutput"}]"#, "a1,2"),
            ok("a1,2"));
        assert_eq!(run(r#"[{"in": "b", "out": [1, 2], "type": "editoutput"}, {"in": "c", "out": {}, "type": "editoutput"}]"#, "abcd"), ok("ad"));
        // A missing or null pattern or replacement reads as empty text, not as `undefined` or `null`.
        assert_eq!(run(r#"[{"out": "X", "type": "editoutput"}, {"in": null, "out": "Y", "type": "editoutput"}]"#, "null"), ok("null"));
        assert_eq!(run(r#"[{"in": "b", "type": "editoutput"}, {"in": "c", "out": null, "type": "editoutput"}]"#, "abcd"), ok("ad"));
        // A flag reads the same way: under `ableFlag`, `7` normalizes to `u` (first match only), an object or null to `g`.
        assert_eq!(run(r#"[{"in": "a", "out": "X", "type": "editoutput", "flag": 7, "ableFlag": true}]"#, "aa"), ok("Xa"));
        assert_eq!(run(r#"[{"in": "a", "out": "X", "type": "editoutput", "flag": {"g": 1}, "ableFlag": true}]"#, "aa"), ok("XX"));
        assert_eq!(run(r#"[{"in": "a", "out": "X", "type": "editoutput", "flag": null, "ableFlag": true}]"#, "aa"), ok("XX"));
    }

    #[test]
    fn a_stopped_rule_stays_out_of_the_other_rows_of_the_prompt() {
        let budget = budget();
        let mode = ScriptMode::EditProcess;
        let mut config = ScriptRunnerConfig::new(vec![plain("(?=a)(?:a+)+$", "X", mode, "", &budget), plain("!", "?", mode, "", &budget)]);
        config.match_limits = MatchLimits { work_units: 100_000, ..DEFAULT_MATCH_LIMITS };
        let mut runner = Runner::new(config, NoCbs, ResultLimits::NORMAL);
        runner.set_output_limits(Arc::new(OutputLimits::new(None)));
        assert_eq!(lossy(&finish(runner.run(request(mode, "aa", &budget), &budget)).text), "X");
        let stuck = catastrophic();
        assert_eq!(lossy(&finish(runner.run(request(mode, &stuck, &budget), &budget)).text), stuck.replace('!', "?"));
        assert_eq!(lossy(&finish(runner.run(request(mode, "aaa!", &budget), &budget)).text), "aaa?");
        assert_eq!(lossy(&finish(runner.run(request(mode, "aaa", &budget), &budget)).text), "aaa");
    }

    /// One send with a memory that others share, over `text` with one rule: what the rule leaves, and whether it was stopped.
    fn send(memory: &Arc<TimeoutMemory>, rule: CustomScript, text: &str, limits: MatchLimits, budget: &Budget) -> (String, bool) {
        let told = Arc::new(AtomicBool::new(false));
        let seen = told.clone();
        let mode = rule.mode.unwrap();
        let mut config = ScriptRunnerConfig::new(vec![rule]);
        config.match_limits = limits;
        let mut runner = Runner::new(config, NoCbs, ResultLimits::NORMAL);
        runner.set_output_limits(Arc::new(OutputLimits::new(Some(Arc::new(move || seen.store(true, Ordering::Relaxed)))).with_memory(memory.clone())));
        let text = lossy(&finish(runner.run(request(mode, text, budget), budget)).text);
        (text, told.load(Ordering::Relaxed))
    }

    #[test]
    fn a_search_that_ran_out_of_time_stays_out_of_the_later_sends() {
        let budget = budget();
        let memory = Arc::new(TimeoutMemory::default());
        let no_time = MatchLimits { time: Duration::ZERO, ..DEFAULT_MATCH_LIMITS };
        let (output, process) = (ScriptMode::EditOutput, ScriptMode::EditProcess);
        let kept = |text: &str| (text.to_string(), false);
        let (pattern, flag) = ("(?=a)a", "");
        for out in ["X", "@@move_top X"] {
            let run = |pattern: &str, out: &str, mode, flag: &str, text: &str| {
                send(&memory, plain(pattern, out, mode, flag, &budget), text, DEFAULT_MATCH_LIMITS, &budget)
            };
            assert_eq!(send(&memory, plain(pattern, out, output, flag, &budget), "ab", no_time, &budget), ("ab".into(), true), "{out}");
            // The same rule is left out for the same text alone, and the person is not told again.
            assert_eq!(run(pattern, out, output, flag, "ab"), kept("ab"), "{out}");
            assert_ne!(run(pattern, out, output, flag, "cab"), kept("cab"), "{out}");
            for (pattern, out, mode, flag) in [("(?=a)[a]", out, output, flag), (pattern, "Y", output, flag), (pattern, out, process, flag),
                (pattern, out, output, "gi")] {
                let changed = run(pattern, out, mode, flag, "ab");
                assert!(changed.0 != "ab" && !changed.1, "{pattern} {out} {mode:?} {flag}: {changed:?}");
            }
        }
    }

    #[test]
    fn a_plan_that_ran_out_of_time_stays_out_of_the_later_sends() {
        let budget = budget();
        let memory = Arc::new(TimeoutMemory::default());
        let run = |time: Duration, text: &str| {
            // The first rule looks for one match, whatever the time, and leaves a text that nothing has read as units.
            let mut config = ScriptRunnerConfig::new(vec![plain("b", "c", ScriptMode::EditOutput, "u", &budget), plain("a", "X", ScriptMode::EditOutput, "g", &budget)]);
            config.match_limits.time = time;
            let mut runner = Runner::new(config, NoCbs, ResultLimits::NORMAL);
            runner.set_output_limits(Arc::new(OutputLimits::default().with_memory(memory.clone())));
            let text = lossy(&finish(runner.run(request(ScriptMode::EditOutput, text, &budget), &budget)).text);
            (text, runner.report().skipped.len())
        };
        assert_eq!(run(Duration::ZERO, "ab"), ("ac".into(), 1));
        assert_eq!(run(DEFAULT_MATCH_LIMITS.time, "ab"), ("ac".into(), 0));
        assert_eq!(run(DEFAULT_MATCH_LIMITS.time, "aab"), ("XXc".into(), 0));
    }

    #[test]
    fn a_stop_that_nobody_was_told_of_is_told_by_the_next_run_that_can() {
        let budget = budget();
        let rule = || plain("(?=a)a", "X", ScriptMode::EditOutput, "", &budget);
        let silent = |memory: &Arc<TimeoutMemory>, time: Duration| {
            let mut config = ScriptRunnerConfig::new(vec![rule()]);
            config.match_limits.time = time;
            let mut runner = Runner::new(config, NoCbs, ResultLimits::NORMAL);
            runner.set_output_limits(Arc::new(OutputLimits::default().with_memory(memory.clone())));
            assert_eq!(lossy(&finish(runner.run(request(ScriptMode::EditOutput, "ab", &budget), &budget)).text), "ab");
            runner.report().untold.clone()
        };
        let later = DEFAULT_MATCH_LIMITS.time;
        let told = |memory: &Arc<TimeoutMemory>| send(memory, rule(), "ab", DEFAULT_MATCH_LIMITS, &budget);
        for with_notice in [true, false] {
            let memory = Arc::new(TimeoutMemory::default());
            // Two runs that say nothing leave it to the next.
            for time in [Duration::ZERO, later] { drop(silent(&memory, time)); }
            if with_notice { assert_eq!(told(&memory), ("ab".into(), true)); } else { assert!(silent(&memory, later).tell()); }
            assert!(!silent(&memory, later).tell());
            assert_eq!(told(&memory), ("ab".into(), false));
        }
    }

    #[test]
    fn only_a_search_that_ran_out_of_time_is_kept_for_the_later_sends() {
        let budget = budget();
        let memory = Arc::new(TimeoutMemory::default());
        // Keeps an entry for every character.
        let rule = || plain("(?=a)(a|b)*[c-z]", "X", ScriptMode::EditOutput, "", &budget);
        let text = "ab".repeat(2000);
        let limits = MatchLimits { allocation_bytes: 1 << 16, ..DEFAULT_MATCH_LIMITS };
        for _ in 0..2 { assert_eq!(send(&memory, rule(), &text, limits, &budget), (text.clone(), true)); }
    }

    #[test]
    fn a_repeat_back_source_that_ran_out_of_time_stays_out_of_the_later_sends() {
        let budget = budget();
        let memory = Arc::new(TimeoutMemory::default());
        let run = |time: Duration, source: &str| {
            let mut config = ScriptRunnerConfig::new(vec![plain("(?=a)(?:a+)+$", "@@repeat_back end", ScriptMode::EditOutput, "", &budget)]);
            config.match_limits.time = time;
            let mut runner = Runner::new(config, NoCbs, ResultLimits::NORMAL);
            runner.set_output_limits(Arc::new(OutputLimits::default().with_memory(memory.clone())));
            let run = ScriptRequest { chat_index: 1, ..request(ScriptMode::EditOutput, "b", &budget) };
            assert!(matches!(runner.run(run, &budget), Ok(Step::NeedsHost(_))));
            let source = HostReply::Value(Value::Text(Text::from_str(source, &budget).unwrap()));
            let text = lossy(&finish(runner.resume(source, &budget)).text);
            (text, runner.report().skipped.len())
        };
        assert_eq!(run(Duration::from_millis(50), &catastrophic()), ("b".into(), 1));
        assert_eq!(run(DEFAULT_MATCH_LIMITS.time, &catastrophic()), ("b".into(), 0));
        assert_eq!(run(DEFAULT_MATCH_LIMITS.time, "caa"), ("baa".into(), 0));
    }

    #[test]
    fn a_long_plan_with_an_order_that_is_no_number_runs_every_rule() {
        let budget = budget();
        let scripts = (0..70).map(|index| plain("$", "x", ScriptMode::EditOutput, if index == 3 { "g<order x>" } else { "g" }, &budget)).collect();
        let mut runner = Runner::new(ScriptRunnerConfig::new(scripts), NoCbs, ResultLimits::NORMAL);
        assert_eq!(lossy(&finish(runner.run(request(ScriptMode::EditOutput, "a", &budget), &budget)).text), format!("a{}", "x".repeat(70)));
    }

    /// The value of every macro, which a listener changes between two runs.
    struct Changing(&'static str);
    impl TextProcessor for Changing {
        fn process(&mut self, input: &Text, _: &TextContext, budget: &Budget) -> Result<TextOutput, StageError> {
            let text = lossy(input);
            let shown = match (text.find("{{"), text.rfind("}}")) {
                (Some(start), Some(end)) => format!("{}{}{}", &text[..start], self.0, &text[end + 2..]),
                _ => text,
            };
            Ok(TextOutput { text: Text::from_str(&shown, budget)?, effects: Vec::new() })
        }
        fn apply(&mut self, _: &Effect, _: &Budget) -> Result<(), StageError> { Ok(()) }
    }

    #[test]
    fn a_rule_that_can_read_the_conversation_runs_again_for_the_same_text() {
        let budget = budget();
        let text = |value: &str| Text::from_str(value, &budget).unwrap();
        for (out, second) in [("{{getvar::x}}", "a2"), ("{{random::{{getvar::x}}}}", "a2"), ("{{rollp::6}}", "a2"),
            ("{{random::1::2}}", "a1"), ("{{random}}", "a1"), ("{{ Rand_int::1::2}}", "a1")] {
            let mut config = ScriptRunnerConfig::new(vec![plain("b", out, ScriptMode::EditOutput, "", &budget),
                plain("a", "@@emo happy", ScriptMode::EditOutput, "", &budget)]);
            config.emotions = Some(vec![(text("happy"), text("happy.png"))]);
            let mut runner = Runner::new(config, Changing("1"), ResultLimits::NORMAL);
            let mut runs = Vec::new();
            for value in ["1", "2"] {
                runner.processor().0 = value;
                let output = finish(runner.run(request(ScriptMode::EditOutput, "ab", &budget), &budget));
                runs.push((lossy(&output.text), runner.report().emotions.len()));
            }
            assert_eq!(runs, [("a1".into(), 1), (second.into(), 0)], "{out}");
        }
    }

    #[test]
    fn plans_follow_script_changes() {
        let budget = budget();
        let mut runner = Runner::new(ScriptRunnerConfig::new(vec![plain("a", "b", ScriptMode::EditOutput, "u", &budget)]), NoCbs, ResultLimits::NORMAL);
        assert_eq!(lossy(&finish(runner.run(request(ScriptMode::EditOutput, "aa", &budget), &budget)).text), "ba");
        assert_eq!(lossy(&finish(runner.run(request(ScriptMode::EditOutput, "ab", &budget), &budget)).text), "bb");
        runner.config_mut().unwrap().scripts = vec![plain("a", "c", ScriptMode::EditOutput, "g", &budget)];
        assert_eq!(lossy(&finish(runner.run(request(ScriptMode::EditOutput, "ab", &budget), &budget)).text), "cb");
    }

    #[test]
    fn replace_output_is_charged_as_it_grows() {
        let budget = budget();
        let template = "x".repeat(30);
        let mut runner = Runner::new(ScriptRunnerConfig::new(vec![plain("(?=a)[^b]", &template, ScriptMode::EditOutput, "g", &budget)]), NoCbs,
            ResultLimits::NORMAL);
        let before = budget.peak_bytes();
        let output = finish(runner.run(request(ScriptMode::EditOutput, &"a".repeat(1000), &budget), &budget));
        assert_eq!(output.text.len_units(), 30_000);
        // The UTF-16 output buffer, not only the text made from it.
        assert!(budget.peak_bytes() - before >= 2 * 30_000, "{}", budget.peak_bytes() - before);
    }

    #[test]
    fn move_captures_are_charged_while_they_live() {
        let size = 4000;
        let input = "a".repeat(size);
        let peak = |pattern: &str| {
            let budget = budget();
            let mut runner = Runner::new(ScriptRunnerConfig::new(vec![plain(pattern, "@@move_top", ScriptMode::EditOutput, "g", &budget)]),
                NoCbs, ResultLimits::NORMAL);
            let output = finish(runner.run(request(ScriptMode::EditOutput, &input, &budget), &budget));
            assert_eq!(lossy(&output.text), "@@move_top\n");
            budget.peak_bytes()
        };
        // The whole match and the group are both copied for each match.
        let (plain_peak, captured_peak) = (peak("a+"), peak("(a+)"));
        assert!(captured_peak >= plain_peak + 2 * size, "{plain_peak} {captured_peak}");
    }
}
