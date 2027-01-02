//! `native_script_input`: the input stage of a chat-screen send. The input trigger and Lua edit listeners run
//! before the `editinput` plugin handlers, CBS over the input, the `editinput` regex scripts, then the
//! user row, or the `*says nothing*` row for a blank input. The whole stage commits once unless handlers run.
//! Then `trigger` commits first so the page can adopt its writes, `handlers` calls the WebView with writes
//! unpaused, and `chained` runs the rest over their text and the updated store. Scripts that wait, loop or need the page,
//! a model or token counts run as an interaction before the same later calls. Each call starts from the revision the
//! WebView saved. What a script made is stored also when other writers committed meanwhile, unless they changed the
//! conversation's messages. Replaying a request id returns its first reply.

use crate::cbs_records;
use crate::native_generation::cbs::{send_model_info, LuaSeed, PluginProvider};
use crate::native_generation::inputs::{HistoryWindowRequest, PreparationError, PreparationSnapshot, SendMode};
use crate::native_generation::interaction::{input_request, kept_note, rows, stored_note, StoredNote};
use crate::native_generation::operation::{history_id_vacant, StoredHistory, StoredWindow};
use crate::native_generation::lua_admission::{self, LuaRecords};
use crate::native_generation::preparation_effects::{preparation_variables, settled, PreparedRecord, RecordUnit};
use super::lua_thread::{RequestListenerNoticeSink, ScriptNotice};
use crate::native_generation::prepare::PREPARATION_LIMITS;
use crate::native_generation::Patterns;
use crate::native_generation::redraw::{trigger_row, RedrawSink, Redraws};
use crate::native_generation::root_defaults;
use crate::native_generation::service::{history_window_selector, GenerationError};
use crate::native_tokenizer::GenerationCounter;
use crate::persistent_store::generation::{past_history_limit, COMPLETE_HISTORY_BYTES, MAX_HISTORY_BYTES};
use crate::persistent_store::lww::UnitMutation;
use crate::persistent_store::takeover::{TakeoverRequest, WithTakeover};
use crate::persistent_store::script_access::{error, same_script_value, ExistenceFence, FrozenAttempt, MessageFence, RecoveryIssue, Resolution, ScriptVariable,
    Splice, Target};
use crate::persistent_store::{PersistentStore, PersistentStoreState, StoreError, StoreResult};
use crate::render_display_regex::run_limits;
use risunest_cbs_experimental::cbs::processor::{LocalTime, Processor, Snapshot};
use risunest_ir::clock::{Clock, System};
use risunest_ir::rng::{OsEntropy, Rng};
use risunest_ir::stage::{CbsConditions, Effect, HostReply, HostRequest, LuaMode, LuaTrigger, LuaView, ScriptMode, ScriptRequest, ScriptRunner, StageError, Step, TokenCounter, TokenInput,
    TriggerRunner};
use risunest_ir::{json::parse_json, writes::Writes, Budget, Text, Value as Ir};
use risunest_prompt::machine::PromptInput;
use risunest_records::history_window::{token_budget, Selector};
use risunest_records::modules::SelectedModules;
use risunest_regex::{cache::ResultLimits, runner::{Runner, ScriptRunnerConfig, Untold}, script::CustomScript};
use risunest_tokenizer::tiktoken::Encoding;
use risunest_triggers::input::MessageIds;
use risunest_triggers::runner::{admit, reaches_loop, reaches_sends, reaches_tokenize, reaches_wait, Dependencies, TriggerRun};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{atomic::AtomicBool, Arc, Condvar, Mutex, OnceLock, PoisonError};
use tauri::{AppHandle, Manager};

/// The replies a replay can still find.
const REMEMBERED: usize = 64;
/// The tries to store what a script made while other writers commit first.
const COMMITS: u32 = 8;
const SAYS_NOTHING: &str = "*says nothing*";

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Zone { pub transitions: Vec<(i64, i64)>, pub end: i64 }

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct InputPlugins {
    /// All plugins have finished starting.
    pub settled: bool,
    /// `pluginV2.editinput.size`.
    pub edit_input: u32,
    /// The provider of the chosen model.
    #[serde(default)]
    pub provider: Option<PluginProvider>,
}

/// The WebView state the stage reads.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct InputHost {
    pub time_zone: Zone,
    #[serde(default)]
    pub cbs: Option<cbs_records::CbsHost>,
    /// A recovery start keeps regex off, so only the character's scripts run.
    pub regex_excluded: bool,
    pub plugins: InputPlugins,
}

/// The part of the stage a call runs. An input the `editinput` plugin handlers see takes `trigger`, `handlers`, then `chained`
/// over their text, or `stopped` when the send stopped or left the conversation while they ran. An interaction takes the
/// place of the trigger call.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum InputPhase {
    /// The whole stage, for an input no plugin handler sees.
    #[default]
    Whole,
    /// A nonblank composer with no CBS or input handlers at the page's saved revision.
    Append,
    /// Continue on an empty composer opens only the last row of a limited history.
    Tail,
    /// Admission and the input trigger, before the WebView's handlers see the conversation.
    Trigger,
    /// Validate the target, then call the handlers through the WebView. Nothing is written.
    Handlers,
    /// The stage after the scripts and the handlers, over their text: an empty text is not a blank input.
    Chained,
    /// As `chained`, without the commit: only the `@@emo` matches the WebView records.
    Stopped,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct InputRequest {
    pub request_id: String,
    pub character_id: String,
    pub conversation_id: String,
    /// The revision the WebView's save reached before the call.
    pub expected_revision: i64,
    pub library_identity: String,
    pub binding_authority: risunest_sync_wire::stamp::DecimalU64,
    /// The preset whose settings the WebView shows.
    pub effective_preset_id: String,
    /// The composer text with its `{{inlayed::<file>}}` suffixes.
    pub text: String,
    /// The history window of the send; null reads the complete conversation.
    #[serde(default)]
    pub history_window: Option<HistoryWindowRequest>,
    pub host: InputHost,
    #[serde(default)]
    pub phase: InputPhase,
    /// A manual retry asks only about the original reservation.
    #[serde(default)]
    pub resolve_only: bool,
}

impl InputRequest {
    /// A blank composer. The empty text the plugin handlers return is not one.
    fn blank(&self) -> bool { matches!(self.phase, InputPhase::Whole | InputPhase::Tail) && self.text.is_empty() }

    fn initial(&self) -> bool { matches!(self.phase, InputPhase::Whole | InputPhase::Tail | InputPhase::Append | InputPhase::Trigger) }

    fn runs_trigger(&self) -> bool { self.initial() && !self.blank() }
}

/// Retained with the receipt even if Lua changed only the input text.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InputLua {
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    #[serde(skip_serializing_if = "ScriptNotice::is_empty")]
    lua_input_notice: ScriptNotice,
    #[serde(skip_serializing_if = "ScriptNotice::is_empty")]
    lua_input_trigger_notice: ScriptNotice,
    /// What the scripts asked to draw again once their writes are adopted.
    #[serde(skip_serializing_if = "Redraws::is_empty")]
    redraw: Redraws,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct AppendedInput { index: i64, message: Value }

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub(crate) enum InputReply {
    /// The stage committed `revision`, changing these units. `emotions` are the `[name, image]` pairs of the `@@emo`
    /// rules that matched, in order, for the WebView to record.
    Committed { revision: i64, affected_unit_keys: Vec<String>, emotions: Vec<(String, String)>,
        /// A limit stopped an `editinput` rule, and the row went on without it.
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        regex_timeout_notice: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        appended: Option<AppendedInput>,
        #[serde(flatten)] lua: InputLua },
    /// Only the durable receipt of the final input remains.
    Recovered { revision: i64 },
    /// A blank input that appends nothing or a trigger that leaves no writes.
    Unchanged { revision: i64, #[serde(flatten)] lua: InputLua },
    /// Decided before any effect: the scripts need what `name` says, so they run as an interaction, which has the page
    /// and the network. `chained` or `handlers` follows over the text it returns.
    Interactive { name: Cow<'static, str> },
    /// The target moved past the request's revision, or a native generation owns it.
    Stale { reason: String, #[serde(flatten)] lua: InputLua },
    /// The stage cannot run, or a script failed: this call wrote nothing. `message` is the text TypeScript shows in place of the name.
    Failed { name: String, #[serde(skip_serializing_if = "Option::is_none")] message: Option<String>, #[serde(flatten)] lua: InputLua },
    /// The `handlers` call's result: the text the handlers returned.
    Chained { text: String },
    /// The send stopped: this call wrote nothing. `emotions` are as in `Committed`.
    Cancelled { emotions: Vec<(String, String)> },
}

impl InputReply {
    /// The revision and the units of a commit.
    fn committed(&self) -> Option<(i64, &[String])> {
        match self { Self::Committed { revision, affected_unit_keys, .. } => Some((*revision, affected_unit_keys)), _ => None }
    }
}

fn stale(reason: &str) -> InputReply { InputReply::Stale { reason: reason.to_owned(), lua: InputLua::default() } }
pub(crate) fn failed(name: impl Into<String>) -> InputReply { InputReply::Failed { name: name.into(), message: None, lua: InputLua::default() } }

/// What the stage commits.
#[derive(Debug)]
pub(crate) struct Prepared {
    /// The rows a history window gives an ID, by absolute index.
    pub edits: BTreeMap<i64, Value>,
    /// The appended row.
    pub row: Option<Value>,
    pub emotions: Vec<(String, String)>,
    /// The stops of the scripts and the trigger that the reply of the commit tells of.
    pub untold: Untold,
    pub trigger: Triggered,
}

/// What the `input` trigger leaves for the commit: its edit of the rows, the chat variables it changed in the order of
/// their first write with the last value of each, and its author note with the one it was written over.
#[derive(Debug, Default)]
pub(crate) struct Triggered {
    pub rows: rows::Changes,
    pub variables: Vec<(String, ScriptVariable)>,
    pub note: Option<(Value, StoredNote)>,
    pub records: Vec<PreparedRecord>,
    pub untold: Untold,
}

/// The records the stage reads, with the history rows the CBS sees.
pub(crate) struct Records {
    pub input: PromptInput,
    /// The stored conversation length.
    pub total: usize,
    pub snapshot: PreparationSnapshot,
}

/// The name of an `input` trigger that can reach `v2Tokenize`: the count needs the model's tokenizer, which the stage
/// does not load, so it runs as an interaction.
const TOKENIZE: &str = "trigger-effect-v2Tokenize";

/// The name of an `input` trigger that can reach `v2Wait`. The page's saves are held while the stage runs, and Stop does
/// not end it, so a trigger that waits runs as an interaction.
const WAIT: &str = "trigger-effect-v2Wait";

/// The name of an `input` trigger that can reach a loop, which may go on until a button or Stop ends it.
const LOOP: &str = "trigger-effect-v2Loop";

/// The name of an `input` trigger that can reach `/multisend`, whose requests the page makes after an interaction.
const SENDS: &str = "trigger-sends";

/// The records and host state `risuChatParser` reads during the stage, as the Send route captures them.
fn snapshot(input: &PromptInput, host: &InputHost, budget: &Budget) -> Result<Snapshot, StageError> {
    let cbs_records::Records { user, mut database } = cbs_records::read(input, None, true, budget,
        |settings, model| send_model_info(settings, model, host.plugins.provider.as_ref(), None, budget))?;
    database.local_time = cbs_records::local_time_zone(&host.time_zone.transitions, host.time_zone.end)
        .map(|zone| LocalTime { zone, ..LocalTime::default() });
    cbs_records::send_snapshot(user, database, host.cbs.as_ref(), budget)
}

/// The modules `getModules()` selects for the conversation.
fn modules(input: &PromptInput, budget: &Budget) -> Result<SelectedModules, StageError> {
    crate::script_records::selected_modules(input, budget)
}

/// Only the initial, nonblank call admits scripts. Subsequent calls may see different settings after plugins run.
fn admit_input(records: &Records, budget: &Budget) -> Result<Option<Vec<(Text, bool)>>, StageError> {
    let modules = modules(&records.input, budget)?;
    let triggers = crate::native_generation::trigger_input(&records.input, &modules, budget)?;
    let request = input_request();
    admit(&triggers, &request, Dependencies { lua: true, records: true, ..Dependencies::default() }, budget)?;
    if reaches_tokenize(&triggers, &request, budget)? { return Err(StageError::Unsupported(Cow::Borrowed(TOKENIZE))); }
    if reaches_wait(&triggers, &request, budget)? { return Err(StageError::Unsupported(Cow::Borrowed(WAIT))); }
    if reaches_loop(&triggers, &request, budget)? { return Err(StageError::Unsupported(Cow::Borrowed(LOOP))); }
    if reaches_sends(&triggers, &request, budget)? { return Err(StageError::Unsupported(Cow::Borrowed(SENDS))); }
    lua_admission::screen_input(&triggers, &request, budget)
}

/// One `Math.random()` for the trigger and the script step after it.
struct SharedRng<R>(Arc<Mutex<R>>);

impl<R> Clone for SharedRng<R> {
    fn clone(&self) -> Self { Self(Arc::clone(&self.0)) }
}

impl<R: Rng> Rng for SharedRng<R> {
    fn random(&mut self) -> Result<f64, risunest_ir::Error> { self.0.lock().unwrap_or_else(PoisonError::into_inner).random() }
}

/// The IDs of the rows the trigger appends, drawn as the stage draws its own.
struct Ids<'a>(&'a mut dyn FnMut() -> String);

impl MessageIds for Ids<'_> {
    fn next_id(&mut self, budget: &Budget) -> Result<Text, StageError> { Ok(Text::from_str(&(self.0)(), budget)?) }
}

/// TypeScript counts the system prompts an `input` trigger adds and discards the count; the stage skips it.
struct SkippedCounts;

impl TokenCounter for SkippedCounts {
    fn count(&mut self, _: TokenInput<'_>, _: &Budget) -> Result<Step<u32>, StageError> { Ok(Step::Done(0)) }

    fn resume(&mut self, _: HostReply, _: &Budget) -> Result<Step<u32>, StageError> {
        Err(StageError::Invalid(Cow::Borrowed("resume")))
    }
}

fn effect_error(error: PreparationError) -> StageError {
    match error {
        PreparationError::Invalid(name) => StageError::Invalid(Cow::Owned(name)),
        _ => StageError::Invalid(Cow::Borrowed("effect")),
    }
}

/// As in prompt preparation, the trigger retains the message edits and locals. Prefix the writes it
/// handed to us before the host call, so Lua reads the complete, uncommitted conversation.
fn answer_lua(mut request: HostRequest, effects: &[Effect], snapshot: &PreparationSnapshot, records: &mut LuaRecords,
    listeners: &[(Text, bool)], notice: &mut ScriptNotice, redraw: &mut Redraws, budget: &Budget) -> Result<HostReply, StageError> {
    if let HostRequest::Lua { view, .. } = &mut request {
        let mut prefix = Vec::with_capacity(effects.len() + view.effects.len());
        for effect in effects { prefix.push(effect.copy(budget)?); }
        prefix.append(&mut view.effects);
        view.effects = prefix;
    }
    // One notice covers the trigger and what it runs by name.
    let received = Arc::new(Mutex::new(std::mem::take(notice)));
    let sender = received.clone();
    let sink: RequestListenerNoticeSink = Arc::new(move |raised| {
        sender.lock().unwrap_or_else(PoisonError::into_inner).raise(raised);
    });
    let redraws = Arc::new(Mutex::new(std::mem::take(redraw)));
    let asked = redraws.clone();
    let asked: RedrawSink = Arc::new(move |row| asked.lock().unwrap_or_else(PoisonError::into_inner).push(row));
    let result = lua_admission::answer_input(request, snapshot, records, listeners, budget, sink, &asked);
    *notice = std::mem::take(&mut *received.lock().unwrap_or_else(PoisonError::into_inner));
    *redraw = std::mem::take(&mut *redraws.lock().unwrap_or_else(PoisonError::into_inner));
    result
}

/// Run both Lua phases against one snapshot. As in sendMain, stopSending is not consulted at input.
fn run_trigger<R: Rng + Send + 'static>(records: &mut Records, request: &InputRequest, rng: SharedRng<R>, clock: Arc<dyn Clock + Send + Sync>,
    new_id: &mut dyn FnMut() -> String, listeners: Option<&[(Text, bool)]>, lua: &mut InputLua, budget: &Budget) -> Result<Triggered, StageError> {
    let modules = modules(&records.input, budget)?;
    let input = crate::native_generation::trigger_input(&records.input, &modules, budget)?;
    let cbs = snapshot(&records.input, &request.host, budget)?;
    let mut cache = LuaRecords::preparation();
    // A trigger may run Lua even when no edit listeners were registered.
    if listeners.is_some() {
        let seed = snapshot(&records.input, &request.host, budget)?;
        cache.set_seed(LuaSeed::new(seed, &modules, rng.clone(), Arc::clone(&clock), budget)?);
    }
    let listeners = listeners.unwrap_or_default();
    let text = Processor::with_clock(cbs, rng.clone(), clock);
    let untold = Untold::default();
    let patterns = Patterns::new(None).with_untold(&untold);
    let mut run = TriggerRun::new(input, text, SkippedCounts, patterns, rng, Ids(new_id)).with_lua().with_records();
    let mut step = run.run(input_request(), budget)?;
    let mut effects = Writes::default();
    loop {
        for row in run.take_refreshes() {
            if let Some(row) = trigger_row(row.as_ref()) { lua.redraw.push(row); }
        }
        match step {
            Step::Done(output) => { effects.extend(output.effects); break; }
            Step::NeedsHost(call @ HostRequest::Lua { .. }) => {
                effects.extend(run.take_effects());
                let reply = answer_lua(call, &effects, &records.snapshot, &mut cache, listeners, &mut lua.lua_input_trigger_notice, &mut lua.redraw, budget)?;
                step = run.resume(reply, budget)?;
            }
            Step::NeedsHost(_) => return Err(StageError::Unsupported(Cow::Borrowed("trigger-host"))),
        }
    }
    if !listeners.is_empty() {
        let call = HostRequest::Lua { trigger: LuaTrigger::Edit { index: Some(-1) }, mode: LuaMode::Script(ScriptMode::EditInput),
            payload: Ir::Text(Text::from_str(&request.text, budget)?), view: LuaView::default() };
        match answer_lua(call, &effects, &records.snapshot, &mut cache, listeners, &mut lua.lua_input_notice, &mut lua.redraw, budget)? {
            HostReply::Lua(reply) => {
                match reply.value {
                    Ir::Text(text) => lua.text = Some(lossy(&text)),
                    Ir::Undefined | Ir::Null => {}
                    // TypeScript's send ends with an error too.
                    _ => return Err(StageError::Invalid(Cow::Borrowed("lua-edit-result"))),
                }
                effects.extend(reply.effects);
            }
            HostReply::Failed { message } => return Err(StageError::Host(message.units().collect())),
            HostReply::Cancelled => return Err(StageError::Cancelled),
            HostReply::Unsupported(name) => return Err(StageError::Unsupported(name)),
            _ => return Err(StageError::Invalid(Cow::Borrowed("lua-edit-reply"))),
        }
    }
    if effects.is_empty() { return Ok(Triggered { untold, ..Triggered::default() }); }
    let messages = effects.take_if(|effect| matches!(effect, Effect::Message(_)));
    let (plan, converted) = preparation_variables(&records.snapshot, &*effects);
    converted.map_err(effect_error)?;
    // A trigger writes no summary field.
    if plan.last_memory.is_some() || plan.supa_memory_data.is_some() || plan.hypa_v2_data.is_some() || plan.hypa_v3_data.is_some() {
        return Err(StageError::Invalid(Cow::Borrowed("effect")));
    }
    // Whole runs CBS immediately, before the store can supply the updated fields.
    for record in &plan.records {
        let value = record.value.as_ref().map(|value| ir(value, budget)).transpose()?.unwrap_or(Ir::Undefined);
        match &record.unit {
            RecordUnit::Character(field) => records.input.character.define(Text::from_str(field, budget)?, value, budget)?,
            RecordUnit::LocalLore => records.input.conversation.define(Text::from_str("localLore", budget)?, value, budget)?,
            RecordUnit::Persona(id) => {
                records.input.root.define(Text::from_str("personaPrompt", budget)?, value, budget)?;
                let personas = &mut records.snapshot.root["personas"];
                if let Some(persona) = personas.as_array_mut().and_then(|list| list.iter_mut().find(|p| p["id"] == id.as_str())) {
                    persona["personaPrompt"] = record.value.clone().unwrap_or(Value::Null);
                    records.input.root.define(Text::from_str("personas", budget)?, ir(personas, budget)?, budget)?;
                }
            }
        }
    }
    let mut triggered = Triggered { records: plan.records, untold, ..Triggered::default() };
    if !messages.is_empty() {
        let before = records.input.history.as_ref().ok_or_else(|| StageError::Invalid("effect.message".into()))?;
        let edited = rows::edited(before, &messages, budget)?;
        triggered.rows = rows::Changes::plan(&edited, |i, mask| records.snapshot.history.stored_row_masked(i, mask), budget)?;
        records.input.history = Some(edited.as_source(budget)?);
    }
    let mut written: HashMap<&str, usize> = HashMap::new();
    for (name, value) in &plan.assignments {
        // A name whose last write is `undefined` is left out, as the next save leaves it out.
        let value = if plan.removed.contains(name) { ScriptVariable::Undefined } else { ScriptVariable::Value(value.clone()) };
        match written.get(name.as_str()) {
            Some(&at) => triggered.variables[at].1 = value,
            None => {
                written.insert(name.as_str(), triggered.variables.len());
                triggered.variables.push((name.clone(), value));
            }
        }
    }
    if !triggered.variables.is_empty() {
        let mut state = records.snapshot.history.conversation.get("scriptstate").and_then(Value::as_object).cloned().unwrap_or_default();
        // A variable left as it was is not a write, so another writer's value stays.
        triggered.variables.retain(|(name, value)| match (state.get(&format!("${name}")), value) {
            (None, ScriptVariable::Undefined) => false,
            (Some(read), ScriptVariable::Value(value)) => !same_script_value(read, value),
            _ => true,
        });
        for (name, value) in &triggered.variables {
            let key = format!("${name}");
            match value {
                ScriptVariable::Value(value) => { state.insert(key, value.clone()); }
                ScriptVariable::Undefined => { state.shift_remove(&key); }
            }
        }
        records.input.conversation.define(Text::from_str("scriptstate", budget)?, ir(&Value::Object(state), budget)?, budget)?;
    }
    if let Some(note) = plan.note {
        records.input.conversation.define(Text::from_str("note", budget)?, ir(&note.value, budget)?, budget)?;
        triggered.note = Some((note.value, stored_note(&records.snapshot.history.conversation)));
    }
    Ok(triggered)
}

/// `presetRegex`, the character's scripts and the module scripts in that order, or only the character's scripts when
/// the start excludes regex.
fn scripts(input: &PromptInput, modules: &SelectedModules, regex_excluded: bool, budget: &Budget) -> Result<Vec<CustomScript>, StageError> {
    crate::script_records::stored_scripts(input, modules, regex_excluded, budget)
}

fn emotion_images(character: &Ir, budget: &Budget) -> Result<Option<Vec<(Text, Text)>>, StageError> {
    crate::script_records::emotion_images(character, budget)
}

fn lossy(text: &Text) -> String { String::from_utf16_lossy(&text.units().collect::<Vec<_>>()) }

/// The remaining `processScript(char, text, 'editinput')` pass after Lua and plugin hooks:
/// the processed text, the `@@emo` matches and the stops of its rules. A run that meets something it cannot
/// reproduce fails with its name.
pub(crate) fn process<R: Rng + Send>(input: &PromptInput, host: &InputHost, text: &str, rng: R,
    clock: Arc<dyn Clock + Send + Sync>, budget: &Budget) -> Result<(String, Vec<(String, String)>, Untold), StageError> {
    let modules = modules(input, budget)?;
    let mut config = ScriptRunnerConfig::new(scripts(input, &modules, host.regex_excluded, budget)?);
    config.emotions = emotion_images(&input.character, budget)?;
    // TypeScript keeps its script result cache across calls; the stage gives the result of a cold miss.
    config.result_cache = true;
    config.skip_limited = true;
    let processor = Processor::with_clock(snapshot(input, host, budget)?, rng, clock);
    let mut runner = Runner::new(config, processor, ResultLimits::NORMAL);
    runner.set_output_limits(run_limits(None));
    let request = ScriptRequest { mode: ScriptMode::EditInput, input: Text::from_str(text, budget)?, chat_index: -1,
        conditions: CbsConditions::default() };
    let output = match runner.run(request, budget)? {
        Step::Done(output) => output,
        // No Lua listener or plugin hook is configured, and `@@repeat_back` reads nothing at index -1.
        Step::NeedsHost(_) => return Err(StageError::Unsupported(Cow::Borrowed("regex.host"))),
    };
    let emotions = runner.report().emotions.iter()
        .filter_map(|event| event.image.as_ref().map(|image| (lossy(&event.name), lossy(image)))).collect();
    Ok((lossy(&output.text), emotions, runner.report().untold.clone()))
}

/// Assign IDs to window rows, then run only the steps of this phase.
fn prepare<R: Rng + Send + 'static>(records: &mut Records, request: &InputRequest, rng: R,
    clock: Arc<dyn Clock + Send + Sync>, new_id: &mut dyn FnMut() -> String, listeners: Option<&[(Text, bool)]>, lua: &mut InputLua,
    budget: &Budget) -> Result<Prepared, StageError> {
    let mut edits = BTreeMap::new();
    // Opening the window of the option assigns ids once. A shorter trigger edit may reveal earlier rows on the fresh read.
    let start = if request.phase == InputPhase::Tail { Some(records.total.saturating_sub(1)) } else { records.input.history_start };
    if let Some(start) = start.filter(|_| request.initial() && request.history_window.is_some()) {
        for (offset, row) in records.snapshot.history.messages.iter_mut().enumerate() {
            if !history_id_vacant(row, true) { continue; }
            let Some(fields) = row.as_object_mut() else { continue };
            fields.insert("chatId".into(), Value::String(new_id()));
            edits.insert((start + offset) as i64, row.clone());
        }
        if !edits.is_empty() {
            set_rows(&mut records.input, &records.snapshot.history.messages, budget)?;
            records.input.history = Some(records.snapshot.history.required_source(budget)?);
        }
    }
    if request.blank() {
        let say_nothing = match records.input.root.get(b"useSayNothing", budget)? {
            None | Some(Ir::Null | Ir::Undefined) => true,
            Some(value) => value.truthy(),
        };
        let after_user = match records.input.history.as_ref().filter(|source| !source.is_empty()) {
            Some(source) => matches!(source.read(source.len() - 1, risunest_ir::history::Projection::Field("role"), budget)?,
                Ir::Text(role) if role.equals_ascii(b"user")),
            None => false,
        };
        let row = (say_nothing && !after_user).then(|| json!({ "role": "user", "data": SAYS_NOTHING, "name": null, "chatId": new_id() }));
        return Ok(Prepared { edits, row, emotions: Vec::new(), untold: Untold::default(), trigger: Triggered::default() });
    }
    let rng = SharedRng(Arc::new(Mutex::new(rng)));
    let trigger = if request.runs_trigger() {
        run_trigger(records, request, rng.clone(), Arc::clone(&clock), new_id, listeners, lua, budget)?
    } else { Triggered::default() };
    if request.phase == InputPhase::Trigger {
        return Ok(Prepared { edits, row: None, emotions: Vec::new(), untold: trigger.untold.clone(), trigger });
    }
    let (data, emotions, untold) = process(&records.input, &request.host, lua.text.as_deref().unwrap_or(&request.text), rng, Arc::clone(&clock), budget)?;
    let time = clock.now_ms();
    let row = json!({ "role": "user", "data": data, "time": time as i64, "name": null, "chatId": new_id() });
    untold.append(&trigger.untold);
    Ok(Prepared { edits, row: Some(row), emotions, untold, trigger })
}

fn ir(value: &Value, budget: &Budget) -> Result<Ir, StageError> {
    Ok(parse_json(&serde_json::to_string(value).map_err(|_| StageError::Invalid(Cow::Borrowed("records")))?, budget)?)
}

fn set_rows(input: &mut PromptInput, rows: &[Value], budget: &Budget) -> Result<(), StageError> {
    input.conversation.define(Text::from_str("message", budget)?, ir(&Value::Array(rows.to_vec()), budget)?, budget)?;
    Ok(())
}

/// The records as the stage reads them, from a conversation `history` the store read.
fn records(snapshot: PreparationSnapshot, total: usize, budget: &Budget) -> Result<Records, StageError> {
    let history = &snapshot.history;
    let mut conversation = ir(&history.conversation, budget)?;
    conversation.define(Text::from_str("message", budget)?, ir(&Value::Array(history.messages.clone()), budget)?, budget)?;
    let input = PromptInput { assets: snapshot.assets.lower(budget)?, root: ir(&snapshot.root, budget)?, preset: Some(ir(&snapshot.preset, budget)?), character: ir(&history.character, budget)?,
        history: Some(history.required_source(budget)?),
        conversation, history_start: history.window.map(|window| window.start),
        history_ended_at_all_before: history.window.is_some_and(|window| window.ended_at_all_before), continue_instruction: false };
    Ok(Records { input, total, snapshot })
}

fn budget(cancel: Arc<AtomicBool>) -> Budget {
    Budget::new(PREPARATION_LIMITS, cancel).expect("the preparation limits are valid")
}

// A reply found while reading, or a store error.
enum ReadError { Reply(InputReply), Store(StoreError) }
impl From<StoreError> for ReadError { fn from(error: StoreError) -> Self { Self::Store(error) } }

/// The bounds for an explicit continuation tail and token-selected window.
const HISTORY_BYTES: (usize, usize) = (COMPLETE_HISTORY_BYTES, MAX_HISTORY_BYTES);

/// Only the explicit option selects a token window. Ordinary input uses the pinned conversation directly.
fn read_records(store: &mut PersistentStore, request: &InputRequest, lease: &str, (complete_bytes, max_bytes): (usize, usize), budget: &Budget)
    -> Result<Records, ReadError> {
    let records_at_lease = store.generation_root_at_lease(false, lease)?;
    let (root, mut assets) = (records_at_lease.root, records_at_lease.assets);
    let Some(preset) = store.read_preset(&request.effective_preset_id, Some(lease))? else { return Err(ReadError::Reply(failed("preset"))) };
    let mut character = store.generation_character(&request.character_id, lease, &mut assets)?
        .ok_or_else(|| ReadError::Reply(stale("missing-character")))?;
    let mut metadata = store.read_conversation_metadata(&request.character_id, &request.conversation_id, Some(lease))?
        .ok_or_else(|| ReadError::Reply(stale("missing-conversation")))?.value;
    root_defaults::load_lorebooks(&mut character, &mut metadata.conversation);
    let total = usize::try_from(metadata.total_messages).map_err(|_| ReadError::Reply(stale("history-gap")))?;
    let mut snapshot = PreparationSnapshot {
        assets,
        scratch_root: Some(crate::native_generation::prepared_history::ScratchRoot::new(store.repository_root())),
        history: StoredHistory { lua_history: None, revision: request.expected_revision, character, conversation: metadata.conversation, messages: Vec::new(), window: None },
        hypa_v3_window: None, root, preset: preset.value, mode: SendMode::Ordinary, streaming: None,
        defer_streaming_display: None, selected_preset_id: Some(request.effective_preset_id.clone()), host: None, record_units: None,
    };
    let (character_id, conversation_id) = (request.character_id.as_str(), request.conversation_id.as_str());
    if request.history_window.is_some_and(|window| !window.multiplier.is_finite() || window.multiplier < 1.0) {
        return Err(ReadError::Reply(failed("history-window")));
    }
    if request.phase == InputPhase::Tail {
        let start = total.saturating_sub(1);
        snapshot.history.messages = store.generation_read_rows(character_id, conversation_id, lease, start..total, true, complete_bytes)?;
        snapshot.history.window = Some(StoredWindow { start, ended_at_all_before: false });
        return records(snapshot, total, budget).map_err(|error| ReadError::Reply(failed(failure_name(&error))));
    }
    let Some(HistoryWindowRequest { multiplier }) = request.history_window else {
        // An input has no prompt to select. Read the fields its scripts and CBS actually use.
        snapshot.history.window = Some(StoredWindow { start: total, ended_at_all_before: false });
        store.generation_attach_history(&mut snapshot.history, character_id, conversation_id, lease, false)?;
        return records(snapshot, total, budget).map_err(|error| ReadError::Reply(failed(failure_name(&error))));
    };
    // `maxContext` as the Send route's window reads it from the effective preset.
    let max_context = snapshot.preset.get("maxContext").filter(|value| !value.is_null())
        .map_or(4000.0, |value| value.as_f64().unwrap_or_default());
    let mut read = |snapshot: &mut PreparationSnapshot, counter| {
        // Memory `none` keeps at least one row and extends to no summary.
        let selector = Selector::new(total, token_budget(max_context, multiplier), 1.0);
        store.generation_read_window(snapshot, character_id, conversation_id, lease, total, selector, counter, max_bytes)
    };
    // The window is an estimate of what the send reads, so a model whose tokens cannot be counted takes a general count.
    let general = || GenerationCounter::Tiktoken(Encoding::O200kBase);
    let counter = history_window_selector(&snapshot, total, multiplier).ok().flatten().map_or_else(general, |(_, counter, _)| counter);
    let mut result = read(&mut snapshot, counter);
    if matches!(result, Err(GenerationError::Preparation(_))) { result = read(&mut snapshot, general()); }
    match result {
        Ok(()) => {}
        Err(GenerationError::Store(error)) if past_history_limit(&error) => return Err(ReadError::Reply(
            if request.runs_trigger() { InputReply::Interactive { name: Cow::Borrowed("history-limit") } } else { failed("history-limit") })),
        Err(GenerationError::Store(error)) => return Err(error.into()),
        Err(GenerationError::Preparation(_)) => return Err(ReadError::Reply(failed("history-window"))),
    }
    records(snapshot, total, budget).map_err(|error| ReadError::Reply(failed(failure_name(&error))))
}

/// The name a run-time failure reports: a CBS registration the stage declines keeps the Send route's name.
pub(crate) fn failure_name(error: &StageError) -> String {
    match error {
        StageError::Unsupported(name) => match name.strip_prefix("declined:") {
            Some(registration) => format!("cbs.{registration}"),
            None if &**name == "local-time" => "cbs.local-time".into(),
            None => name.to_string(),
        },
        StageError::Invalid(name) | StageError::History(name) => format!("invalid.{name}"),
        StageError::Limit(name) => format!("limit.{name}"),
        StageError::Cancelled => "cancelled".into(),
        StageError::Host(_) => "host".into(),
        _ => "stage".into(),
    }
}

fn reply_for(error: StoreError) -> StoreResult<InputReply> {
    let reply = match &error {
        StoreError::RevisionConflict { .. } => stale("revision"),
        StoreError::Validation { message } => match message.strip_prefix("native-script:") {
            // A group chat of an old store.
            Some("unsupported-character") => failed("character-type"),
            Some("cancelled") => InputReply::Cancelled { emotions: Vec::new() },
            Some(code @ ("stale-authority" | "stale-owner" | "stale-messages" | "missing-conversation" | "missing-character"
                | "protected-target" | "history-gap")) => stale(code),
            _ => return Err(error),
        },
        _ => return Err(error),
    };
    Ok(reply)
}

/// What a stage writes, and the state of the conversation it was made over.
struct Written {
    target: Target,
    revision: i64,
    existence: ExistenceFence,
    messages: MessageFence,
    edits: BTreeMap<i64, Value>,
    splices: Vec<Splice>,
    variables: Vec<(String, ScriptVariable)>,
    note: Option<(Value, StoredNote)>,
    records: Vec<PreparedRecord>,
    /// The user row, when no other row changes and it is short enough for the reply.
    appended: Option<AppendedInput>,
}

impl Written {
    /// The commit with the units it changes, or none when nothing changes, over the revision it names: the one the stage
    /// read, or with `rebased` the present one. A note or record that another writer changed meanwhile stays.
    fn attempt(&self, store: &PersistentStore, request_id: &str, rebased: bool) -> StoreResult<(i64, Option<(FrozenAttempt, Vec<String>)>)> {
        let (revision, note, records) = if rebased {
            let view = store.script_read_view(&self.target)?;
            let (revision, current) = (view.revision, stored_note(&view.metadata));
            let records = self.records.iter()
                .filter_map(|record| view.unit(&self.target, &record.unit).map(|current| settled(record, current)).transpose())
                .collect::<StoreResult<Vec<_>>>()?;
            view.close()?;
            (revision, kept_note(&self.target.conversation_id, self.note.as_ref(), &current), Cow::Owned(records))
        } else { (self.revision, self.note.as_ref().map(|(note, _)| note), Cow::Borrowed(self.records.as_slice())) };
        let staged = store.script_prepare_with_note(&self.target, &self.existence, Some(&self.messages), &self.edits, &self.splices,
            &self.variables, note, &records, revision)?;
        let Some(attempt) = staged.attempt else { return Ok((revision, None)) };
        let attempt = attempt.with_request_id(request_id.to_owned())?;
        let messages = risunest_sync_wire::unit::UnitKey::new(&["messages", &self.target.character_id, &self.target.conversation_id])
            .map_err(|_| error("invalid-target"))?.as_str().to_owned();
        let mut affected_unit_keys = if staged.messages_changed { vec![messages] } else { Vec::new() };
        // The chat variables, author note and record writes.
        for mutation in attempt.commit.unit_mutations.iter().flatten() {
            let (UnitMutation::Set { key, .. } | UnitMutation::Delete { key }) = mutation;
            affected_unit_keys.push(key.as_str().to_owned());
        }
        Ok((revision, Some((attempt, affected_unit_keys))))
    }
}

/// Keep the entire receipt while the write is in flight. A worker can unwind after reserving the
/// journal entry, in which case only the original attempt can determine what was stored.
struct Pending {
    request_id: String,
    written: Written,
    /// The last commit tried, with the units it changes.
    attempt: Option<(FrozenAttempt, Vec<String>)>,
    emotions: Vec<(String, String)>,
    untold: Untold,
    lua: InputLua,
}

impl Pending {
    /// Stores the stage once, after finding out what became of an earlier try. When another writer commits first, what a
    /// script made is prepared again on that commit, since the script must not run twice. Without a script the page
    /// repeats the stage.
    fn store(&mut self, store: &mut PersistentStore, before_reserve: impl Fn() -> StoreResult<()>) -> StoreResult<InputReply> {
        let ran = self.lua.text.is_some();
        let mut left = if ran { COMMITS } else { 1 };
        let mut outcome = Resolution::NotCommitted;
        if let Some((attempt, _)) = &self.attempt {
            outcome = store.script_resolve(attempt)?;
            left -= 1;
        }
        loop {
            match outcome {
                Resolution::Committed(revision) => {
                    let (_, affected_unit_keys) = self.attempt.take().expect("a commit was tried");
                    return Ok(InputReply::Committed { revision, appended: self.written.appended.take().filter(|_| affected_unit_keys.len() == 1),
                        affected_unit_keys, emotions: std::mem::take(&mut self.emotions), regex_timeout_notice: self.untold.tell(),
                        lua: InputLua::default() });
                }
                Resolution::NotCommitted if left == 0 => return Ok(stale("revision")),
                Resolution::NotCommitted => left -= 1,
                // The replay stores it once the library is free, so the page asks for this request again.
                Resolution::Unresolved(RecoveryIssue::Busy) => return Err(StoreError::CommitBusy),
                Resolution::Unresolved(_) => return Err(error("unresolved-commit")),
            }
            let tried = match self.written.attempt(store, &self.request_id, ran) {
                Ok((revision, None)) => return Ok(InputReply::Unchanged { revision, lua: InputLua::default() }),
                Ok((_, Some(attempt))) => store.script_issue_unprotected(&self.attempt.insert(attempt).0, &self.written.target, &before_reserve),
                Err(error) => Err(error),
            };
            outcome = match tried {
                Err(StoreError::RevisionConflict { .. }) => Resolution::NotCommitted,
                tried => tried?,
            };
        }
    }
}

impl InputLua {
    /// A new request id may retry a revision conflict only before ownership of a Lua invocation.
    fn finish(self, mut reply: InputReply) -> InputReply {
        if self.text.is_some() {
            match &mut reply {
                InputReply::Stale { reason, lua } => {
                    if reason == "revision" { *reason = "revision-after-lua".into(); }
                    *lua = self;
                }
                InputReply::Committed { lua, .. } | InputReply::Unchanged { lua, .. } | InputReply::Failed { lua, .. } => *lua = self,
                _ => {}
            }
        } else if let InputReply::Committed { lua, .. } | InputReply::Unchanged { lua, .. } | InputReply::Failed { lua, .. } = &mut reply {
            if !self.redraw.is_empty() { *lua = self; }
        }
        reply
    }
}

/// One request through admission, the run and the commit, with the stage's clock, `Math.random()` and message IDs.
fn run_request<R: Rng + Send + 'static>(store: &mut PersistentStore, request: &InputRequest, rng: R, clock: Arc<dyn Clock + Send + Sync>,
    new_id: &mut dyn FnMut() -> String, budget: &Budget, running: &mut Running, lua: &mut InputLua) -> StoreResult<InputReply> {
    // Without every plugin the text could miss a handler. The WebView waits for them before the call.
    if request.initial() && !request.host.plugins.settled { return Ok(failed("plugins-starting")); }
    // Handlers may return empty text. Only the original composer determines the path.
    let valid = match request.phase {
        InputPhase::Whole => request.text.is_empty() || request.host.plugins.edit_input == 0,
        InputPhase::Append => !request.text.is_empty() && request.host.plugins.edit_input == 0,
        InputPhase::Tail => request.text.is_empty() && request.history_window.is_some(),
        InputPhase::Trigger => !request.text.is_empty() && request.host.plugins.edit_input > 0,
        InputPhase::Handlers => request.host.plugins.edit_input > 0,
        InputPhase::Chained | InputPhase::Stopped => true,
    };
    if !valid { return Ok(failed("invalid.phase")); }
    let target = Target { character_id: request.character_id.clone(), conversation_id: request.conversation_id.clone(),
        library_identity: request.library_identity.clone(), binding_authority: request.binding_authority };
    let view = match store.script_read_view(&target) { Ok(view) => view, Err(error) => return reply_for(error) };
    let (revision, existence, messages) = (view.revision, view.existence.clone(), view.messages.clone());
    view.close()?;
    if revision != request.expected_revision { return Ok(stale("revision")); }
    if request.phase == InputPhase::Handlers { return Ok(InputReply::Chained { text: request.text.clone() }); }
    let (prepared, total) = if request.phase == InputPhase::Append {
        let row = json!({ "role": "user", "data": request.text, "time": clock.now_ms() as i64, "name": null, "chatId": new_id() });
        (Prepared { edits: BTreeMap::new(), row: Some(row), emotions: Vec::new(), untold: Untold::default(), trigger: Triggered::default() }, messages.count)
    } else {
        let lease = store.acquire_revision(request.expected_revision)?.lease;
        let read = read_records(store, request, &lease, HISTORY_BYTES, budget);
        let released = store.release_revision(&lease);
        let mut records = match read {
            Ok(records) => { released?; records }
            Err(ReadError::Reply(reply)) => { released?; return Ok(reply); }
            Err(ReadError::Store(error)) => { released?; return reply_for(error); }
        };
        let listeners = if request.runs_trigger() {
            match admit_input(&records, budget) {
                Ok(Some(listeners)) => {
                    // Even a failed store operation or a worker unwind must not let a lost reply run Lua twice.
                    running.state = Some(State::Done(failed("input-interrupted")));
                    lua.text = Some(request.text.clone());
                    Some(listeners)
                }
                Ok(None) => None,
                Err(StageError::Unsupported(name)) => return Ok(InputReply::Interactive { name }),
                Err(error) => return Ok(failed(failure_name(&error))),
            }
        } else { None };
        let prepared = match prepare(&mut records, request, rng, clock, new_id, listeners.as_deref(), lua, budget) {
            Ok(prepared) => prepared,
            Err(error) => return Ok(failed(failure_name(&error))),
        };
        (prepared, records.total as i64)
    };
    if request.phase == InputPhase::Stopped { return Ok(InputReply::Cancelled { emotions: prepared.emotions }); }
    let Triggered { rows, variables, note, records, .. } = prepared.trigger;
    // The trigger's edit of the rows, then the user row after the rows it leaves.
    let only_append = prepared.edits.is_empty() && rows.is_empty();
    let mut edits = prepared.edits;
    edits.extend(rows.edits);
    let mut splices = rows.splices;
    let count = splices.iter().try_fold(total, |count, splice| {
        count.checked_sub(splice.delete_count)?.checked_add(i64::try_from(splice.messages.len()).ok()?)
    }).ok_or_else(|| error("invalid-splice"))?;
    // Bound the extra text in the replay registry. Larger rows are read back through the usual viewport.
    let appended = prepared.row.as_ref().filter(|row| only_append && row["data"].as_str().is_some_and(|text| text.len() <= 16 * 1024))
        .map(|row| AppendedInput { index: count, message: row.clone() });
    splices.extend(prepared.row.map(|row| Splice { start: count, delete_count: 0, messages: vec![row] }));
    commit(store, running, Box::new(Pending { request_id: request.request_id.clone(),
        written: Written { target, revision, existence, messages, edits, splices, variables, note, records, appended },
        attempt: None, emotions: prepared.emotions, untold: prepared.untold, lua: std::mem::take(lua) }), budget)
}

/// Keeps the stage for a replay until it is known to be stored or refused.
fn commit(store: &mut PersistentStore, running: &mut Running, pending: Box<Pending>, budget: &Budget) -> StoreResult<InputReply> {
    running.state = Some(State::Unresolved(pending));
    let Some(State::Unresolved(pending)) = &mut running.state else { unreachable!() };
    let reply = pending.store(store, || budget.check().map_err(|_| error("cancelled"))).or_else(reply_for)?;
    Ok(std::mem::take(&mut pending.lua).finish(reply))
}

/// What a request id is remembered with: the call that owns it, and the parts of the request a replay must repeat.
type Fingerprint = (String, String, i64, [u8; 32], InputPhase);
struct Entry { request: Fingerprint, state: State }
enum State { Running, Done(InputReply), Unresolved(Box<Pending>) }

#[derive(Default)]
struct Registry { entries: HashMap<String, Entry>, order: VecDeque<String> }

fn registry() -> &'static (Mutex<Registry>, Condvar) {
    static REGISTRY: OnceLock<(Mutex<Registry>, Condvar)> = OnceLock::new();
    REGISTRY.get_or_init(Default::default)
}

enum Begin { Fresh, Replay(InputReply), Resolve(Box<Pending>) }

fn fingerprint(request: &InputRequest) -> Fingerprint {
    use sha2::{Digest, Sha256};
    (request.character_id.clone(), request.conversation_id.clone(), request.expected_revision, Sha256::digest(request.text.as_bytes()).into(), request.phase)
}

fn begin(request: &InputRequest) -> StoreResult<Begin> {
    let (lock, changed) = registry();
    let mut registry = lock.lock().unwrap_or_else(PoisonError::into_inner);
    loop {
        let Some(entry) = registry.entries.get_mut(&request.request_id) else { break };
        // A handler offer is consumed once, including after the port is closed or reset.
        if request.phase == InputPhase::Handlers || entry.request != fingerprint(request) {
            return Err(error("request-id-integrity"));
        }
        match std::mem::replace(&mut entry.state, State::Running) {
            State::Running => { registry = changed.wait(registry).unwrap_or_else(PoisonError::into_inner); }
            State::Done(reply) => {
                entry.state = State::Done(reply.clone());
                return Ok(Begin::Replay(reply));
            }
            // This call resolves the commit; another replay waits for it.
            State::Unresolved(outcome) => return Ok(Begin::Resolve(outcome)),
        }
    }
    registry.entries.insert(request.request_id.clone(), Entry { request: fingerprint(request), state: State::Running });
    registry.order.push_back(request.request_id.clone());
    Ok(Begin::Fresh)
}

/// Settles the running entry of a request: a known reply or an unresolved commit stays for replays, anything else
/// lets the next call run the request again, which nothing has committed for.
struct Running<'a> { id: &'a str, state: Option<State> }

impl Drop for Running<'_> {
    fn drop(&mut self) {
        let (lock, changed) = registry();
        let mut registry = lock.lock().unwrap_or_else(PoisonError::into_inner);
        match self.state.take() {
            Some(state) => if let Some(entry) = registry.entries.get_mut(self.id) { entry.state = state; },
            None => { registry.entries.remove(self.id); }
        }
        while registry.order.len() > REMEMBERED {
            let Some(oldest) = registry.order.front().cloned() else { break };
            if registry.entries.get(&oldest).is_some_and(|entry| matches!(entry.state, State::Running)) { break; }
            registry.order.pop_front();
            registry.entries.remove(&oldest);
        }
        let Registry { entries, order } = &mut *registry;
        order.retain(|id| entries.contains_key(id));
        changed.notify_all();
    }
}

/// `native_script_input` over an admitted store: the reply of the request id's first call, or a new run.
pub(crate) fn input_in<R: Rng + Send + 'static>(store: &mut PersistentStore, request: &InputRequest, rng: R, clock: Arc<dyn Clock + Send + Sync>,
    new_id: &mut dyn FnMut() -> String, cancel: Arc<AtomicBool>) -> StoreResult<InputReply> {
    if request.resolve_only && (request.library_identity != store.library_identity()? || request.binding_authority != store.lww_binding_authority()?) {
        return Ok(stale("stale-authority"));
    }
    let budget = budget(cancel);
    let begun = begin(request)?;
    let mut running = Running { id: &request.request_id, state: None };
    let reply = match begun {
        Begin::Replay(reply) => reply,
        Begin::Resolve(pending) => commit(store, &mut running, pending, &budget)?,
        Begin::Fresh if request.resolve_only => {
            match store.script_input_receipt(&request.request_id, request.expected_revision)? {
                Resolution::Committed(revision) if request.phase != InputPhase::Trigger => InputReply::Recovered { revision },
                Resolution::Unresolved(RecoveryIssue::Busy) => return Err(StoreError::CommitBusy),
                Resolution::Unresolved(_) => return Err(error("unresolved-commit")),
                // We cannot reconstruct a trigger's transformed text, or rule out a Lua invocation.
                _ => failed("input-interrupted"),
            }
        }
        Begin::Fresh => {
            let mut lua = InputLua::default();
            match run_request(store, request, rng, clock, new_id, &budget, &mut running, &mut lua)? {
                // Preserve a completed or uncertain commit even if maintenance started while it was being issued.
                reply if !matches!(reply, InputReply::Committed { .. }) && budget.check().is_err() =>
                    InputReply::Cancelled { emotions: Vec::new() },
                reply => lua.finish(reply),
            }
        }
    };
    running.state = Some(State::Done(reply.clone()));
    // Another message, edit or sync may have replaced the saved question while the user was deciding to retry.
    if request.resolve_only && request.phase != InputPhase::Trigger && matches!(reply, InputReply::Committed { .. } | InputReply::Recovered { .. })
        && !store.script_input_current(&request.character_id, &request.conversation_id, &request.request_id)? {
        return Ok(stale("stale-messages"));
    }
    Ok(reply)
}

#[tauri::command(async)]
pub(crate) async fn native_script_input(app: AppHandle, request: InputRequest, takeover: Option<TakeoverRequest>)
    -> StoreResult<WithTakeover<InputReply>> {
    if request.phase == InputPhase::Handlers {
        if request.resolve_only { return Ok(WithTakeover::none(failed("invalid.phase"))); }
        return crate::native_log::logged("native_script_input", Box::pin(super::input_host::run(app, request)).await.map(WithTakeover::none));
    }
    let permit = app.state::<PersistentStoreState>().admit_renderer_operation()?;
    let cancel = Arc::new(AtomicBool::new(false));
    app.state::<PersistentStoreState>().cancel_on_device_maintenance(&cancel)?;
    let joined = tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<PersistentStoreState>();
        let mut store = state.open_admitted_native_job_store(&permit)?;
        let reply = store.waiting_for_admission(|store| input_in(store, &request, OsEntropy, Arc::new(System),
            &mut || uuid::Uuid::new_v4().to_string(), cancel))?;
        drop(store);
        Ok(WithTakeover::new(&state, &permit, takeover, reply, InputReply::committed))
    }).await;
    crate::native_log::logged("native_script_input", joined.unwrap_or_else(|_| Err(StoreError::Store {
        message: "native script input worker stopped".to_owned(),
    })))
}

#[cfg(test)]
#[path = "input_tests.rs"]
mod tests;
