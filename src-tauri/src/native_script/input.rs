//! `native_script_input`: the input stage of a chat-screen send. For a character whose input runs no Lua listener it
//! does what `runTrigger(char, 'input')`, `processScript(char, input, 'editinput')` and the append of `sendMain` do:
//! the `input` trigger, the `editinput` plugin handlers, CBS over the input, the `editinput` regex scripts, then the
//! user row, or the `*says nothing*` row for a blank input. The whole stage commits once unless handlers run.
//! Then `trigger` commits first so the page can adopt its writes, `handlers` calls the WebView with writes
//! unpaused, and `chained` runs the rest over their text and the updated store. Each commit is fenced by the
//! revision the WebView saved, and replaying its request id returns its first reply.

use crate::native_generation::cbs::{OLLAMA_CLOUD, OLLAMA_HOSTED};
use crate::native_generation::inputs::{HistoryWindowRequest, PreparationError, PreparationSnapshot, SendMode};
use crate::native_generation::operation::{StoredHistory, StoredWindow};
use crate::native_generation::preparation_effects::preparation_variables;
use crate::native_generation::prepare::PREPARATION_LIMITS;
use crate::native_generation::service::{history_window_row, history_window_selector};
use crate::persistent_store::lww::UnitMutation;
use crate::persistent_store::script_access::{FrozenAttempt, Resolution, ScriptVariable, Splice, Target};
use crate::persistent_store::{ConversationWindowQuery, PersistentStore, PersistentStoreState, StoreError, StoreResult};
use risunest_cbs_experimental::cbs::processor::{text_units, Character as Card, Chat, Database, LocalTime, Processor, Snapshot, Source,
    TimeZone};
use risunest_cbs_experimental::cbs::{units, Units};
use risunest_ir::clock::{Clock, System};
use risunest_ir::rng::{OsEntropy, Rng};
use risunest_ir::stage::{CbsConditions, HostReply, HostRequest, ScriptMode, ScriptRequest, ScriptRunner, StageError, Step, TokenCounter, TokenInput,
    TriggerCbsVariables, TriggerMode, TriggerRequest, TriggerRunner};
use risunest_ir::{json::parse_json, Budget, Text, Value as Ir};
use risunest_prompt::machine::PromptInput;
use risunest_records::history_window::{token_budget, Selector, PAGE_SIZE};
use risunest_records::modules::SelectedModules;
use risunest_records::root::{copy, is_text, Root};
use risunest_records::{character::Character, conversation::Conversation, persona, preset::Preset, settings::Settings};
use risunest_regex::{cache::ResultLimits, engine::JsPatternEngine, runner::{Runner, ScriptRunnerConfig}, script::CustomScript};
use risunest_triggers::input::MessageIds;
use risunest_triggers::runner::{admit, reaches_tokenize, Dependencies, TriggerRun};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{atomic::AtomicBool, Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Manager};

/// Every name a request declines with besides those of the `input` trigger's admission, which keep the runner's names
/// (`trigger-effect-<type>` and the like) and add [`TOKENIZE`]. Each is decided before any effect, and the TypeScript
/// input stage then runs.
pub(crate) const DECLINES: [&str; 8] = [
    // Input that starts with `/` runs `processMultiCommand` first.
    "command",
    // A plugin is still starting, so its hooks are unknown (plugins D2).
    "plugins-starting",
    // A `triggerlua`-first trigger, whose `onInput` and `editInput` listeners TypeScript runs for every input (unit I3).
    "lua",
    // A card other than a `character`, such as a group.
    "character-type",
    // The effective preset the WebView shows is not stored.
    "preset",
    // The complete history is over the native read caps.
    "history-limit",
    // The history window cannot be selected natively: its memory settings or its tokenizer.
    "history-window",
    // The stored records cannot be read as the stage reads them.
    "records",
];

/// The registrations whose host state the stage does not capture, as the Send route declines them.
const DECLINED_CBS: [&str; 20] = ["trigger_id", "screenwidth", "screenheight", "lorebook", "userhistory", "charhistory", "messagetime",
    "messagedate", "messageunixtimearray", "messageidleduration", "idleduration", "axmodel", "previouschatlog", "emotionlist",
    "assetlist", "chardisplayasset", "history", "moduleenabled", "moduleassetlist", "declare"];

/// The complete-history caps of the Send route's read, above which a conversation stays with TypeScript.
const MAX_HISTORY_ROWS: usize = 4096;
const MAX_HISTORY_BYTES: usize = 8 * 1024 * 1024;
/// The replies a replay can still find.
const REMEMBERED: usize = 64;
const MAX_TRANSITIONS: usize = 1024;
const SAYS_NOTHING: &str = "*says nothing*";

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Zone { pub transitions: Vec<(i64, i64)>, pub end: i64 }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct InputPlugins {
    /// All plugins have finished starting.
    pub settled: bool,
    /// `pluginV2.editinput.size`.
    pub edit_input: u32,
}

/// The WebView state the stage reads.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct InputHost {
    pub time_zone: Zone,
    /// A recovery start keeps regex off, so only the character's scripts run.
    pub regex_excluded: bool,
    pub plugins: InputPlugins,
}

/// The part of the stage a call runs. An input the `editinput` plugin handlers see takes `trigger`, `handlers`, then `chained`
/// over their text, or `stopped` when the send stopped or left the conversation while they ran.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum InputPhase {
    /// The whole stage, for an input no plugin handler sees.
    #[default]
    Whole,
    /// Admission and the input trigger, before the WebView's handlers see the conversation.
    Trigger,
    /// Validate the target, then call the handlers through the WebView. Nothing is written.
    Handlers,
    /// The stage after the handlers, over their text: an empty text is not a blank input.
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
}

impl InputRequest {
    /// A blank composer. The empty text the plugin handlers return is not one.
    fn blank(&self) -> bool { self.phase == InputPhase::Whole && self.text.is_empty() }

    fn initial(&self) -> bool { matches!(self.phase, InputPhase::Whole | InputPhase::Trigger) }

    fn runs_trigger(&self) -> bool { self.initial() && !self.blank() }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub(crate) enum InputReply {
    /// The stage committed `revision`, changing these units. `emotions` are the `[name, image]` pairs of the `@@emo`
    /// rules that matched, in order, for the WebView to record.
    Committed { revision: i64, affected_unit_keys: Vec<String>, emotions: Vec<(String, String)> },
    /// A blank input that appends nothing or a trigger that leaves no writes.
    Unchanged { revision: i64 },
    /// Decided before any effect: the TypeScript input stage runs instead.
    Declined { name: Cow<'static, str> },
    /// The target moved past the request's revision, or a native generation owns it.
    Stale { reason: String },
    /// Found while running: nothing was written. `message` is the text TypeScript shows in place of the name.
    Failed { name: String, #[serde(skip_serializing_if = "Option::is_none")] message: Option<String> },
    /// The `handlers` call's result: the text the handlers returned.
    Chained { text: String },
    /// The send stopped: this call wrote nothing. `emotions` are as in `Committed`.
    Cancelled { emotions: Vec<(String, String)> },
}

fn declined(name: &'static str) -> InputReply { InputReply::Declined { name: Cow::Borrowed(name) } }
fn stale(reason: &str) -> InputReply { InputReply::Stale { reason: reason.to_owned() } }
pub(crate) fn failed(name: impl Into<String>) -> InputReply { InputReply::Failed { name: name.into(), message: None } }

/// What the stage commits.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Prepared {
    /// The rows a history window gives an ID, by absolute index.
    pub edits: BTreeMap<i64, Value>,
    /// The appended row.
    pub row: Option<Value>,
    pub emotions: Vec<(String, String)>,
    pub trigger: Triggered,
}

/// What the `input` trigger leaves for the commit: its edit of the rows, its chat variables in the order of their first
/// write with the last value of each, and its author note.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Triggered {
    pub splice: Option<Splice>,
    pub variables: Vec<(String, ScriptVariable)>,
    pub note: Option<Value>,
}

/// The records the stage reads, with the history rows the CBS sees.
pub(crate) struct Records {
    pub input: PromptInput,
    /// The stored conversation length.
    pub total: usize,
    /// The rows of `input.conversation.message`, as stored.
    pub rows: Vec<Value>,
    /// The stored conversation without its rows.
    pub metadata: Value,
}

/// The name an `input` trigger that can reach `v2Tokenize` declines with: the count needs the model's tokenizer, which
/// the stage does not load.
const TOKENIZE: &str = "trigger-effect-v2Tokenize";

// The local time offsets a capture holds, or None when the capture is not usable.
fn time_zone(zone: &Zone) -> Option<TimeZone> {
    let Zone { transitions, end } = zone;
    let time = |t: i64| t.unsigned_abs() <= 8_640_000_000_000_000;
    let valid = transitions.len() <= MAX_TRANSITIONS && time(*end)
        && transitions.iter().all(|&(start, offset)| time(start) && offset.unsigned_abs() < 86_400_000)
        && transitions.windows(2).all(|pair| pair[0].0 < pair[1].0) && transitions.last().is_some_and(|last| last.0 < *end);
    valid.then(|| TimeZone { transitions: transitions.iter().map(|&(start, offset)| (start as f64, offset as f64)).collect(),
        end: *end as f64 })
}

fn optional(value: Option<&Ir>, budget: &Budget) -> Result<Option<Units>, StageError> {
    Ok(value.unwrap_or(&Ir::Undefined).stored_text(budget)?.as_ref().map(text_units))
}

fn strings(value: Option<&Ir>, budget: &Budget) -> Result<HashMap<Units, Units>, StageError> {
    let mut strings = HashMap::new();
    for (key, value) in value.unwrap_or(&Ir::Undefined).stored_fields() {
        budget.work(key.len_units().saturating_add(1))?;
        if let Some(value) = optional(Some(value), budget)? { strings.insert(text_units(key), value); }
    }
    Ok(strings)
}

fn values(value: Option<&Ir>, budget: &Budget) -> Result<Option<Vec<Ir>>, StageError> {
    match value {
        None | Some(Ir::Null | Ir::Undefined) => Ok(None),
        Some(entries) => entries.stored_list().iter().map(|entry| copy(entry, budget)).collect::<Result<_, _>>().map(Some),
    }
}

/// The records and host state `risuChatParser` reads during the stage, as the Send route captures them.
fn snapshot(input: &PromptInput, host: &InputHost, budget: &Budget) -> Result<Snapshot, StageError> {
    let root = Root::new(&input.root)?;
    let preset = input.preset.as_ref().map(Preset::new).transpose()?;
    let settings = Settings::derive(root, preset, budget)?;
    let character = Character::new(&input.character)?;
    let conversation = Conversation::new(&input.conversation)?;
    let author_note_binding = risunest_records::author_note::Binding::from_records(&input.root, &input.conversation, budget)?;
    let note = risunest_records::author_note::resolve(author_note_binding.as_ref(), conversation.get("note", budget)?, budget)?
        .map(|note| copy(note, budget)).transpose()?;
    let field = |name: &str| character.get(name, budget);
    let setting = |name: &str| settings.get(name, budget);
    let field_text = |name: &str| optional(field(name)?, budget);
    let setting_text = |name: &str| optional(setting(name)?, budget);
    let (user, persona_prompt) = match persona::bound(root, conversation, budget)? {
        Some(bound) => (
            optional(bound.get("name", budget)?, budget)?.unwrap_or_default(),
            optional(bound.get("personaPrompt", budget)?, budget)?.unwrap_or_default(),
        ),
        None => (setting_text("username")?.unwrap_or_else(|| units("User")), setting_text("personaPrompt")?.unwrap_or_default()),
    };
    let mut author_notes = Vec::new();
    for card in setting("promptTemplate")?.unwrap_or(&Ir::Undefined).stored_list() {
        if !is_text(card.get(b"type", budget)?, "authornote") { continue; }
        if let Some(note) = optional(card.get(b"defaultText", budget)?, budget)?.filter(|note| !note.is_empty()) {
            author_notes.push(note);
            break;
        }
    }
    let max_context = settings.number("maxContext", budget)?.filter(|value| value.is_finite()).unwrap_or(4000.0);
    let mut variables = HashMap::new();
    for (key, value) in conversation.get("scriptstate", budget)?.unwrap_or(&Ir::Undefined).stored_fields() {
        budget.work(key.len_units().saturating_add(1))?;
        let mut key = key.units();
        if key.next() != Some(0x24) { continue; }
        if let Some(value) = optional(Some(value), budget)? { variables.insert(key.collect(), value); }
    }
    let first_message_index = match conversation.greeting_index(budget)? {
        Some(index) => index,
        None => character.fields().number("firstMsgIndex", budget)?.unwrap_or(-1.0),
    };
    let messages = conversation.get("message", budget)?.unwrap_or(&Ir::Undefined).stored_list()
        .iter().map(|row| copy(row, budget)).collect::<Result<_, _>>()?;
    let alternate_greetings = character.alternate_greetings(budget)?.iter()
        .map(|greeting| optional(Some(greeting), budget).map(Option::unwrap_or_default)).collect::<Result<_, _>>()?;
    let card = Card {
        id: field_text("chaId")?.unwrap_or_default(),
        name: field_text("name")?.unwrap_or_default(),
        nickname: field_text("nickname")?.unwrap_or_default(),
        personality: Some(field_text("personality")?.unwrap_or_default()),
        description: Some(field_text("desc")?.unwrap_or_default()),
        scenario: Some(field_text("scenario")?.unwrap_or_default()),
        example_message: Some(field_text("exampleMessage")?.unwrap_or_default()),
        first_message: field_text("firstMessage")?,
        alternate_greetings,
        default_variables: field_text("defaultVariables")?.unwrap_or_default(),
        global_lore: Vec::new(),
        emotion_images: values(field("emotionImages")?, budget)?,
        additional_assets: values(field("additionalAssets")?, budget)?,
        prebuilt_asset_command: character.truthy("prebuiltAssetCommand", budget)?,
        prebuilt_asset_exclude: values(field("prebuiltAssetExclude")?, budget)?,
        chat: Chat {
            id: optional(conversation.get("id", budget)?, budget)?,
            first_message_index,
            note,
            author_note_binding,
            variables,
            unreadable_variables: Default::default(),
            local_variables: strings(conversation.get("GLGlobalVariables", budget)?, budget)?,
            messages,
            local_lore: Vec::new(),
            window_start: input.history_start,
        },
    };
    let model_value = setting("aiModel")?;
    let model = optional(model_value, budget)?;
    // The model records the stage can build without the Send route's provider profile.
    let model_info = match model_value {
        Some(Ir::Text(id)) if id.equals_ascii(b"ollama-hosted") && !settings.truthy("enableCustomFlags", budget)? =>
            Some(parse_json(OLLAMA_HOSTED, budget)?),
        Some(Ir::Text(id)) if id.equals_ascii(b"ollama-cloud") && !settings.truthy("enableCustomFlags", budget)? =>
            Some(parse_json(OLLAMA_CLOUD, budget)?),
        _ => None,
    };
    let model_captured = model_info.is_some();
    let database = Database {
        character: Some(card),
        persona_prompt,
        main_prompt: setting_text("mainPrompt")?,
        jailbreak: setting_text("jailbreak")?,
        global_note: setting_text("globalNote")?,
        author_notes,
        template_default_variables: setting_text("templateDefaultVariables")?.unwrap_or_default(),
        global_variables: strings(setting("globalChatVariables")?, budget)?,
        model,
        sub_model: setting_text("subModel")?,
        jailbreak_toggle: settings.truthy("jailbreakToggle", budget)?,
        max_context,
        model_info,
        model_metadata_only: true,
        local_time: time_zone(&host.time_zone).map(|zone| LocalTime { zone, ..LocalTime::default() }),
        ..Database::default()
    };
    let declined = DECLINED_CBS.iter().copied().chain((!model_captured).then_some("metadata")).collect();
    Ok(Snapshot { user, source: Source::Database(Box::new(database)), declined, ..Snapshot::default() })
}

/// The modules `getModules()` selects for the conversation.
fn modules(input: &PromptInput, budget: &Budget) -> Result<SelectedModules, StageError> {
    crate::script_records::selected_modules(input, budget)
}

/// `runTrigger(char, 'input', { chat })`, as `sendMain` runs it for a nonblank input.
fn input_trigger() -> TriggerRequest {
    TriggerRequest { mode: TriggerMode::Input, display: None, manual_name: None, display_mode: false, temp_vars: None,
        trigger_id: None, cbs_variables: TriggerCbsVariables::TriggerScope }
}

/// Lua listeners can still run during `editinput`. Other trigger effects matter only on the initial call,
/// before the handlers. Nothing reads `stopSending` or `sendAIprompt` after the input stage.
fn trigger_decline(input: &PromptInput, modules: &SelectedModules, runs: bool, budget: &Budget)
    -> Result<Option<Cow<'static, str>>, StageError> {
    let mut triggers = Vec::new();
    if let Some(list) = input.character.get(b"triggerscript", budget)? { triggers.extend(list.stored_list().iter()); }
    for module in modules.records() {
        if let Some(list) = module.get(b"trigger", budget)? { triggers.extend(list.stored_list().iter()); }
    }
    let first_effect = |trigger: &Ir| -> Result<Option<Ir>, StageError> {
        let Some(effects) = trigger.get(b"effect", budget)?.and_then(Ir::array) else { return Ok(None) };
        match effects.first() {
            Some(effect) => Ok(effect.get(b"type", budget)?.map(|kind| copy(kind, budget)).transpose()?),
            None => Ok(None),
        }
    };
    for trigger in triggers {
        budget.work(1)?;
        let first = first_effect(trigger)?;
        if is_text(first.as_ref(), "triggerlua") { return Ok(Some(Cow::Borrowed("lua"))); }
    }
    if !runs { return Ok(None); }
    let triggers = crate::native_generation::trigger_input(input, modules, budget)?;
    match admit(&triggers, &input_trigger(), Dependencies::default(), budget) {
        Ok(()) => {}
        Err(StageError::Unsupported(name)) => return Ok(Some(name)),
        Err(error) => return Err(error),
    }
    Ok(reaches_tokenize(&triggers, &input_trigger(), budget)?.then_some(Cow::Borrowed(TOKENIZE)))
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

/// Let device maintenance drain the renderer permit even during a long `v2Wait`.
fn wait(milliseconds: u32, budget: &Budget, sleep: impl Fn(Duration)) -> Result<(), StageError> {
    let until = Instant::now() + Duration::from_millis(u64::from(milliseconds));
    loop {
        budget.check()?;
        let remaining = until.saturating_duration_since(Instant::now());
        if remaining.is_zero() { return Ok(()); }
        sleep(remaining.min(Duration::from_millis(50)));
    }
}

/// The `input` trigger over the rows the stage read, its CBS reading the records the script step reads. Its writes
/// are applied to `records`, where the script step reads them, and returned for the commit.
fn run_trigger<R: Rng + Send>(records: &mut Records, host: &InputHost, rng: SharedRng<R>, clock: Arc<dyn Clock + Send + Sync>,
    new_id: &mut dyn FnMut() -> String, budget: &Budget) -> Result<Triggered, StageError> {
    let modules = modules(&records.input, budget)?;
    let input = crate::native_generation::trigger_input(&records.input, &modules, budget)?;
    let mut snapshot = snapshot(&records.input, host, budget)?;
    // `runTrigger` sets the trigger ID store to null for the run, which `{{trigger_id}}` reads.
    snapshot.declined.retain(|name| *name != "trigger_id");
    let text = Processor::with_clock(snapshot, rng.clone(), clock);
    let mut run = TriggerRun::new(input, text, SkippedCounts, JsPatternEngine::default(), rng, Ids(new_id));
    let mut step = run.run(input_trigger(), budget)?;
    let effects = loop {
        match step {
            Step::Done(output) => break output.effects,
            Step::NeedsHost(HostRequest::Wait { milliseconds }) => {
                wait(milliseconds, budget, std::thread::sleep)?;
                step = run.resume(HostReply::Value(Ir::Undefined), budget)?;
            }
            // Admission declined every other effect that asks the host.
            Step::NeedsHost(_) => return Err(StageError::Unsupported(Cow::Borrowed("trigger-host"))),
        }
    };
    if effects.is_empty() { return Ok(Triggered::default()); }
    let window = records.input.history_start
        .map(|start| StoredWindow { start, ended_at_all_before: records.input.history_ended_at_all_before });
    let snapshot = PreparationSnapshot {
        history: StoredHistory { revision: 0, character: Value::Null, conversation: records.metadata.clone(), messages: records.rows.clone(), window },
        hypa_v3_window: None, root: Value::Null, preset: Value::Null, mode: SendMode::Ordinary, streaming: None,
        defer_streaming_display: None, selected_preset_id: None, host: None, record_units: Some(Vec::new()),
    };
    let (plan, converted) = preparation_variables(&snapshot, &effects);
    converted.map_err(effect_error)?;
    // A trigger writes no summary field.
    if plan.last_memory.is_some() || plan.supa_memory_data.is_some() || plan.hypa_v2_data.is_some() || plan.hypa_v3_data.is_some() {
        return Err(StageError::Invalid(Cow::Borrowed("effect")));
    }
    let mut triggered = Triggered::default();
    if let Some(messages) = plan.messages {
        let invalid = || StageError::Invalid(Cow::Borrowed("effect.message"));
        let start = messages.start.checked_sub(records.input.history_start.unwrap_or(0))
            .filter(|start| start.saturating_add(messages.delete_count) <= records.rows.len()).ok_or_else(invalid)?;
        drop(records.rows.splice(start..start + messages.delete_count, messages.rows.iter().cloned()));
        set_rows(&mut records.input, &records.rows, budget)?;
        triggered.splice = Some(Splice { start: i64::try_from(messages.start).map_err(|_| invalid())?,
            delete_count: i64::try_from(messages.delete_count).map_err(|_| invalid())?, messages: messages.rows });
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
        let mut state = records.metadata.get("scriptstate").and_then(Value::as_object).cloned().unwrap_or_default();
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
        triggered.note = Some(note.value);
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

/// `processScript(char, text, 'editinput')` for a character without input triggers, Lua listeners or plugin hooks:
/// the processed text and the `@@emo` matches. A run that meets something it cannot reproduce fails with its name.
pub(crate) fn process<R: Rng + Send>(input: &PromptInput, host: &InputHost, text: &str, rng: R,
    clock: Arc<dyn Clock + Send + Sync>, budget: &Budget) -> Result<(String, Vec<(String, String)>), StageError> {
    let modules = modules(input, budget)?;
    let mut config = ScriptRunnerConfig::new(scripts(input, &modules, host.regex_excluded, budget)?);
    config.emotions = emotion_images(&input.character, budget)?;
    // TypeScript keeps its script result cache across calls; the stage gives the result of a cold miss.
    config.result_cache = true;
    let processor = Processor::with_clock(snapshot(input, host, budget)?, rng, clock);
    let mut runner = Runner::new(config, processor, ResultLimits::NORMAL);
    let request = ScriptRequest { mode: ScriptMode::EditInput, input: Text::from_str(text, budget)?, chat_index: -1,
        conditions: CbsConditions::default() };
    let output = match runner.run(request, budget)? {
        Step::Done(output) => output,
        // No Lua listener or plugin hook is configured, and `@@repeat_back` reads nothing at index -1.
        Step::NeedsHost(_) => return Err(StageError::Unsupported(Cow::Borrowed("regex.host"))),
    };
    // The CBS of the stage runs without `runVar`, so nothing writes a variable.
    if !output.effects.is_empty() { return Err(StageError::Unsupported(Cow::Borrowed("regex.effect"))); }
    let emotions = runner.report().emotions.iter()
        .filter_map(|event| event.image.as_ref().map(|image| (lossy(&event.name), lossy(image)))).collect();
    Ok((lossy(&output.text), emotions))
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(Value::Number(value)) => value.as_f64().is_some_and(|value| value != 0.0 && !value.is_nan()),
        Some(Value::String(value)) => !value.is_empty(),
        Some(_) => true,
    }
}

/// Assign IDs to window rows, then run only the steps of this phase.
fn prepare<R: Rng + Send>(records: &mut Records, request: &InputRequest, rng: R,
    clock: Arc<dyn Clock + Send + Sync>, new_id: &mut dyn FnMut() -> String, budget: &Budget) -> Result<Prepared, StageError> {
    let mut edits = BTreeMap::new();
    // Opening the window assigns ids once. A shorter trigger edit may reveal earlier rows on the fresh read.
    if let Some(start) = records.input.history_start.filter(|_| request.initial()) {
        for (offset, row) in records.rows.iter_mut().enumerate() {
            if truthy(row.get("chatId")) { continue; }
            let Some(fields) = row.as_object_mut() else { continue };
            fields.insert("chatId".into(), Value::String(new_id()));
            edits.insert((start + offset) as i64, row.clone());
        }
        if !edits.is_empty() { set_rows(&mut records.input, &records.rows, budget)?; }
    }
    if request.blank() {
        let say_nothing = match records.input.root.get(b"useSayNothing", budget)? {
            None | Some(Ir::Null | Ir::Undefined) => true,
            Some(value) => value.truthy(),
        };
        let after_user = records.rows.last().and_then(|row| row.get("role")).is_some_and(|role| role == "user");
        let row = (say_nothing && !after_user).then(|| json!({ "role": "user", "data": SAYS_NOTHING, "name": null, "chatId": new_id() }));
        return Ok(Prepared { edits, row, emotions: Vec::new(), trigger: Triggered::default() });
    }
    let rng = SharedRng(Arc::new(Mutex::new(rng)));
    let trigger = if request.runs_trigger() {
        run_trigger(records, &request.host, rng.clone(), Arc::clone(&clock), new_id, budget)?
    } else { Triggered::default() };
    if request.phase == InputPhase::Trigger {
        return Ok(Prepared { edits, row: None, emotions: Vec::new(), trigger });
    }
    let (data, emotions) = process(&records.input, &request.host, &request.text, rng, Arc::clone(&clock), budget)?;
    let time = clock.now_ms();
    let row = json!({ "role": "user", "data": data, "time": time as i64, "name": null, "chatId": new_id() });
    Ok(Prepared { edits, row: Some(row), emotions, trigger })
}

fn ir(value: &Value, budget: &Budget) -> Result<Ir, StageError> {
    Ok(parse_json(&serde_json::to_string(value).map_err(|_| StageError::Invalid(Cow::Borrowed("records")))?, budget)?)
}

fn set_rows(input: &mut PromptInput, rows: &[Value], budget: &Budget) -> Result<(), StageError> {
    input.conversation.define(Text::from_str("message", budget)?, ir(&Value::Array(rows.to_vec()), budget)?, budget)?;
    Ok(())
}

/// The records as the stage reads them, from a conversation `history` the store read.
pub(crate) fn records(root: &Value, preset: &Value, character: &Value, conversation: &Value, rows: Vec<Value>, total: usize,
    window: Option<(usize, bool)>, budget: &Budget) -> Result<Records, StageError> {
    let metadata = conversation.clone();
    let mut conversation = ir(conversation, budget)?;
    conversation.define(Text::from_str("message", budget)?, ir(&Value::Array(rows.clone()), budget)?, budget)?;
    let input = PromptInput { root: ir(root, budget)?, preset: Some(ir(preset, budget)?), character: ir(character, budget)?,
        conversation, history_start: window.map(|(start, _)| start), history_ended_at_all_before: window.is_some_and(|(_, ended)| ended),
        continue_instruction: false };
    Ok(Records { input, total, rows, metadata })
}

fn budget(cancel: Arc<AtomicBool>) -> Budget {
    Budget::new(PREPARATION_LIMITS, cancel).expect("the preparation limits are valid")
}

// A decline found while reading, or a store error.
enum ReadError { Reply(InputReply), Store(StoreError) }
impl From<StoreError> for ReadError { fn from(error: StoreError) -> Self { Self::Store(error) } }

fn page(store: &PersistentStore, request: &InputRequest, lease: &str, start: usize, count: usize) -> Result<Vec<Value>, ReadError> {
    let page = store.read_conversation_window(&ConversationWindowQuery {
        character_id: request.character_id.clone(), conversation_id: request.conversation_id.clone(),
        start_index: Some(start as i64), limit: Some(count as i64), anchor_message_id: None, anchor_occurrence: None,
        before: None, after: None, skip_parser_work: None,
    }, Some(lease))?.ok_or_else(|| ReadError::Reply(stale("missing-conversation")))?.value;
    if page.start_index != start as i64 || page.messages.len() != count { return Err(ReadError::Reply(stale("history-gap"))); }
    Ok(page.messages)
}

fn add_bytes(bytes: &mut usize, row: &Value) -> Result<(), ReadError> {
    *bytes = bytes.saturating_add(serde_json::to_vec(row).map_err(StoreError::from)?.len());
    if *bytes > MAX_HISTORY_BYTES { return Err(ReadError::Reply(declined("history-limit"))); }
    Ok(())
}

/// The history the stage reads at the request's revision: the complete conversation, or the window `sendMain` opens
/// with the option on (`prepareGenerationHistoryWindow` with memory `none`).
fn read_records(store: &mut PersistentStore, request: &InputRequest, lease: &str, budget: &Budget) -> Result<Records, ReadError> {
    let root = store.read_root(Some(lease))?.value;
    let Some(preset) = store.read_preset(&request.effective_preset_id, Some(lease))? else { return Err(ReadError::Reply(declined("preset"))) };
    let character = store.read_character(&request.character_id, Some(lease))?
        .ok_or_else(|| ReadError::Reply(stale("missing-character")))?.value;
    let metadata = store.read_conversation_metadata(&request.character_id, &request.conversation_id, Some(lease))?
        .ok_or_else(|| ReadError::Reply(stale("missing-conversation")))?.value;
    let total = usize::try_from(metadata.total_messages).map_err(|_| ReadError::Reply(stale("history-gap")))?;
    let rows_and_window = match request.history_window {
        None => None,
        Some(window) => {
            let snapshot = PreparationSnapshot {
                history: StoredHistory { revision: request.expected_revision, character: character.clone(), conversation: metadata.conversation.clone(),
                    messages: Vec::new(), window: None },
                hypa_v3_window: None, root: root.clone(), preset: preset.value.clone(), mode: SendMode::Ordinary, streaming: None,
                defer_streaming_display: None, selected_preset_id: None, host: None, record_units: None,
            };
            if !window.multiplier.is_finite() || window.multiplier < 1.0 { return Err(ReadError::Reply(declined("history-window"))); }
            let selected = history_window_selector(&snapshot, total, window.multiplier).map_err(|_| ReadError::Reply(declined("history-window")))?;
            match selected {
                None => None,
                Some((_, counter, _)) => {
                    // `maxContext` as the Send route's window reads it from the effective preset.
                    let max_context = preset.value.get("maxContext").filter(|value| !value.is_null())
                        .map_or(4000.0, |value| value.as_f64().unwrap_or_default());
                    // Memory `none` keeps at least one row and extends to no summary.
                    let mut selector = Selector::new(total, token_budget(max_context, window.multiplier), 1.0);
                    let mut rows = Vec::new();
                    let mut bytes = 0usize;
                    while let Some(last) = selector.next() {
                        let start = (last + 1).saturating_sub(PAGE_SIZE);
                        let page = page(store, request, lease, start, last + 1 - start)?;
                        for (offset, row) in page.into_iter().enumerate().rev() {
                            if selector.next() != Some(start + offset) { return Err(ReadError::Reply(stale("history-gap"))); }
                            if rows.len() >= MAX_HISTORY_ROWS { return Err(ReadError::Reply(declined("history-limit"))); }
                            add_bytes(&mut bytes, &row)?;
                            history_window_row(&row, &mut selector, &counter).map_err(|_| ReadError::Reply(declined("history-window")))?;
                            rows.push(row);
                            if selector.next().is_none() { break; }
                        }
                        if selector.next().is_some_and(|next| next >= start) { return Err(ReadError::Reply(stale("history-gap"))); }
                    }
                    rows.reverse();
                    let selection = selector.finish();
                    Some((rows, (selection.start, selection.ended_at_all_before)))
                }
            }
        }
    };
    let (rows, window) = match rows_and_window {
        Some((rows, window)) => (rows, Some(window)),
        // A blank input runs no CBS and reads only the last row's role.
        None if request.blank() =>(if total == 0 { Vec::new() } else { page(store, request, lease, total - 1, 1)? }, None),
        None => {
            if total > MAX_HISTORY_ROWS { return Err(ReadError::Reply(declined("history-limit"))); }
            let mut rows = Vec::with_capacity(total);
            let mut bytes = 0usize;
            while rows.len() < total {
                let count = (total - rows.len()).min(128);
                for row in page(store, request, lease, rows.len(), count)? {
                    add_bytes(&mut bytes, &row)?;
                    rows.push(row);
                }
            }
            (rows, None)
        }
    };
    records(&root, &preset.value, &character, &metadata.conversation, rows, total, window, budget)
        .map_err(|_| ReadError::Reply(declined("records")))
}

/// The name a run-time failure reports: a CBS registration the stage declines keeps the Send route's name.
pub(crate) fn failure_name(error: &StageError) -> String {
    match error {
        StageError::Unsupported(name) => match name.strip_prefix("declined:") {
            Some(registration) => format!("cbs.{registration}"),
            None if matches!(&**name, "local-time" | "time-zone-range") => "cbs.local-time".into(),
            None => name.to_string(),
        },
        StageError::Invalid(name) => format!("invalid.{name}"),
        StageError::Limit(name) => format!("limit.{name}"),
        StageError::Cancelled => "cancelled".into(),
        StageError::Host(_) => "host".into(),
        _ => "stage".into(),
    }
}

fn reply_for(error: StoreError) -> Result<Outcome, StoreError> {
    let reply = match &error {
        StoreError::RevisionConflict { .. } => stale("revision"),
        StoreError::Validation { message } => match message.strip_prefix("native-script:") {
            Some("unsupported-character") => declined("character-type"),
            Some("cancelled") => InputReply::Cancelled { emotions: Vec::new() },
            Some(code @ ("stale-authority" | "stale-owner" | "stale-messages" | "missing-conversation" | "missing-character"
                | "protected-target" | "history-gap")) => stale(code),
            _ => return Err(error),
        },
        _ => return Err(error),
    };
    Ok(Outcome::Reply(reply))
}

enum Outcome {
    Reply(InputReply),
    /// The commit's outcome is not known yet: a replay resolves it.
    Unresolved { attempt: Box<FrozenAttempt>, affected_unit_keys: Vec<String>, emotions: Vec<(String, String)> },
}

/// One request through admission, the run and the commit, with the stage's clock, `Math.random()` and message IDs.
fn run_request<R: Rng + Send>(store: &mut PersistentStore, request: &InputRequest, rng: R, clock: Arc<dyn Clock + Send + Sync>,
    new_id: &mut dyn FnMut() -> String, budget: &Budget) -> Result<Outcome, StoreError> {
    if request.initial() {
        if request.text.starts_with('/') { return Ok(Outcome::Reply(declined("command"))); }
        if !request.host.plugins.settled { return Ok(Outcome::Reply(declined("plugins-starting"))); }
    }
    // Handlers may return empty text or a leading slash. Only the original composer determines the path.
    let valid = match request.phase {
        InputPhase::Whole => request.text.is_empty() || request.host.plugins.edit_input == 0,
        InputPhase::Trigger | InputPhase::Handlers => !request.text.is_empty() && request.host.plugins.edit_input > 0,
        InputPhase::Chained | InputPhase::Stopped => request.host.plugins.edit_input > 0,
    };
    if !valid { return Ok(Outcome::Reply(failed("invalid.phase"))); }
    let target = Target { character_id: request.character_id.clone(), conversation_id: request.conversation_id.clone(),
        library_identity: request.library_identity.clone(), binding_authority: request.binding_authority };
    let view = match store.script_read_view(&target) { Ok(view) => view, Err(error) => return reply_for(error) };
    let (revision, existence, fence) = (view.revision, view.existence.clone(), view.messages.clone());
    view.close()?;
    if revision != request.expected_revision { return Ok(Outcome::Reply(stale("revision"))); }
    if request.phase == InputPhase::Handlers { return Ok(Outcome::Reply(InputReply::Chained { text: request.text.clone() })); }
    let lease = store.acquire_revision(request.expected_revision)?.lease;
    let read = read_records(store, request, &lease, budget);
    let released = store.release_revision(&lease);
    let mut records = match read {
        Ok(records) => { released?; records }
        Err(ReadError::Reply(reply)) => { released?; return Ok(Outcome::Reply(reply)); }
        Err(ReadError::Store(error)) => { released?; return reply_for(error); }
    };
    let decline = modules(&records.input, budget)
        .and_then(|modules| trigger_decline(&records.input, &modules, request.runs_trigger(), budget));
    match decline {
        Ok(None) => {}
        Ok(Some(name)) => return Ok(Outcome::Reply(InputReply::Declined { name })),
        Err(_) => return Ok(Outcome::Reply(declined("records"))),
    }
    let prepared = match prepare(&mut records, request, rng, clock, new_id, budget) {
        Ok(prepared) => prepared,
        Err(error) => return Ok(Outcome::Reply(failed(failure_name(&error)))),
    };
    if request.phase == InputPhase::Stopped { return Ok(Outcome::Reply(InputReply::Cancelled { emotions: prepared.emotions })); }
    // The trigger's edit of the rows, then the user row after the rows it leaves.
    let mut splices: Vec<Splice> = prepared.trigger.splice.into_iter().collect();
    let count = splices.iter().fold(records.total as i64, |count, splice| count - splice.delete_count + splice.messages.len() as i64);
    splices.extend(prepared.row.map(|row| Splice { start: count, delete_count: 0, messages: vec![row] }));
    let staged = match store.script_prepare_with_note(&target, &existence, Some(&fence), &prepared.edits, &splices,
        &prepared.trigger.variables, prepared.trigger.note.as_ref()) {
        Ok(staged) => staged,
        Err(error) => return reply_for(error),
    };
    let Some(attempt) = staged.attempt else { return Ok(Outcome::Reply(InputReply::Unchanged { revision: request.expected_revision })) };
    if attempt.commit.expected_revision != request.expected_revision { return Ok(Outcome::Reply(stale("revision"))); }
    let attempt = attempt.with_request_id(request.request_id.clone())?;
    let messages = risunest_sync_wire::unit::UnitKey::new(&["messages", &request.character_id, &request.conversation_id])
        .map_err(|_| crate::persistent_store::script_access::error("invalid-target"))?.as_str().to_owned();
    let mut affected_unit_keys = if staged.messages_changed { vec![messages] } else { Vec::new() };
    // The chat variables and the author note.
    for mutation in attempt.commit.unit_mutations.iter().flatten() {
        let (UnitMutation::Set { key, .. } | UnitMutation::Delete { key }) = mutation;
        affected_unit_keys.push(key.as_str().to_owned());
    }
    let before_reserve = || budget.check().map_err(|_| crate::persistent_store::script_access::error("cancelled"));
    match store.script_issue_unprotected(&attempt, &target, before_reserve) {
        Ok(Resolution::Committed(revision)) => Ok(Outcome::Reply(InputReply::Committed { revision, affected_unit_keys, emotions: prepared.emotions })),
        Ok(Resolution::NotCommitted) => Err(crate::persistent_store::script_access::error("not-committed")),
        Ok(Resolution::Unresolved(_)) => Ok(Outcome::Unresolved { attempt: Box::new(attempt), affected_unit_keys, emotions: prepared.emotions }),
        Err(error) => reply_for(error),
    }
}

/// What a request id is remembered with: the call that owns it, and the parts of the request a replay must repeat.
struct Entry { request: (String, String, i64, String, InputPhase), state: State }
enum State { Running, Done(InputReply), Unresolved(Outcome) }

#[derive(Default)]
struct Registry { entries: HashMap<String, Entry>, order: VecDeque<String> }

fn registry() -> &'static (Mutex<Registry>, Condvar) {
    static REGISTRY: OnceLock<(Mutex<Registry>, Condvar)> = OnceLock::new();
    REGISTRY.get_or_init(Default::default)
}

enum Begin { Fresh, Replay(InputReply), Resolve(Outcome) }

fn fingerprint(request: &InputRequest) -> (String, String, i64, String, InputPhase) {
    (request.character_id.clone(), request.conversation_id.clone(), request.expected_revision, request.text.clone(), request.phase)
}

fn begin(request: &InputRequest) -> StoreResult<Begin> {
    let (lock, changed) = registry();
    let mut registry = lock.lock().unwrap_or_else(PoisonError::into_inner);
    loop {
        let Some(entry) = registry.entries.get_mut(&request.request_id) else { break };
        // A handler offer is consumed once, including after the port is closed or reset.
        if request.phase == InputPhase::Handlers || entry.request != fingerprint(request) {
            return Err(crate::persistent_store::script_access::error("request-id-integrity"));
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

fn settle(running: &mut Running<'_>, outcome: Result<Outcome, StoreError>) -> StoreResult<InputReply> {
    match outcome? {
        Outcome::Reply(reply) => { running.state = Some(State::Done(reply.clone())); Ok(reply) }
        unresolved @ Outcome::Unresolved { .. } => {
            running.state = Some(State::Unresolved(unresolved));
            Err(crate::persistent_store::script_access::error("unresolved-commit"))
        }
    }
}

/// `native_script_input` over an admitted store: the reply of the request id's first call, or a new run.
pub(crate) fn input_in<R: Rng + Send>(store: &mut PersistentStore, request: &InputRequest, rng: R, clock: Arc<dyn Clock + Send + Sync>,
    new_id: &mut dyn FnMut() -> String, cancel: Arc<AtomicBool>) -> StoreResult<InputReply> {
    let begun = begin(request)?;
    let mut running = Running { id: &request.request_id, state: None };
    match begun {
        Begin::Replay(reply) => { running.state = Some(State::Done(reply.clone())); Ok(reply) }
        Begin::Resolve(Outcome::Unresolved { attempt, affected_unit_keys, emotions }) => {
            let outcome = match store.script_resolve(&attempt) {
                Ok(Resolution::Committed(revision)) => Ok(Outcome::Reply(InputReply::Committed { revision, affected_unit_keys, emotions })),
                Ok(Resolution::NotCommitted) => Ok(Outcome::Reply(stale("revision"))),
                Ok(Resolution::Unresolved(_)) => Ok(Outcome::Unresolved { attempt, affected_unit_keys, emotions }),
                Err(error) => { running.state = Some(State::Unresolved(Outcome::Unresolved { attempt, affected_unit_keys, emotions })); return Err(error); }
            };
            settle(&mut running, outcome)
        }
        Begin::Resolve(Outcome::Reply(reply)) => { running.state = Some(State::Done(reply.clone())); Ok(reply) }
        Begin::Fresh => {
            let budget = budget(cancel);
            let outcome = match run_request(store, request, rng, clock, new_id, &budget) {
                // Preserve a completed or uncertain commit even if maintenance started while it was being issued.
                Ok(Outcome::Reply(reply)) if !matches!(reply, InputReply::Committed { .. }) && budget.check().is_err() =>
                    Ok(Outcome::Reply(InputReply::Cancelled { emotions: Vec::new() })),
                // Falling back after the trigger could repeat its writes or call a plugin twice.
                Ok(Outcome::Reply(InputReply::Declined { name })) if !request.initial() => Ok(Outcome::Reply(failed(name))),
                outcome => outcome,
            };
            settle(&mut running, outcome)
        }
    }
}

#[tauri::command(async)]
pub(crate) async fn native_script_input(app: AppHandle, request: InputRequest) -> StoreResult<InputReply> {
    if request.phase == InputPhase::Handlers {
        return crate::native_log::logged("native_script_input", Box::pin(super::input_host::run(app, request)).await);
    }
    let permit = app.state::<PersistentStoreState>().admit_renderer_operation()?;
    let cancel = Arc::new(AtomicBool::new(false));
    app.state::<PersistentStoreState>().cancel_on_device_maintenance(&cancel)?;
    let joined = tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<PersistentStoreState>();
        let mut store = state.open_admitted_native_job_store(&permit)?;
        store.waiting_for_admission(|store| input_in(store, &request, OsEntropy, Arc::new(System),
            &mut || uuid::Uuid::new_v4().to_string(), cancel))
    }).await;
    crate::native_log::logged("native_script_input", joined.unwrap_or_else(|_| Err(StoreError::Store {
        message: "native script input worker stopped".to_owned(),
    })))
}

#[cfg(test)]
#[path = "input_tests.rs"]
mod tests;
