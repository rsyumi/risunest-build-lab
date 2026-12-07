//! The route's CBS stage: the native CBS processor over the stored records `risuChatParser` reads during a send.

use risunest_cbs_experimental::cbs::processor::{text_units, Character as Card, Chat, Database, LocalTime, Processor, Snapshot, Source,
    TimeZone};
use risunest_cbs_experimental::cbs::{units, Units};
use risunest_ir::clock::{Clock, Fixed, System};
use risunest_ir::rng::{OsEntropy, Rng, Tape};
use risunest_ir::stage::{Effect, ScopedTextProcessor, StageError, TextContext, TextOutput, TextProcessor, TextScope};
use risunest_ir::{json::parse_json, Budget, Error, Text, Value};
use risunest_prompt::machine::PromptInput;
use risunest_records::root::{copy, is_text, Root};
use risunest_records::{character::Character, conversation::Conversation, persona, preset::Preset, settings::Settings};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex, PoisonError};

/// The registrations whose host state the route does not capture: the trigger ID store and the window size.
const DECLINED: [&str; 3] = ["trigger_id", "screenwidth", "screenheight"];

/// The same inside a start trigger, where `{{trigger_id}}` reads the run's own ID, which a start trigger leaves null.
const SCOPED_DECLINED: [&str; 2] = ["screenwidth", "screenheight"];

/// The host-state registrations no Send oracle case covers yet: whole history rows, message times, assets, modules,
/// lore, the auxiliary model and `declare`. Each declines as `cbs`. `history`, `userhistory` and `charhistory` print
/// whole rows, IDs included, and between the reserving admission and the stored IDs a row without one carries an
/// `admission-N` placeholder (`prepare::prompt_input`), so admitting them needs the stored IDs first.
const UNPROVEN: [&str; 17] = ["lorebook", "userhistory", "charhistory", "messagetime", "messagedate", "messageunixtimearray",
    "messageidleduration", "idleduration", "axmodel", "previouschatlog", "emotionlist", "assetlist", "chardisplayasset",
    "history", "moduleenabled", "moduleassetlist", "declare"];

/// The most `Math.random()` draws one send's admission records; a send whose CBS takes more refuses.
pub(super) const MAX_DRAWS: usize = 4096;

#[path = "output_admission.rs"]
mod output_admission;

pub(super) fn admit_output_replacement(input: &PromptInput, host: Option<&HostCapture>, replacement: &[u16], budget: &Budget)
    -> Result<(), StageError> {
    let snapshot = snapshot(input, budget, host)?;
    output_admission::admit(&snapshot, replacement, budget)
}


pub(super) fn admit_output_trigger_sources(input: &PromptInput, host: Option<&HostCapture>, triggers: &Value, budget: &Budget)
    -> Result<(), StageError> {
    fn visit(snapshot: &Snapshot, value: &Value, budget: &Budget) -> Result<(), StageError> {
        match value {
            Value::Text(text) => {
                budget.work(text.len_units())?;
                let _charge = budget.reserve_owned(text.len_units().saturating_mul(2))?;
                let units = text.units().collect::<Vec<_>>();
                if risunest_cbs_experimental::cbs::parser::has_cbs_syntax(&units) {
                    output_admission::admit_trigger_source(snapshot, &units, budget)?;
                }
            }
            Value::Array(values) => for value in values.as_slice() { visit(snapshot, value, budget)?; },
            Value::Object(entries) => for (_, value) in entries.as_slice() { visit(snapshot, value, budget)?; },
            _ => {}
        }
        Ok(())
    }
    let snapshot = snapshot(input, budget, host)?;
    for trigger in triggers.array().unwrap_or_default() {
        if let Some(conditions) = trigger.get(b"conditions", budget)? { visit(&snapshot, conditions, budget)?; }
        if let Some(effects) = trigger.get(b"effect", budget)?.and_then(Value::array) {
            for effect in effects {
                if !risunest_records::root::is_text(effect.get(b"type", budget)?, "triggerlua") {
                    visit(&snapshot, effect, budget)?;
                }
            }
        }
    }
    Ok(())
}

/// Ollama entries of `getModelInfo` in the property order used by `JSON.stringify`.
pub(crate) const OLLAMA_HOSTED: &str = r#"{"id":"ollama-hosted","name":"Local","fullName":"Ollama Local","provider":16,"format":15,"flags":[6,8],"parameters":["temperature","top_p","frequency_penalty","presence_penalty"],"tokenizer":0,"recommended":true,"shortName":"Local","internalID":"ollama-hosted"}"#;
pub(crate) const OLLAMA_CLOUD: &str = r#"{"id":"ollama-cloud","name":"Cloud","fullName":"Ollama Cloud","provider":16,"format":15,"flags":[6,8],"parameters":["temperature","top_p","frequency_penalty","presence_penalty"],"tokenizer":0,"recommended":true,"shortName":"Cloud","internalID":"ollama-cloud"}"#;

/// The most local offset changes a capture holds; a zone with more declines what reads it.
const MAX_TRANSITIONS: usize = 1024;

/// The WebView state sampled at reservation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct HostCapture {
    time_zone: Zone,
    /// A recovery start keeps regex off, so a script run takes only the character's scripts.
    regex_excluded: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) display_recovery: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) plugins: Option<PluginCapture>,
    #[serde(default, rename = "localMiniLM", skip_serializing_if = "std::ops::Not::not")]
    pub(crate) local_mini_lm: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) finish_local_embedding_on_stop: bool,
    #[serde(default, deserialize_with = "context_limit_error", skip_serializing_if = "Option::is_none")]
    hanurai_context_limit_error: Option<String>,
    #[serde(default, deserialize_with = "context_limit_error", skip_serializing_if = "Option::is_none")]
    http_error_prefix: Option<String>,
}

fn context_limit_error<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    Ok(Option::<String>::deserialize(deserializer)?.filter(|text| {
        text.len() <= 512 && !text.trim().is_empty() && !text.chars().any(char::is_control)
    }))
}

impl HostCapture {
    pub(super) fn hanurai_context_limit_error(&self) -> Option<&str> { self.hanurai_context_limit_error.as_deref() }
    pub(super) fn http_error_prefix(&self) -> Option<&str> { self.http_error_prefix.as_deref() }

    pub(super) fn has_before_request(&self) -> bool {
        self.plugins.as_ref().is_some_and(|report| report.settled && report.replacer_before_request != 0)
    }

    pub(super) fn has_after_request(&self, streaming: bool) -> bool {
        !streaming && self.plugins.as_ref().is_some_and(|report| report.settled && report.replacer_after_request != 0)
    }

    pub(super) fn needs_exchange(&self, streaming: bool) -> bool {
        self.has_before_request() || self.has_after_request(streaming)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(Default))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PluginCapture {
    /// All plugins have finished starting.
    pub(crate) settled: bool,
    pub(crate) edit_process: u32,
    pub(crate) edit_output: u32,
    #[serde(default)]
    pub(crate) edit_display: u32,
    pub(crate) replacer_before_request: u32,
    pub(crate) replacer_after_request: u32,
    pub(crate) chat_output: u32,
    pub(crate) body_intercepters: u32,
}

/// The offsets `Date`'s local getters add: each `[start, offset]` holds from its start until the next one, in
/// milliseconds, up to `end`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Zone { transitions: Vec<(i64, i64)>, end: i64 }

impl HostCapture {
    #[cfg(test)]
    pub(crate) fn new(transitions: Vec<(i64, i64)>, end: i64) -> Self {
        Self { time_zone: Zone { transitions, end }, regex_excluded: false, display_recovery: false, plugins: None,
            local_mini_lm: false, finish_local_embedding_on_stop: false, hanurai_context_limit_error: None, http_error_prefix: None }
    }

    #[cfg(test)]
    pub(crate) fn with_regex_excluded(self, regex_excluded: bool) -> Self { Self { regex_excluded, ..self } }

    pub(crate) fn regex_excluded(&self) -> bool { self.regex_excluded }

    // At least one start, in increasing order before `end`, each a valid time value, and offsets within a day, as the
    // local time conversion assumes; any other capture declines what reads it.
    fn time_zone(&self) -> Option<TimeZone> {
        let Zone { transitions, end } = &self.time_zone;
        let time = |t: i64| t.unsigned_abs() <= 8_640_000_000_000_000;
        let valid = transitions.len() <= MAX_TRANSITIONS && time(*end)
            && transitions.iter().all(|&(start, offset)| time(start) && offset.unsigned_abs() < 86_400_000)
            && transitions.windows(2).all(|pair| pair[0].0 < pair[1].0) && transitions.last().is_some_and(|last| last.0 < *end);
        valid.then(|| TimeZone { transitions: transitions.iter().map(|&(start, offset)| (start as f64, offset as f64)).collect(),
            end: *end as f64 })
    }
}

fn optional(value: Option<&Value>, budget: &Budget) -> Result<Option<Units>, StageError> {
    Ok(value.unwrap_or(&Value::Undefined).stored_text(budget)?.as_ref().map(text_units))
}

fn strings(value: Option<&Value>, budget: &Budget) -> Result<HashMap<Units, Units>, StageError> {
    let mut strings = HashMap::new();
    for (key, value) in value.unwrap_or(&Value::Undefined).stored_fields() {
        budget.work(key.len_units().saturating_add(1))?;
        if let Some(value) = optional(Some(value), budget)? { strings.insert(text_units(key), value); }
    }
    Ok(strings)
}

fn values(value: Option<&Value>, budget: &Budget) -> Result<Option<Vec<Value>>, StageError> {
    match value {
        None | Some(Value::Null | Value::Undefined) => Ok(None),
        Some(entries) => entries.stored_list().iter().map(|entry| copy(entry, budget)).collect::<Result<_, _>>().map(Some),
    }
}

/// The stored records and host state consumed by the send's CBS calls.
fn snapshot(input: &PromptInput, budget: &Budget, host: Option<&HostCapture>) -> Result<Snapshot, StageError> {
    snapshot_declining(input, budget, host, &DECLINED)
}

fn snapshot_declining(input: &PromptInput, budget: &Budget, host: Option<&HostCapture>, host_state: &[&'static str])
    -> Result<Snapshot, StageError> {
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
    for card in setting("promptTemplate")?.unwrap_or(&Value::Undefined).stored_list() {
        if !is_text(card.get(b"type", budget)?, "authornote") { continue; }
        if let Some(note) = optional(card.get(b"defaultText", budget)?, budget)?.filter(|note| !note.is_empty()) {
            author_notes.push(note);
            break;
        }
    }
    let max_context = settings.number("maxContext", budget)?.filter(|value| value.is_finite()).unwrap_or(4000.0);
    let mut variables = HashMap::new();
    for (key, value) in conversation.get("scriptstate", budget)?.unwrap_or(&Value::Undefined).stored_fields() {
        budget.work(key.len_units().saturating_add(1))?;
        let mut key = key.units();
        if key.next() != Some(0x24) { continue; }
        if let Some(value) = optional(Some(value), budget)? { variables.insert(key.collect(), value); }
    }
    let first_message_index = match conversation.greeting_index(budget)? {
        Some(index) => index,
        None => character.fields().number("firstMsgIndex", budget)?.unwrap_or(-1.0),
    };
    let messages = conversation.get("message", budget)?.unwrap_or(&Value::Undefined).stored_list()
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
    let model_info = match model_value {
        Some(Value::Text(id)) if id.equals_ascii(b"reverse_proxy") || id.equals_ascii(b"openrouter") || id.equals_ascii(b"nanogpt")
            || id.as_unicode().is_some_and(|id| risunest_providers::catalog::is_direct_anthropic(id)
                || risunest_providers::catalog::is_direct_openai_chat(id)
                || risunest_providers::catalog::is_direct_openai_responses(id)
                || risunest_providers::catalog::is_direct_deepseek(id)
                || risunest_providers::catalog::is_direct_gemini(id)) => {
            let source = super::profile::ProviderSource::new(&settings, &["customAPIFormat", "enableCustomFlags", "customFlags"], budget)?;
            use risunest_providers::openai_compatible::BuildError;
            Some(risunest_providers::catalog::model_record(id, &source, budget).map_err(|error| match error {
                BuildError::Budget(error) => StageError::from(error),
                _ => StageError::Unsupported(std::borrow::Cow::Borrowed("model")),
            })?)
        }
        Some(Value::Text(id)) if id.equals_ascii(b"ollama-hosted") && !settings.truthy("enableCustomFlags", budget)? =>
            Some(parse_json(OLLAMA_HOSTED, budget)?),
        Some(Value::Text(id)) if id.equals_ascii(b"ollama-cloud") && !settings.truthy("enableCustomFlags", budget)? =>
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
        local_time: host.and_then(HostCapture::time_zone).map(|zone| LocalTime { zone, ..LocalTime::default() }),
        ..Database::default()
    };
    let declined = host_state.iter().chain(&UNPROVEN).copied().chain((!model_captured).then_some("metadata")).collect();
    Ok(Snapshot { user, source: Source::Database(Box::new(database)), declined, ..Snapshot::default() })
}

// A host-dependent form or a draw limit keeps its route refusal name.
fn refusal(error: StageError) -> StageError {
    let reason = match &error {
        StageError::Limit(name) if &**name == "cbs-draws" => return StageError::Unsupported(Cow::Borrowed("cbs.random-draws")),
        StageError::Unsupported(reason) => &**reason,
        _ => return error,
    };
    match reason {
        "declined:trigger_id" => StageError::Unsupported(Cow::Borrowed("cbs.trigger_id")),
        "declined:screenwidth" => StageError::Unsupported(Cow::Borrowed("cbs.screenwidth")),
        "declined:screenheight" => StageError::Unsupported(Cow::Borrowed("cbs.screenheight")),
        "declined:metadata" => StageError::Unsupported(Cow::Borrowed("cbs.metadata")),
        "local-time" | "time-zone-range" => StageError::Unsupported(Cow::Borrowed("cbs.local-time")),
        _ => StageError::Unsupported(Cow::Borrowed("cbs")),
    }
}

struct RouteText { text: Box<dyn TextProcessor + Send> }
impl TextProcessor for RouteText {
    fn process(&mut self, input: &Text, context: &TextContext, budget: &Budget) -> Result<TextOutput, StageError> {
        self.text.process(input, context, budget).map_err(refusal)
    }
    fn apply(&mut self, effect: &Effect, budget: &Budget) -> Result<(), StageError> {
        self.text.apply(effect, budget).map_err(refusal)
    }
}

/// The `Date.now()` reading and the `Math.random()` draws, as IEEE 754 bit patterns, that a send's admission took, so
/// every later run of the send reads the same time and takes the same branches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Entropy { pub(super) now: u64, pub(super) draws: Vec<u64> }

impl Entropy {
    /// Whether the run drew `Math.random()` at all.
    #[allow(dead_code)]
    pub(crate) fn drew(&self) -> bool { !self.draws.is_empty() }
    /// A fixed `Date.now()` and a `Math.random()` tape, as the TS oracles stub them.
    #[cfg(test)]
    pub(crate) fn pinned(now: f64, draws: &[f64]) -> Self {
        Self { now: now.to_bits(), draws: draws.iter().map(|draw| draw.to_bits()).collect() }
    }
}

/// Where a CBS run reads `Date.now()` and draws `Math.random()`.
pub(crate) enum Draws<'a> {
    /// One clock reading and operating-system draws, which the recorder keeps.
    #[allow(dead_code)]
    Record(&'a Recorder),
    /// The reading and the draws an admission recorded; a run that needs more draws fails.
    #[cfg_attr(not(test), allow(dead_code))]
    Replay(&'a Entropy),
    /// The same, until `served` is set: the admission answered each Lua call as if it did nothing, so once the owned run
    /// has run Lua, a path that needs more draws than recorded continues with operating-system draws.
    ReplayThenFresh { entropy: &'a Entropy, served: Arc<AtomicBool> },
    /// The system clock and operating-system draws.
    Fresh,
}

impl Draws<'_> {
    /// The flag the run sets once it has run Lua, shared with its draws when they continue.
    pub(super) fn lua_served(&self) -> Arc<AtomicBool> {
        match self { Self::ReplayThenFresh { served, .. } => served.clone(), _ => Arc::default() }
    }
}

/// The recorded draws, then operating-system draws once the run has run Lua.
pub(super) struct Continued { tape: Tape, served: Arc<AtomicBool> }

impl Continued {
    pub(super) fn new(entropy: &Entropy, served: &Arc<AtomicBool>) -> Self {
        Self { tape: Tape::new(entropy.draws.iter().map(|draw| f64::from_bits(*draw)).collect()), served: served.clone() }
    }
}

impl Rng for Continued {
    fn random(&mut self) -> Result<f64, Error> {
        match self.tape.random() {
            Err(Error::Limit("rng-tape")) if self.served.load(Ordering::Acquire) => OsEntropy.random(),
            draw => draw,
        }
    }
}

/// The clock reading and the draws of one recording run.
pub(crate) struct Recorder { pub(super) now: f64, pub(super) draws: Arc<Mutex<Vec<f64>>> }

#[allow(dead_code)]
impl Recorder {
    pub(crate) fn new() -> Self { Self { now: System.now_ms(), draws: Arc::default() } }
    pub(crate) fn entropy(&self) -> Entropy {
        let draws = self.draws.lock().unwrap_or_else(PoisonError::into_inner);
        Entropy { now: self.now.to_bits(), draws: draws.iter().map(|draw| draw.to_bits()).collect() }
    }
}

// Operating-system draws, each kept for the recorder.
pub(super) struct Recording(pub(super) Arc<Mutex<Vec<f64>>>);
impl Rng for Recording {
    fn random(&mut self) -> Result<f64, Error> {
        let mut draws = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if draws.len() == MAX_DRAWS { return Err(Error::Limit("cbs-draws")); }
        let draw = OsEntropy.random()?;
        draws.push(draw);
        Ok(draw)
    }
}

/// The CBS stage over [`snapshot`] with the reservation's host capture, reading `Date.now()` and drawing `Math.random()`
/// as `draws` says.
pub(super) fn processor(input: &PromptInput, budget: &Budget, draws: &Draws, host: Option<&HostCapture>)
    -> Result<Box<dyn TextProcessor + Send>, StageError> {
    let snapshot = snapshot(input, budget, host)?;
    let text: Box<dyn TextProcessor + Send> = match draws {
        Draws::Record(recorder) => {
            Box::new(Processor::with_clock(snapshot, Recording(recorder.draws.clone()), Arc::new(Fixed(recorder.now))))
        }
        Draws::Replay(entropy) => {
            let tape = Tape::new(entropy.draws.iter().map(|draw| f64::from_bits(*draw)).collect());
            Box::new(Processor::with_clock(snapshot, tape, Arc::new(Fixed(f64::from_bits(entropy.now)))))
        }
        Draws::ReplayThenFresh { entropy, served } => {
            Box::new(Processor::with_clock(snapshot, Continued::new(entropy, served), Arc::new(Fixed(f64::from_bits(entropy.now)))))
        }
        Draws::Fresh => Box::new(Processor::new(snapshot, OsEntropy)),
    };
    Ok(Box::new(RouteText { text }))
}

pub(super) fn processor_with_runtime(input: &PromptInput, budget: &Budget, rng: super::rng::SharedRng,
    clock: Arc<dyn Clock + Send + Sync>, host: Option<&HostCapture>) -> Result<Box<dyn TextProcessor + Send>, StageError> {
    let snapshot = snapshot(input, budget, host)?;
    Ok(Box::new(RouteText { text: Box::new(Processor::with_clock(snapshot, rng, clock)) }))
}

/// The CBS a start trigger evaluates against its own variables (`risuChatParser` inside `runTrigger`): the prompt's
/// snapshot with its declines, drawing from the prompt's `Math.random()` and reading its clock.
pub(super) struct ScopedText { text: Processor<super::rng::SharedRng> }

impl TextProcessor for ScopedText {
    fn process(&mut self, input: &Text, context: &TextContext, budget: &Budget) -> Result<TextOutput, StageError> {
        self.text.process(input, context, budget).map_err(refusal)
    }
    fn apply(&mut self, effect: &Effect, budget: &Budget) -> Result<(), StageError> {
        self.text.apply(effect, budget).map_err(refusal)
    }
}

impl ScopedTextProcessor for ScopedText {
    fn process_scoped(&mut self, input: &Text, context: &TextContext, scope: TextScope<'_>, budget: &Budget) -> Result<Text, StageError> {
        self.text.process_scoped(input, context, scope, budget).map_err(|error| match error {
            // A truthy value other than a string, such as a number or object a trigger wrote, reads as a `{text, var}`
            // result: TS throws a TypeError reading its missing `var`, or reads the `var` it holds. The route leaves such
            // a send to TS.
            StageError::Invalid(name) if name == "matcher-result" => StageError::Unsupported(Cow::Borrowed("triggers")),
            StageError::Unsupported(name) if name == "matcher-result-var" => StageError::Unsupported(Cow::Borrowed("triggers")),
            error => refusal(error),
        })
    }
}

pub(super) fn scoped_processor(input: &PromptInput, budget: &Budget, rng: super::rng::SharedRng, clock: Arc<dyn Clock + Send + Sync>,
    host: Option<&HostCapture>) -> Result<ScopedText, StageError> {
    let snapshot = snapshot_declining(input, budget, host, &SCOPED_DECLINED)?;
    Ok(ScopedText { text: Processor::with_clock(snapshot, rng, clock) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn global_variables_keep_nullish_defaults_and_stored_empty_text() {
        let budget = Budget::new(risunest_ir::Limits {
            max_owned_bytes: 1 << 24, max_json_bytes: 1 << 20, max_text_units: 1 << 20, max_values: 1 << 16,
            max_depth: 64, max_work: 1 << 20,
        }, Arc::new(AtomicBool::new(false))).unwrap();
        let parse = |json| parse_json(json, &budget).unwrap();
        let input = PromptInput {
            root: parse(r#"{"globalChatVariables":{
                "rootNull":null,"rootEmpty":"","localNull":"root","localEmpty":"root","override":"root"
            }}"#),
            preset: None,
            character: parse(r#"{"chaId":"synthetic","name":"Card"}"#),
            conversation: parse(r#"{"id":"synthetic-chat","message":[],
                "GLGlobalVariables":{"localNull":null,"localEmpty":"","override":"local"}
            }"#),
            history_start: None,
            history_ended_at_all_before: false,
            continue_instruction: false,
        };
        let mut processor = processor(&input, &budget, &Draws::Fresh, None).unwrap();
        let source = Text::from_str(concat!("{{getglobalvar::rootNull}}|{{getglobalvar::rootEmpty}}|",
            "{{getglobalvar::localNull}}|{{getglobalvar::localEmpty}}|{{getglobalvar::override}}"), &budget).unwrap();
        let output = processor.process(&source, &TextContext::default(), &budget).unwrap();
        assert_eq!(output.text.as_unicode(), Some("null||root|root|local"));
    }
}

#[cfg(test)]
#[test]
fn buffered_cbs_reads_the_catalog_model_from_the_bound_preset() {
    use super::prepare::{prompt_input, PREPARATION_LIMITS};
    use crate::persistent_store::generation::preparation_tests::{database, stored};

    use serde_json::json;

    for (id, expected_name, short_name, format, provider, tokenizer) in [
        ("reverse_proxy", "Custom API", "Custom API", 0, 4, 0),
        ("claude-sonnet-4-6", "Claude 4.6 Sonnet", "4.6 Sonnet", 2, 1, 6),
        ("gemini-flash-lite-latest", "Gemini Flash Lite Latest", "Gemini Flash Lite Latest", 5, 2, 10),
    ] {
        let card = database(&json!({"root":{"aiModel":"ollama-hosted"},"preset":{"aiModel":id}}));
        let (_directory, mut store, intent) = stored(&card);
        let captured = store.generation_preparation_snapshot(&intent).unwrap();
        let budget = Budget::new(PREPARATION_LIMITS, std::sync::Arc::default()).unwrap();
        let input = prompt_input(&captured, &budget).unwrap();
        let Source::Database(database) = snapshot(&input, &budget, captured.host.as_ref()).unwrap().source else {
            panic!("CBS database missing");
        };
        let model = database.model_info.unwrap();
        let Some(Value::Text(name)) = model.get(b"name", &budget).unwrap() else { panic!("model name missing") };
        assert_eq!(name.as_unicode(), Some(expected_name));
        let mut cbs = processor(&input, &budget, &Draws::Fresh, None).unwrap();
        let source = Text::from_str(concat!("Prefill={{prefill_supported}}. ",
            "{{metadata::modelName}} / {{metadata::modelshortname}} / {{metadata::modelinternalid}} / ",
            "{{metadata::modelformat}} / {{metadata::modelprovider}} / {{metadata::modeltokenizer}}"), &budget).unwrap();
        let result = cbs.process(&source, &TextContext::default(), &budget).unwrap();
        let expected = format!("Prefill=0. {expected_name} / {short_name} / {id} / {format} / {provider} / {tokenizer}");
        assert_eq!(result.text.as_unicode(), Some(expected.as_str()));
        let browser = Text::from_str("{{metadata::browserlanguage}}", &budget).unwrap();
        assert_eq!(cbs.process(&browser, &TextContext::default(), &budget).unwrap_err(),
            StageError::Unsupported(Cow::Borrowed("cbs.metadata")));
    }
}
