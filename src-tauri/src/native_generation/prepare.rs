use super::aux_request::BannedScripts;
use super::cbs::{Draws, HostCapture, LuaSeed};
use super::inputs::{array, effective_settings, selected_persona, truth, unsupported, LocalEmbedding, PreparationError, PreparationSnapshot};
use super::preparation_effects::{preparation_variables, saved_text, selected_persona_id, stored, PreparedVariablePlan, RecordUnit};
use super::modules::Evaluation;
use super::{memory_http::Operation, rng::Dependency};
use crate::persistent_store::commands::hypa::native_cache::NativeCache;
use super::profile::{self, Profile, SendTarget};
use crate::native_tokenizer::{GenerationCountError, GenerationCounter};
use super::scripts::{edit_output_scripts, edit_process_scripts, ProcessEmotions, RouteScripts, SharedText};
use risunest_ir::chat::{PromptMessage, Role};
use risunest_ir::stage::{
    Effect, HostReply, HostRequest, MemoryStage, SimilaritySearch, StageError, Step, TextProcessor, TokenCounter, TokenInput,
};
use risunest_ir::{Budget, Limits, OwnedVec, Text, Value as Ir};
use risunest_memory::supa::LEGACY_QUERY_MEMO;
use risunest_prompt::accounting::{message_accounting, MessageAccounting};
use risunest_prompt::machine::{PromptFailure, PromptInput, PromptMachine, PromptOutcome, PromptOutput, PromptPolicy, PromptStages};
use risunest_records::{preset::Preset, root::Root, settings::Settings};
use risunest_tokenizer::counter::google::{Answer, GoogleCloud};
use serde::Serialize;
use serde_json::{json, Number, Value};
use std::borrow::Cow;
use std::collections::VecDeque;
use std::sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex, PoisonError};

// One send's stored records; the store already bounds the history to 4096 messages and 8 MiB.
pub(crate) const PREPARATION_LIMITS: Limits = Limits { max_owned_bytes: 1 << 30, max_json_bytes: 1 << 26, max_text_units: 1 << 26,
    max_values: 1 << 26, max_depth: 128, max_work: usize::MAX / 4 };
const LEGACY_QUERY_MEMO_DIAGNOSTIC: &str = "Legacy Hypa could not form the embedding query because a chat ID was not text.";

// The interaction writes a fresh counter when the stored container is malformed.
pub(crate) fn next_statics(root: &Value) -> Result<Value, PreparationError> {
    let Some(statics) = root.get("statics").and_then(Value::as_object) else {
        return Ok(json!({"messages": 1, "imports": 0}));
    };
    let error = |_| PreparationError::Invalid("statics.messages".into());
    let budget = Budget::new(PREPARATION_LIMITS, Arc::new(AtomicBool::new(false))).map_err(error)?;
    let count = stored_scalar(statics.get("messages").unwrap_or(&Value::Null), &budget)
        .and_then(|stored| stored.stored_number(&budget)).map_err(error)?
        .filter(|count| count.is_finite()).unwrap_or(0.0);
    let mut next = statics.clone();
    next.insert("messages".into(), Value::Number(finite_metadata(count + 1.0, "statics.messages")?));
    Ok(Value::Object(next))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct PreparedMessage {
    pub role: String,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PreparedOllamaTurn {
    pub messages: Vec<PreparedMessage>,
    #[serde(skip)]
    pub(super) before_request: Option<Vec<PromptMessage>>,
    #[serde(skip)]
    pub(super) request_triggers: bool,
    #[serde(skip)]
    pub(super) buffered_messages: Option<Vec<PromptMessage>>,
    #[serde(skip)]
    pub(super) ollama_format: Option<risunest_providers::common::reformat::MessageFormat>,
    #[serde(skip)]
    pub(super) bias: Vec<(Text, f64)>,
    #[serde(skip)]
    pub(super) bias_tokens: super::novelai_transport::BiasTokens,
    #[serde(skip)]
    pub(super) chat_bias: Vec<(Text, f64)>,
    #[serde(skip)]
    pub(super) deferred_chat_bias_error: Option<Box<super::owner::Diagnostic>>,
    #[serde(skip)]
    pub(super) deferred_novelai_bias_error: Option<Box<super::owner::Diagnostic>>,
    pub input_tokens: Number,
    pub output_tokens: Number,
    pub max_context: Number,
    /// None keeps the old marker. A present effect deletes it or writes its JSON value.
    pub last_memory: Option<Option<Value>>,
    pub character_name: String,
    pub user_name: String,
    /// The response row's `promptInfo` from the start of the send; `None` keeps `{}`.
    #[serde(skip)]
    pub(super) prompt_info: Option<Value>,
    /// The evaluated `db.localStopStrings` an Ooba or Mancer request sends; `None` sends `getStopStrings`.
    #[serde(skip)]
    pub(super) stop_strings: Option<Vec<Text>>,
    #[serde(skip)]
    pub(super) schema: Option<RequestSchema>,
    #[serde(skip)]
    pub(super) lua_edit_output: bool,
    /// The selection the send's tool owner lists from.
    #[serde(skip)]
    pub(super) tools: super::tool_entries::ToolSelection,
    #[serde(skip)]
    pub(super) banned: Arc<BannedScripts>,
}

#[cfg(test)]
impl PreparedOllamaTurn {
    pub(crate) fn buffered_messages(&self) -> Option<&[PromptMessage]> { self.buffered_messages.as_deref() }
}

/// What a preparation that did not fail sends: the request, or nothing when the start trigger set `stopSending`, after
/// which TS stores the trigger's writes and ends the send before Memory and the request.
#[derive(Debug)]
pub(crate) enum PreparedSend { Turn(PreparedOllamaTurn), Stopped }

impl PreparedSend {
    #[cfg(test)]
    pub(crate) fn turn(self) -> PreparedOllamaTurn {
        match self { Self::Turn(turn) => turn, Self::Stopped => panic!("the start trigger stopped the send") }
    }
}

#[derive(Debug)]
pub(crate) struct PreparationAttempt {
    pub result: Result<PreparedSend, PreparationError>,
    pub variables: PreparedVariablePlan,
    #[cfg(test)]
    pub(crate) process_emotions: Vec<String>,
    pub(super) stoppable_embedding_failure: bool,
    pub(super) dynamic_assets: bool,
}

/// The delivery mode, local inference, page services and record units the send needs at reservation.
#[derive(Debug)]
pub(crate) struct Admission {
    pub streaming: bool,
    pub all_streaming: bool,
    pub local_embedding: Option<LocalEmbedding>,
    pub local_distil_bart: bool,
    pub page_calls: bool,
    pub remote_mcp: bool,
    pub preparation_only_bans: bool,
    pub ban_characterset: Vec<String>,
    pub record_units: Vec<RecordUnit>,
    /// The subset the page continues to guard after preparation commits.
    pub output_record_units: Vec<RecordUnit>,
}

// TS selects triggers led by `triggercode` or `triggerlua` in every mode. The Lua screen handles a standalone
// Lua effect. Declarative triggers are screened separately in each phase the owner serves.
fn active_triggers(value: &Value, block_output: bool) -> bool {
    array(value).iter().any(|trigger| {
        let effects = array(&trigger["effect"]);
        match effects.first().map(|effect| effect["type"].as_str()) {
            None => false,
            Some(Some("triggercode")) => true,
            Some(Some("triggerlua")) => effects.len() > 1,
            Some(_) => block_output && trigger["type"] == "output",
        }
    })
}

pub(super) fn plugin_participation(db: &Value, host: Option<&HostCapture>, uses_body_interceptors: bool, live_display: bool) -> Result<(), PreparationError> {
    match host.and_then(|host| host.plugins.as_ref()) {
        Some(report) if !report.settled => Err(unsupported("plugins.starting")),
        Some(report) if live_display && report.edit_display != 0 => Err(unsupported("plugins.editDisplay")),
        Some(report) if uses_body_interceptors && report.body_intercepters != 0 => Err(unsupported("plugins")),
        None if array(&db["plugins"]).iter().any(|plugin| truth(&plugin["enabled"]) && plugin["version"] == "3.0") =>
            Err(unsupported("plugins")),
        _ => Ok(()),
    }
}

fn inline_image(chara: &Value) -> bool {
    chara["viewScreen"] == "imggen" && truth(&chara["inlayViewScreen"])
}

fn admit_view_screen(snapshot: &PreparationSnapshot) -> Result<(), PreparationError> {
    let chara = &snapshot.history.character;
    if inline_image(chara) {
        if !page_calls(snapshot) { return Err(unsupported("inlayViewScreen")); }
    } else if super::emotion::image_enabled(chara) && !snapshot.host.as_ref().is_some_and(|host| host.image_view) {
        return Err(unsupported("viewScreen"));
    }
    Ok(())
}

pub(super) fn auto_continue_settings(db: &Value) -> (f64, bool) {
    (db["autoContinueMinTokens"].as_f64().unwrap_or(0.0), truth(&db["autoContinueChat"]))
}

fn admit_response_prompts(snapshot: &PreparationSnapshot, issued: Option<&PreparationSnapshot>) -> Result<(), PreparationError> {
    let (minimum, unfinished) = auto_continue_settings(&snapshot.root);
    if minimum > 0.0 || unfinished {
        // Admission already has the targets. On response the request override may have changed since reservation.
        if let Some(issued) = issued {
            profile::send_targets(issued)?;
            profile::send_targets(snapshot)?;
        }
        for send in std::iter::once(snapshot).chain(issued) {
            // A separate request target can use a different provider from the base tokenizer.
            if let Some(base) = send.preset["aiModel"].as_str().filter(|id| profile::is_plugin_model(id)) {
                if !send.host.as_ref().and_then(HostCapture::provider)
                    .is_some_and(|provider| provider.matches_model(base, &send.preset, &send.root)) {
                    return Err(unsupported("tokenizer"));
                }
            }
        }
        // Check the resend before dispatch. Response snapshots can omit history or already contain a checkpoint.
        if issued.is_none() && snapshot.mode.is_ordinary() && !super::send_mode::can_start_reroll_round(snapshot) {
            return Err(unsupported("autoContinue.reroll"));
        }
    }
    Ok(())
}

fn needs_live_display(snapshot: &PreparationSnapshot, streaming: bool) -> bool {
    streaming && !snapshot.streaming_display_deferred()
        && !snapshot.host.as_ref().is_some_and(|host| host.display_recovery)
}

#[derive(Clone, Copy)]
enum AdmissionStage { Reservation, Preview, Owned }

// Returns the `editprocess` scripts, delivery mode and banned scripts.
fn admit<'a>(snapshot: &'a PreparationSnapshot, db: &'a Value, targets: &[SendTarget<'_>], stage: AdmissionStage)
    -> Result<(Vec<&'a Value>, bool, BannedScripts), PreparationError> {
    let chara = &snapshot.history.character;
    for target in targets { target.admit(snapshot, db)?; }
    // A plugin can return either form regardless of useStreaming. Reserve checkpoint support and
    // screen the stricter streamed paths. The actual reply selects the sink at dispatch.
    let streaming = targets.iter().any(|target| target.can_stream());
    let live_display = needs_live_display(snapshot, streaming);
    let scripts = edit_process_scripts(snapshot, db)?;
    let block_output = streaming && matches!(stage, AdmissionStage::Preview);
    if active_triggers(&chara["triggerscript"], block_output) { return Err(unsupported("triggers")); }
    super::lua_admission::screen(chara)?;
    super::lua_admission::screen_output(chara, streaming)?;
    super::lua_admission::screen_history(&snapshot.history)?;
    let interceptors = targets.iter().any(|target| target.profile.uses_body_interceptors());
    plugin_participation(db, snapshot.host.as_ref(), interceptors, live_display)?;
    if live_display { super::lua_admission::screen_live_display(chara)?; }
    super::memory::eligibility(snapshot, db)?;
    admit_view_screen(snapshot)?;
    admit_response_prompts(snapshot, None)?;
    if matches!(stage, AdmissionStage::Preview)
        && targets.iter().any(|target| profile::uses_responses(target.id, &snapshot.preset, &snapshot.root)) {
        super::tool_entries::admit_model_tools(db)?;
    }
    let banned = BannedScripts::compile(db)?;
    Ok((scripts, streaming, banned))
}

pub(super) struct Names { pub(super) character_name: String, pub(super) user_name: String, pub(super) prompt_info: Option<Value>,
    pub(super) lua_edit_output: bool, request_triggers: bool, dynamic_assets: bool, pub(super) tools: super::tool_entries::ToolSelection, banned: BannedScripts }

// The greeting index after `characterFormatUpdate`, which sets `chat.fmIndex ??= cha.firstMsgIndex ?? -1`.
pub(super) fn greeting_index(snapshot: &PreparationSnapshot) -> Value {
    let stored = &snapshot.history.conversation["fmIndex"];
    if !stored.is_null() { return stored.clone(); }
    let first = &snapshot.history.character["firstMsgIndex"];
    if first.is_null() { json!(-1) } else { first.clone() }
}

// These scalar reads do not inspect or copy the children of a malformed container.
pub(super) fn stored_scalar(value: &Value, budget: &Budget) -> Result<Ir, risunest_ir::Error> {
    match value {
        Value::Array(_) => Ok(Ir::Array(OwnedVec::new(budget)?)),
        Value::Object(_) => Ok(Ir::Object(OwnedVec::new(budget)?)),
        _ => ir_value(value, 0, budget),
    }
}

// The names the response markers read. A bound persona reads its own name, and an unbound user uses the effective
// username, with the load default when it is nullish.
pub(super) fn names(snapshot: &PreparationSnapshot, db: &Value, budget: &Budget) -> Result<Names, PreparationError> {
    let marker = |name: &Value, default: &str| {
        stored_scalar(name, budget).and_then(|value| value.stored_text(budget))
            .map(|text| text.as_ref().map_or_else(|| default.to_owned(), saved_text))
            .map_err(|_| PreparationError::Invalid("response-marker".into()))
    };
    let character_name = marker(&snapshot.history.character["name"], "")?;
    let (_, bound) = selected_persona(&snapshot.root, &snapshot.history.conversation);
    let user_name = match bound {
        Some(bound) => marker(&bound["name"], "")?,
        None => marker(&db["username"], "User")?,
    };
    Ok(Names { character_name, user_name, prompt_info: None, lua_edit_output: false, request_triggers: false,
        dynamic_assets: false, tools: Default::default(), banned: Default::default() })
}

// `promptInfo`, which `sendChat` builds before it prepares the request, from the records the send started with.
fn prompt_info(evaluation: &Evaluation, budget: &Budget) -> Result<Option<Value>, PreparationError> {
    let info = risunest_prompt::machine::prompt_info(&evaluation.input, &evaluation.modules, budget)
        .map_err(|error| preparation_error(error, &TokenizerFailure::default()))?;
    Ok(info.as_ref().and_then(stored))
}

// `JSON.parse` of a stored record: JS property order (array-index keys ascending, then the others in stored order) and
// JS numbers. serde_json holds each key once, so no key is defined twice.
pub(super) fn ir_value(value: &Value, depth: usize, budget: &Budget) -> Result<Ir, risunest_ir::Error> {
    budget.work(1)?;
    if depth > PREPARATION_LIMITS.max_depth { return Err(risunest_ir::Error::Limit("json-depth")); }
    Ok(match value {
        Value::Null => Ir::Null,
        Value::Bool(value) => Ir::Bool(*value),
        Value::Number(number) => Ir::Number(number.as_f64().ok_or(risunest_ir::Error::Invariant("json-number"))?),
        Value::String(value) => Ir::Text(Text::from_str(value, budget)?),
        Value::Array(values) => {
            let mut array = OwnedVec::new(budget)?;
            for value in values { array.push(ir_value(value, depth + 1, budget)?)?; }
            Ir::Array(array)
        }
        Value::Object(entries) => {
            let (mut indexed, mut named) = (Vec::new(), Vec::new());
            for (key, value) in entries {
                match array_index(key) { Some(index) => indexed.push((index, key, value)), None => named.push((key, value)) }
            }
            indexed.sort_unstable_by_key(|(index, ..)| *index);
            let mut object = OwnedVec::new(budget)?;
            for (key, value) in indexed.into_iter().map(|(_, key, value)| (key, value)).chain(named) {
                object.push((Text::from_str(key, budget)?, ir_value(value, depth + 1, budget)?))?;
            }
            Ir::Object(object)
        }
    })
}

// A canonical array index: `0` or digits without a leading zero, below 2^32 - 1.
fn array_index(key: &str) -> Option<u32> {
    let bytes = key.as_bytes();
    if bytes.is_empty() || bytes.len() > 10 || !bytes.iter().all(u8::is_ascii_digit) || (bytes[0] == b'0' && bytes.len() > 1) { return None; }
    key.parse::<u64>().ok().filter(|index| *index < u64::from(u32::MAX)).map(|index| index as u32)
}

// Admission reads the stored IDs. The owned run and preview receive their own normalized snapshots.
pub(super) fn prompt_input(snapshot: &PreparationSnapshot, budget: &Budget) -> Result<PromptInput, risunest_ir::Error> {
    let mut messages = OwnedVec::new(budget)?;
    for entry in &snapshot.history.messages {
        messages.push(ir_value(entry, 2, budget)?)?;
    }
    let mut conversation = ir_value(&snapshot.history.conversation, 0, budget)?;
    conversation.define(Text::from_str("message", budget)?, Ir::Array(messages), budget)?;
    // `characterFormatUpdate` sets these defaults on the selected character and its chats before TS sends.
    if snapshot.history.conversation.get("fmIndex").is_none_or(Value::is_null) {
        conversation.define(Text::from_str("fmIndex", budget)?, ir_value(&greeting_index(snapshot), 1, budget)?, budget)?;
    }
    let mut character = ir_value(&snapshot.history.character, 0, budget)?;
    if snapshot.history.character.is_object() && snapshot.history.character.get("exampleMessage").is_none_or(Value::is_null) {
        character.define(Text::from_str("exampleMessage", budget)?, Ir::Text(Text::from_str("", budget)?), budget)?;
    }
    if snapshot.history.character.is_object() && snapshot.history.character.get("triggerscript").is_none_or(Value::is_null) {
        character.define(Text::from_str("triggerscript", budget)?, Ir::Array(OwnedVec::new(budget)?), budget)?;
    }
    if inline_image(&snapshot.history.character) && !truth(&snapshot.history.character["newGenData"]) {
        let data = json!({ "prompt": "best quality, {{slot}}", "negative": "worse quality", "emotionInstructions": "",
            "instructions": concat!("You must always output the character's image as a keyword-formatted prompts that can be used ",
                "in stable diffusion  at the end of a conversation. Use one image, depending on character, place, situation, etc. ",
                r#"keyword should be long enough. Form: <ImgGen="<keyword-formatted prompt>">"#)
        });
        character.define(Text::from_str("newGenData", budget)?, ir_value(&data, 1, budget)?, budget)?;
    }
    if snapshot.history.character["viewScreen"] == "emotion" && truth(&snapshot.history.character["inlayViewScreen"])
        && !truth(&snapshot.history.character["newGenData"]) {
        let data = json!({ "prompt": "", "negative": "", "instructions": "",
            "emotionInstructions": concat!("You must always output the character's emotional image as a command at the end of a conversation. ",
                "The command must be selected from a given list, and it's better to have variety than to repeat images used in previous chats. ",
                "Use one image, depending on the character's emotion. See the list below. ",
                r#"Form: <Emotion="<image command>"> Example: <Emotion="Agree"> List of commands: {{slot}}"#)
        });
        character.define(Text::from_str("newGenData", budget)?, ir_value(&data, 1, budget)?, budget)?;
    }
    let mut root = ir_value(&snapshot.root, 0, budget)?;
    if snapshot.root["supaModelType"].is_null() {
        root.define(Text::from_str("supaModelType", budget)?, Ir::Text(Text::from_str("none", budget)?), budget)?;
    }
    Ok(PromptInput { root, preset: Some(ir_value(&snapshot.preset, 0, budget)?), character,
        conversation, history_start: snapshot.history.window.map(|window| window.start),
        history_ended_at_all_before: snapshot.history.window.is_some_and(|window| window.ended_at_all_before),
        continue_instruction: snapshot.mode.is_continue() && snapshot.preset["aiModel"].as_str().is_some_and(|model|
            ["claude", "gpt", "openrouter", "reverse_proxy"].iter().any(|prefix| model.starts_with(*prefix))) })
}

fn invalid(name: &'static str) -> StageError { StageError::Invalid(Cow::Borrowed(name)) }

type TokenizerFailure = Arc<Mutex<Option<String>>>;

/// `tokenizeChat` under the profile's counter; a tokenizer error leaves its code in `failure`. A run whose lore, start
/// trigger or memory reads the counts also screens the counter's input limits. Text counts have no message overhead, and
/// supported tokenizer failures retain their production-boundary identity.
pub(super) struct Tokens {
    accounting: risunest_tokenizer::counter::ChatAccounting,
    counter: GenerationCounter,
    screen: bool,
    pub(super) failure: TokenizerFailure,
    google: Option<GoogleCount>,
}

/// `tokenizeGoogleCloud`: each text the session's answers do not cover asks the count API, and a reply other than 200
/// counts that text with the profile's Gemma counter. `waiting` tells the owner the machine's request is this count.
struct GoogleCount { cloud: Arc<GoogleCloud>, pending: Option<CountQueue>, waiting: Arc<AtomicBool> }

// The texts of one count, each with the tokens TS adds after it; the front one is with the host once requested. `media`
// holds the `tokenizeMultiModal` terms TS adds after the text counts.
struct CountQueue { texts: VecDeque<(Text, u32)>, total: u32, media: Vec<f64> }

// Lua and v2Tokenize count raw text with the current base model.
fn script_counter(snapshot: &PreparationSnapshot, budget: &Budget) -> Result<Tokens, PreparationError> {
    let counter = profile::counter_with_provider(snapshot, profile::script_tokenizer_provider(snapshot)?, budget)?;
    Ok(Tokens { accounting: Default::default(), counter, screen: true, failure: TokenizerFailure::default(), google: None })
}

// Lua counts raw text with the same base model, cloud memo and Gemma fallback as the prompt.
pub(super) fn lua_counter(snapshot: &PreparationSnapshot, budget: &Budget) -> Result<impl TokenCounter, PreparationError> {
    let mut tokens = script_counter(snapshot, budget)?;
    tokens.google = profile::google_count(snapshot, &snapshot.root, budget)?
        .map(|cloud| GoogleCount { cloud: Arc::new(cloud), pending: None, waiting: Arc::default() });
    Ok(tokens)
}

fn tokenizer_failure(failure: &TokenizerFailure, code: String) -> StageError {
    *failure.lock().unwrap_or_else(PoisonError::into_inner) = Some(code);
    invalid("tokenizer")
}

// `total` with the `media` terms added in f64, in order, as TS adds them. A total a count cannot hold, below 0 or above
// `u32::MAX`, is `Invalid("token-count")`.
fn with_media(total: u32, media: impl IntoIterator<Item = f64>) -> Result<u32, StageError> {
    let total = media.into_iter().fold(f64::from(total), |total, term| total + term);
    if (0.0..=f64::from(u32::MAX)).contains(&total) { Ok(total as u32) } else { Err(invalid("token-count")) }
}

impl Tokens {
    fn encode(&self, text: &Text, budget: &Budget) -> Result<u32, StageError> {
        self.counter.evaluate(text, budget, self.screen).map_err(|error| match error {
            GenerationCountError::Stage(error) => error,
            GenerationCountError::Tokenizer(code) => tokenizer_failure(&self.failure, code),
        })
    }

    // `tokenizeMultiModal` of each of the message's `multimodals`, in order.
    fn media<'a>(&'a self, message: &'a PromptMessage) -> impl Iterator<Item = f64> + 'a {
        message.multimodals.iter().flatten().map(move |data| risunest_tokenizer::counter::multimodal_tokens(&self.accounting, data))
    }

    // Counts the queued texts until one needs the count API.
    fn advance(&mut self, mut queue: CountQueue, budget: &Budget) -> Result<Step<u32>, StageError> {
        let google = self.google.as_mut().ok_or_else(|| invalid("resume"))?;
        while let Some((text, extra)) = queue.texts.front() {
            budget.work(1)?;
            let Some(total) = google.cloud.cached(text, budget)? else {
                let request = google.cloud.request(text, budget)?;
                google.pending = Some(queue);
                google.waiting.store(true, Ordering::Release);
                return Ok(Step::NeedsHost(request));
            };
            let count = u32::try_from(total.length()?).map_err(|_| invalid("token-count"))?;
            queue.total = queue.total.saturating_add(count).saturating_add(*extra);
            queue.texts.pop_front();
        }
        with_media(queue.total, queue.media).map(Step::Done)
    }
}
impl TokenCounter for Tokens {
    fn count(&mut self, input: TokenInput<'_>, budget: &Budget) -> Result<Step<u32>, StageError> {
        if let Some(google) = &self.google {
            if google.pending.is_some() { return Err(invalid("token-counter-busy")); }
            let mut queue = CountQueue { texts: VecDeque::new(), total: 0, media: Vec::new() };
            match input {
                TokenInput::Text(text) => queue.texts.push_back((text.copy(budget)?, 0)),
                TokenInput::Message(message) => {
                    queue.total = self.accounting.additional_tokens;
                    queue.texts.push_back((message.content.copy(budget)?, 0));
                    if let Some(name) = message.name.as_ref().filter(|name| self.accounting.use_name && name.len_units() != 0) {
                        queue.texts.push_back((name.copy(budget)?, 1));
                    }
                    queue.media = self.media(message).collect();
                }
                TokenInput::Messages(_) => return Err(invalid("token-input")),
            }
            return self.advance(queue, budget);
        }
        let message = match input {
            TokenInput::Text(text) => return self.encode(text, budget).map(Step::Done),
            TokenInput::Message(message) => message,
            TokenInput::Messages(_) => return Err(invalid("token-input")),
        };
        let mut total = self.accounting.additional_tokens.saturating_add(self.encode(&message.content, budget)?);
        if let Some(name) = message.name.as_ref().filter(|name| self.accounting.use_name && name.len_units() != 0) {
            total = total.saturating_add(self.encode(name, budget)?).saturating_add(1);
        }
        with_media(total, self.media(message)).map(Step::Done)
    }
    fn resume(&mut self, reply: HostReply, budget: &Budget) -> Result<Step<u32>, StageError> {
        let google = self.google.as_mut().ok_or_else(|| invalid("resume"))?;
        let mut queue = google.pending.take().ok_or_else(|| invalid("resume"))?;
        google.waiting.store(false, Ordering::Release);
        let (text, extra) = queue.texts.pop_front().ok_or_else(|| invalid("resume"))?;
        let count = match google.cloud.answer(&text, reply, budget) {
            Ok(Answer::Api(total)) => u32::try_from(total.length()?).map_err(|_| invalid("token-count"))?,
            Ok(Answer::Gemma) => self.encode(&text, budget)?,
            // A failed `fetch` throws out of `encode`.
            Err(StageError::Host(_)) => return Err(tokenizer_failure(&self.failure, "google_count_failed".into())),
            Err(error) => return Err(error),
        };
        queue.total = queue.total.saturating_add(count).saturating_add(extra);
        self.advance(queue, budget)
    }
}

// The machine ends the send if the owner cannot serve a yielded host request.
pub(super) fn host_refusal(request: &HostRequest) -> &'static str {
    match request {
        HostRequest::Lua { .. } => "lua",
        HostRequest::PluginHook { .. } | HostRequest::PluginTokenizer { .. } => "plugins",
        _ => "hostRequest",
    }
}

fn preparation_error(error: StageError, failure: &TokenizerFailure) -> PreparationError {
    if let Some(code) = failure.lock().unwrap_or_else(PoisonError::into_inner).take() { return PreparationError::Tokenizer(code); }
    match error {
        StageError::Unsupported(name) => PreparationError::Unsupported(name.into_owned()),
        StageError::Invalid(name) => PreparationError::Invalid(name.into_owned()),
        StageError::Limit(name) => PreparationError::Invalid(format!("limit:{name}")),
        StageError::Cancelled => PreparationError::Invalid("cancelled".into()),
        _ => PreparationError::Invalid("stage".into()),
    }
}

fn evaluation(snapshot: &PreparationSnapshot) -> Result<(Budget, Evaluation), PreparationError> {
    let capture = || -> Result<(Budget, Evaluation), StageError> {
        let budget = Budget::new(PREPARATION_LIMITS, Arc::new(AtomicBool::new(false)))?;
        let evaluation = evaluation_with_budget(snapshot, &budget)?;
        Ok((budget, evaluation))
    };
    capture().map_err(|error| preparation_error(error, &TokenizerFailure::default()))
}

fn evaluation_with_budget(snapshot: &PreparationSnapshot, budget: &Budget) -> Result<Evaluation, StageError> {
    Evaluation::capture(prompt_input(snapshot, budget)?, budget)
}

// A selected Lua module runs the edit batch even without a registered callback.
pub(super) fn has_output_listener(snapshot: &PreparationSnapshot, evaluation: &Evaluation) -> bool {
    !evaluation.module_lua.as_slice().is_empty() || super::lua_admission::has_output_listener(&snapshot.history.character)
}

fn admit_module_output(snapshot: &PreparationSnapshot, evaluation: &Evaluation, streaming: bool)
    -> Result<(), PreparationError> {
    super::lua_admission::screen_selected_modules(&snapshot.history, evaluation.module_lua.as_slice(),
        snapshot.mode.is_ordinary(), needs_live_display(snapshot, streaming))
}

fn admit_module_start(snapshot: &PreparationSnapshot, db: &Value, evaluation: &Evaluation, streaming: bool)
    -> Result<(), PreparationError> {
    if evaluation.module_start && !snapshot.mode.is_ordinary() { return Err(unsupported("modules")); }
    if super::igp::enabled(db) && super::request_triggers::active(snapshot, evaluation) { return Err(unsupported("triggers")); }
    admit_module_output(snapshot, evaluation, streaming)?;
    super::lua_admission::screen_module_manual_targets(&snapshot.history, evaluation.module_lua.as_slice(),
        evaluation.module_manual_targets.as_slice())
}

enum OutputScope { Preflight, EditOnly, Response }

/// Returns the current selection and whether its declarative output triggers need the page.
pub(super) fn admit_response(snapshot: &PreparationSnapshot, issued: &PreparationSnapshot) -> Result<(Evaluation, bool), StageError> {
    admit_response_for(snapshot, issued, OutputScope::Response)
}

// A display preview runs edit scripts. Only a listener sampled at dispatch can join this pass.
pub(super) fn admit_stream_preview(snapshot: &PreparationSnapshot, issued: &PreparationSnapshot, lua_edit_output: bool,
    page: bool, embedding: bool, cache: bool) -> Result<Evaluation, StageError> {
    let (evaluation, _) = admit_response_for(snapshot, issued, OutputScope::EditOnly)?;
    let lua = if lua_edit_output && has_output_listener(snapshot, &evaluation) {
        super::lua_admission::edit_interactions(&snapshot.history.character, evaluation.module_lua.as_slice())
    } else { Default::default() };
    check_output_hosts(snapshot, &evaluation, false, lua, page, embedding, cache)?;
    Ok(evaluation)
}

fn admit_response_for(snapshot: &PreparationSnapshot, issued: &PreparationSnapshot, scope: OutputScope)
    -> Result<(Evaluation, bool), StageError> {
    let check = || -> Result<(Evaluation, bool), PreparationError> {
        let db = effective_settings(snapshot)?;
        let chara = &snapshot.history.character;
        let streaming = snapshot.streaming.unwrap_or_else(|| issued.requested_streaming());
        // Revalidate response hosts and effects only.
        if active_triggers(&chara["triggerscript"], false) { return Err(unsupported("triggers")); }
        super::lua_admission::screen_output(chara, streaming)?;
        if super::lua_admission::has_output_listener(chara) || super::lua_admission::has_output_trigger(chara) {
            super::lua_admission::screen_history(&snapshot.history)?;
            super::lua_admission::require_thread(chara, false)?;
        }
        plugin_participation(&db, snapshot.host.as_ref(), false, false)?;
        admit_view_screen(snapshot)?;
        admit_response_prompts(snapshot, Some(issued))?;
        let (budget, mut evaluation) = evaluation(snapshot)?;
        admit_module_output(snapshot, &evaluation, streaming)?;
        if !evaluation.module_lua.as_slice().is_empty() { super::lua_admission::require_thread(chara, true)?; }
        let (trigger_page, tokenize, _) = admit_output_scripts(snapshot, &db, &mut evaluation, &budget, scope)?;
        if tokenize { evaluation.output_tokens = Some(script_counter(snapshot, &budget)?); }
        Ok((evaluation, trigger_page))
    };
    check().map_err(output_script_error)
}

fn admit_lua_hosts(snapshot: &PreparationSnapshot, db: &Value, lua: &super::lua_admission::Interactions, page: bool)
    -> Result<bool, StageError> {
    if let Some(name) = lua.page.filter(|_| !page) {
        return Err(StageError::Unsupported(format!("lua-host:{name}").into()));
    }
    Ok(lua.similarity && super::trigger_similarity::model(snapshot, db)? == super::trigger_similarity::Model::Local)
}

// A script adopted after the request may require a port the original send did not retain.
pub(super) fn admit_output_hosts(snapshot: &PreparationSnapshot, evaluation: &Evaluation, trigger_page: bool,
    page: bool, embedding: bool, cache: bool) -> Result<(), StageError> {
    let lua = super::lua_admission::output_interactions(&snapshot.history.character, evaluation.module_lua.as_slice());
    check_output_hosts(snapshot, evaluation, trigger_page, lua, page, embedding, cache)
}

fn check_output_hosts(snapshot: &PreparationSnapshot, evaluation: &Evaluation, trigger_page: bool,
    lua: super::lua_admission::Interactions, page: bool, embedding: bool, cache: bool) -> Result<(), StageError> {
    let page = page && page_calls(snapshot);
    if !page && inline_image(&snapshot.history.character) { return Err(StageError::Unsupported("inlayViewScreen".into())); }
    if trigger_page && !page { return Err(StageError::Unsupported("triggers".into())); }
    if admit_lua_hosts(snapshot, &snapshot.root, &lua, page)? && !embedding {
        return Err(StageError::Unsupported("memory-local-embedding".into()));
    }
    if lua.similarity && !cache { return Err(StageError::Unsupported("lua-host:similarity".into())); }
    if evaluation.dynamic_assets {
        if super::trigger_similarity::model(snapshot, &snapshot.root)? == super::trigger_similarity::Model::Local && !embedding {
            return Err(StageError::Unsupported("memory-local-embedding".into()));
        }
        if !cache { return Err(StageError::Unsupported("regex.dynamicAssets".into())); }
    }
    // A reachable v2Tokenize already validated the same local counter against the refreshed settings.
    if lua.tokens && evaluation.output_tokens.is_none() {
        let budget = Budget::new(PREPARATION_LIMITS, Arc::default())?;
        lua_counter(snapshot, &budget).map_err(output_script_error)?;
    }
    Ok(())
}

fn output_script_error(error: PreparationError) -> StageError {
    match error {
        PreparationError::Unsupported(name) => StageError::Unsupported(Cow::Owned(name)),
        PreparationError::Invalid(name) => StageError::Invalid(Cow::Owned(name)),
        _ => invalid("output-scripts"),
    }
}

pub(super) fn output_scripts(snapshot: &PreparationSnapshot, evaluation: &Evaluation, budget: &Budget, draws: &Draws)
    -> Result<RouteScripts, StageError> {
    let text = super::cbs::processor(&evaluation.input, budget, draws, snapshot.host.as_ref())?;
    output_scripts_with_text(snapshot, evaluation, budget, text)
}

pub(super) fn output_scripts_with_runtime(snapshot: &PreparationSnapshot, evaluation: &Evaluation, budget: &Budget, runtime: &super::rng::RunEntropy)
    -> Result<RouteScripts, StageError> {
    let text = super::cbs::processor_with_runtime(&evaluation.input, budget, runtime.rng.clone(), runtime.clock.clone(), snapshot.host.as_ref())?;
    output_scripts_with_text(snapshot, evaluation, budget, text)
}

pub(super) fn output_scripts_with_text(snapshot: &PreparationSnapshot, evaluation: &Evaluation, budget: &Budget, text: Box<dyn TextProcessor + Send>)
    -> Result<RouteScripts, StageError> {
    let db = effective_settings(snapshot).map_err(output_script_error)?;
    let scripts = edit_output_scripts(snapshot, &db).map_err(output_script_error)?;
    let text = SharedText::new(text);
    let scripts = super::scripts::with_modules(snapshot, &scripts, &evaluation.modules, "editoutput", budget)?;
    RouteScripts::new(&scripts, &evaluation.input.character, text, budget)
}

// The selected output scripts can require a page, a local token counter and stored record guards.
fn admit_output_scripts(snapshot: &PreparationSnapshot, db: &Value, evaluation: &mut Evaluation, budget: &Budget, scope: OutputScope)
    -> Result<(bool, bool, Vec<RecordUnit>), PreparationError> {
    let chara = &snapshot.history.character;
    let mut run = || -> Result<(bool, bool, Vec<&'static str>), StageError> {
        // processScriptFull returns early only if the list is empty before filtering by mode.
        evaluation.dynamic_assets = truth(&db["dynamicAssets"]) && matches!(chara["type"].as_str(), Some("simple" | "character"))
            && !array(&chara["additionalAssets"]).is_empty()
            && super::scripts::has_scripts(snapshot, db, &evaluation.modules, budget)?;
        if snapshot.mode.is_continue() {
            if let Some(row) = snapshot.history.messages.last() {
                admit_continue_base(snapshot, &evaluation.input, row, budget)?;
            }
        }
        let has_module_lua = !evaluation.module_lua.as_slice().is_empty();
        let modules = (has_module_lua || evaluation.module_output).then_some(&evaluation.modules);
        let requirements = if !matches!(scope, OutputScope::EditOnly) && (modules.is_some() || super::triggers::has_card_output(chara)) {
            let lua = has_module_lua || super::lua_admission::has_output_trigger(chara);
            super::triggers::BufferedOutput::admit_selected(&evaluation.input, modules, snapshot.host.as_ref(), lua, budget)?
        } else { (false, false, Vec::new()) };
        let mut scripts = output_scripts(snapshot, evaluation, budget, &Draws::Fresh)?;
        let admit_pattern = |pattern: &[u16]| {
            super::cbs::admit_output_source(&evaluation.input, snapshot.host.as_ref(), pattern, budget)
        };
        let admit_replacement = |replacement: &[u16]| {
            super::cbs::admit_output_replacement(&evaluation.input, snapshot.host.as_ref(), replacement, budget)
        };
        let total = snapshot.history.total() as i64;
        scripts.admit_output(total, budget, admit_pattern, admit_replacement)?;
        if snapshot.mode.is_continue() { scripts.admit_output(total - 1, budget, admit_pattern, admit_replacement)?; }
        Ok(requirements)
    };
    let (trigger_page, tokenize, fields) = run().map_err(|error| preparation_error(error, &TokenizerFailure::default()))?;
    // The Google result count runs after output triggers. It cannot resume a trigger waiting for a count.
    if tokenize && profile::google_count(snapshot, db, budget)?.is_some() {
        // On reload the missing local counter must not discard a paid reply.
        let reason = if matches!(scope, OutputScope::Response) { "tokenizer" } else { "triggers" };
        return Err(unsupported(reason));
    }
    if matches!(scope, OutputScope::EditOnly) { return Ok((trigger_page, tokenize, Vec::new())); }
    let units = record_units(snapshot, fields.into_iter().chain(super::lua_admission::output_record_writes(chara)))?;
    if let Some(reserved) = &snapshot.record_units {
        // A changed script cannot acquire new units after reservation. A reselected persona keeps its own prompt.
        for unit in &units {
            if !reserved.contains(unit) && !(matches!(unit, RecordUnit::Persona(_))
                && reserved.iter().any(|held| matches!(held, RecordUnit::Persona(_)))) {
                return Err(unsupported("triggers"));
            }
        }
    }
    Ok((trigger_page, tokenize, units))
}

fn additional_model(snapshot: &PreparationSnapshot, db: &Value) -> Result<Option<super::trigger_similarity::Model>, StageError> {
    if !snapshot.has_additional_text() { return Ok(None); }
    super::trigger_similarity::model(snapshot, db).map(Some)
}

// The declines the prompt machine gives from the stored records, checked without running it and in the order a run
// meets them: building its stages, the records and messages it reads before its first host request, then the
// `editprocess` rules and the memory summary policy, which a run checks only where it uses them. Returns whether the
// description or start trigger uses a similarity search, whether the trigger needs the page for dialogs or model
// calls, and the record fields it can write.
fn admit_stored(snapshot: &PreparationSnapshot, db: &Value, scripts: &[&Value], evaluation: &Evaluation, preview: bool, budget: &Budget)
    -> Result<(Option<super::trigger_similarity::Model>, bool, Vec<&'static str>), PreparationError> {
    profile::snapshot_counter(snapshot, budget)?;
    let check = || -> Result<(Option<super::trigger_similarity::Model>, bool, Vec<&'static str>), StageError> {
        let (input, modules) = (&evaluation.input, &evaluation.modules);
        let trigger = super::triggers::input(input, modules, budget)?;
        super::triggers::reaches_counts(&trigger, budget)?;
        risunest_prompt::machine::admit_records(input, modules, budget)?;
        let dialogs = super::triggers::admit_start(&trigger, page_calls(snapshot), budget)?;
        let request_triggers = super::request_triggers::active(snapshot, evaluation);
        let llm_page = super::triggers::admit_llm(&trigger, snapshot, db, request_triggers, budget)?;
        if preview && llm_page { return Err(StageError::Unsupported("plugins".into())); }
        if request_triggers { super::request_triggers::admit(snapshot, input, &trigger, budget)?; }
        let records = super::triggers::record_writes(&trigger, budget)?;
        let search = super::trigger_similarity::admit(snapshot, db, &trigger, budget)?.or(additional_model(snapshot, db)?);
        let scripts = super::scripts::with_modules(snapshot, scripts, modules, "editprocess", budget)?;
        RouteScripts::admit_process(&scripts, &input.character, snapshot.history.total(), budget)?;
        super::memory::admit_summary(snapshot, db, request_triggers, budget).map(|()| (search, dialogs || llm_page, records))
    };
    check().map_err(|error| preparation_error(error, &TokenizerFailure::default()))
}

fn admit_continue_base(snapshot: &PreparationSnapshot, input: &PromptInput, row: &Value, budget: &Budget)
    -> Result<(), StageError> {
    let Some(source) = row["data"].as_str() else { return Ok(()); };
    let _charge = budget.reserve_owned(source.len().saturating_mul(2))?;
    let units = source.encode_utf16().collect::<Vec<_>>();
    if !risunest_cbs_experimental::cbs::parser::has_cbs_syntax(&units) { return Ok(()); }
    super::cbs::admit_output_source(input, snapshot.host.as_ref(), &units, budget).map_err(|error| match error {
        StageError::Unsupported(_) => StageError::Unsupported(Cow::Borrowed("continue.base")),
        error => error,
    })
}

fn qualify_continue_edits(snapshot: &PreparationSnapshot, plan: &PreparedVariablePlan) -> Result<(), PreparationError> {
    let Some(edits) = plan.messages.as_ref().filter(|_| snapshot.mode.is_continue()) else { return Ok(()); };
    let offset = snapshot.history.offset();
    // The failure still keeps the writes that removed the target.
    if edits.count() <= offset { return Err(PreparationError::Invalid("continue-empty-conversation".into())); }
    if edits.start + edits.delete_count != edits.base_count { return Ok(()); }
    let row = edits.rows.last().or_else(|| {
        edits.start.checked_sub(offset + 1).and_then(|index| snapshot.history.messages.get(index))
    }).ok_or_else(|| PreparationError::Invalid("continue-empty-conversation".into()))?;
    let (budget, evaluation) = evaluation(snapshot)?;
    admit_continue_base(snapshot, &evaluation.input, row, &budget)
        .map_err(|error| preparation_error(error, &TokenizerFailure::default()))
}

struct Machine {
    outcome: Result<PromptOutcome, PreparationError>,
    effects: Vec<Effect>,
    text: Option<SharedText>,
    bias_counter: Option<GenerationCounter>,
    schema: Option<RequestSchema>,
}

/// Share the prompt's live CBS context across summaries, the main request and outer retries.
pub(super) struct RequestSchema {
    text: SharedText,
    schema: Option<Text>,
    explicit: Option<Text>,
    extract: Option<Text>,
    anthropic_extract: bool,
}

impl std::fmt::Debug for RequestSchema {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("RequestSchema").finish_non_exhaustive()
    }
}

impl RequestSchema {
    fn capture(settings: &Settings<'_>, text: &SharedText, budget: &Budget) -> Result<Option<Self>, StageError> {
        Self::capture_aux(settings, text, None, budget)
    }

    pub(super) fn capture_aux(settings: &Settings<'_>, text: &SharedText, explicit: Option<&str>, budget: &Budget)
        -> Result<Option<Self>, StageError> {
        let enabled = settings.truthy("jsonSchemaEnabled", budget)?;
        if !enabled && explicit.is_none() { return Ok(None); }
        let extract = settings.get("extractJson", budget)?;
        Ok(Some(Self {
            text: text.clone(),
            schema: settings.text("jsonSchema", budget)?,
            explicit: explicit.map(|input| Text::from_str(input, budget)).transpose()?,
            extract: extract.unwrap_or(&Ir::Undefined).stored_text(budget)?.filter(|key| key.len_units() != 0),
            anthropic_extract: enabled && extract.is_some_and(Ir::truthy),
        }))
    }

    pub(super) fn uses_variables(&self, send_schema: bool, preview: bool) -> bool {
        (!preview && self.extract.is_some())
            || (send_schema && self.explicit.is_none() && self.schema.as_ref().is_some_and(risunest_prompt::templates::json_schema::is_interface))
    }

    pub(super) fn uses_anthropic_variables(&self) -> bool { self.anthropic_extract && self.schema.is_some() }

    // Apply only committed changes. The same CBS processor retains earlier draws and preview-local writes.
    pub(super) fn refresh_variables(&mut self, previous: &Value, current: &Value, budget: &Budget) -> Result<(), StageError> {
        let mut apply = |key: &str, value: &Value| -> Result<(), StageError> {
            let Some(name) = key.strip_prefix('$') else { return Ok(()) };
            let name = Text::from_str(name, budget)?;
            let value = match value {
                Value::Array(_) | Value::Object(_) => Ir::Text(Text::from_str("", budget)?),
                _ => stored_scalar(value, budget)?,
            };
            self.text.apply(&Effect::ChatVariable { name, value }, budget)
        };
        for (key, value) in current.as_object().into_iter().flatten() {
            budget.work(key.len().saturating_add(1))?;
            if previous.get(key) != Some(value) { apply(key, value)?; }
        }
        for key in previous.as_object().into_iter().flat_map(|state| state.keys()) {
            budget.work(key.len().saturating_add(1))?;
            if current.get(key).is_none() { apply(key, &Value::Null)?; }
        }
        Ok(())
    }

    // A fallback may switch providers. Claude tests extractJson but uses jsonSchema as the extraction key.
    pub(super) fn resolve_anthropic(&mut self, budget: &Budget) -> Result<Option<Text>, StageError> {
        if !self.anthropic_extract { return Ok(None); }
        let Some(input) = &self.schema else { return Ok(None) };
        Ok(Some(self.text.process(input, &risunest_ir::stage::TextContext::default(), budget)?.text))
    }

    pub(super) fn resolve(&mut self, send_schema: bool, preview: bool, budget: &Budget)
        -> Result<(Option<Ir>, Option<Text>), StageError> {
        let context = risunest_ir::stage::TextContext::default();
        let mut render = |input: &Text| self.text.process(input, &context, budget).map(|output| output.text);
        let schema = if send_schema {
            self.explicit.as_ref().or(self.schema.as_ref()).map(|input| risunest_prompt::templates::json_schema::convert_interface_to_schema(
                input, budget, &mut render)).transpose()?
        } else { None };
        let extract = if preview { None } else { self.extract.as_ref().map(render).transpose()? };
        Ok((schema, extract))
    }
}

#[derive(Default)]
struct MachineTrace {
    failure: TokenizerFailure,
    bias_counter: Option<GenerationCounter>,
    lua_init_failed: bool,
    inlay_failed: bool,
    /// The reason for resuming with Cancelled so the machine returns its pending effects.
    host_stop: Option<PreparationError>,
    trigger_llm_failure: Option<&'static str>,
    memory_cut: super::rng::DependencyCut,
    /// Why the plugin call this core yielded last failed, and whether its message is shown.
    plugin_failure: Option<(&'static str, bool)>,
    /// Set while a counter waits on the Google count API.
    count_http: Arc<AtomicBool>,
    /// The run's CBS processor, which the request's own CBS reads after the machine finishes.
    text: Option<SharedText>,
    schema: Option<RequestSchema>,
}

impl MachineTrace {
    // A plugin hook that failed, Stop ended, or whose chain ended with something other than text.
    fn plugin_error(&self, error: &StageError) -> Option<PreparationError> {
        let (cause, message) = match (error, self.plugin_failure) {
            (StageError::Host(message), Some((cause, shown))) => (cause, shown.then(|| String::from_utf16_lossy(message))),
            (StageError::Cancelled, Some((cause, _))) => (cause, None),
            (StageError::Invalid(name), _) if name == "plugin-hook-result" => ("result", None),
            _ => return None,
        };
        Some(PreparationError::Plugin { cause: cause.into(), message })
    }

    // An init error of trigger Lua: TS throws out of `runTrigger`, and the send fails with what it stored.
    fn error(&self, error: StageError) -> PreparationError {
        if let Some(error) = self.plugin_error(&error) { return error; }
        if let (StageError::Cancelled, Some(reason)) = (&error, &self.host_stop) { return reason.clone(); }
        if let StageError::Host(message) = &error {
            if self.inlay_failed { return PreparationError::Inlay(String::from_utf16_lossy(message)); }
            if let Some(reason) = self.trigger_llm_failure { return PreparationError::TriggerLlm(reason.into()); }
        }
        match error {
            StageError::Host(_) if self.lua_init_failed => PreparationError::Invalid("trigger-error".into()),
            StageError::Host(message) if self.memory_cut.started() => PreparationError::Memory(String::from_utf16_lossy(&message)),
            StageError::Invalid(name) if name == LEGACY_QUERY_MEMO => PreparationError::Memory(LEGACY_QUERY_MEMO_DIAGNOSTIC.into()),
            StageError::Invalid(name) if name == "supa-memory-no-progress" => PreparationError::Memory(name.into_owned()),
            error => preparation_error(error, &self.failure),
        }
    }
}

pub(super) struct MachineCore {
    pub(super) image_input: bool,
    machine: PromptMachine,
    trace: MachineTrace,
    pub(super) module_lua: Arc<OwnedVec<(Text, bool)>>,
    lua_seed: Option<LuaSeed>,
}

pub(super) struct RawMachineCompletion {
    pub(super) outcome: Result<PromptOutcome, StageError>,
    pub(super) effects: Vec<Effect>,
    trace: MachineTrace,
}

pub(super) enum CoreYield {
    NeedsHost { core: MachineCore, request: HostRequest },
    Done(RawMachineCompletion),
}

impl MachineCore {
    pub(super) fn waiting_on_summary(&self) -> bool {
        self.trace.memory_cut.pending(Dependency::Summary) || self.waiting_on_hypa_v3_summary()
    }
    // The prompt machine has applied Start variable writes before yielding its model request.
    pub(super) fn auxiliary_schema(&mut self) -> Option<&mut RequestSchema> {
        self.trace.schema.as_mut()
    }
    pub(super) fn waiting_on_hypa_v3_summary(&self) -> bool { self.trace.memory_cut.pending(Dependency::HypaV3Summary) }
    pub(super) fn queued_hypa_v3(&self) -> Option<usize> { self.trace.memory_cut.queued_hypa_v3() }
    pub(super) fn waiting_on_hypa_v3_embedding(&self) -> bool { self.trace.memory_cut.pending(Dependency::HypaV3Embedding) }
    pub(super) fn waiting_on_local_embedding(&self) -> bool {
        self.trace.memory_cut.pending(Dependency::LocalEmbedding) || self.waiting_on_hypa_v3_embedding()
            || self.waiting_on_trigger_search()
    }
    pub(super) fn waiting_on_memory_http(&self) -> bool {
        self.trace.memory_cut.pending(Dependency::Summary) || self.trace.memory_cut.pending(Dependency::Embedding)
            || self.waiting_on_hypa_v3_embedding() || self.waiting_on_trigger_search()
    }
    pub(super) fn waiting_on_trigger_search(&self) -> bool { self.trace.memory_cut.pending(Dependency::TriggerSearch) }
    pub(super) fn waiting_on_count(&self) -> bool { self.trace.count_http.load(Ordering::Acquire) }

    const TRIGGER_LLM_FAILED: &'static str = "Trigger model request failed";
    pub(super) fn trigger_llm_limit(&mut self) {
        self.trace.host_stop = Some(PreparationError::TriggerLlm(Self::TRIGGER_LLM_FAILED.into()));
    }
    /// A throw ends the trigger. Only local diagnostics are safe to display, as a provider may echo the request.
    pub(super) fn served_trigger_llm(&mut self, reply: &HostReply) {
        let HostReply::Failed { message } = reply else { return; };
        self.trace.trigger_llm_failure = Some(match message.as_unicode() {
            Some("Failed to fetch") => "Failed to fetch",
            Some("Invalid URL") => "Invalid URL",
            Some("Request URL includes credentials") => "Request URL includes credentials",
            Some("Response decoding failed") => "Response decoding failed",
            Some(text) if text.starts_with("No seperate parameters found for model ") => "Please set parameters for this model",
            _ => Self::TRIGGER_LLM_FAILED,
        });
    }
    pub(super) fn seed_lua(&mut self, records: &mut super::lua_admission::LuaRecords) {
        if let Some(seed) = self.lua_seed.take() { records.set_seed(seed); }
    }
    /// Records that the owned run's Lua thread answered the request this core yielded last.
    pub(super) fn served_lua(&mut self, reply: &HostReply) {
        if matches!(reply, HostReply::Failed { .. }) { self.trace.lua_init_failed = true; }
    }
    /// Records why the plugin call this core yielded last failed; `shown` keeps the reply's message for the route.
    pub(super) fn plugin_failed(&mut self, cause: &'static str, shown: bool) {
        self.trace.plugin_failure = Some((cause, shown));
    }
    pub(super) fn inlay_stopped(&mut self) {
        self.trace.host_stop = Some(PreparationError::Invalid("inlay-stopped".into()));
    }
    pub(super) fn inlay_limit(&mut self, label: Cow<'static, str>) {
        self.trace.host_stop = Some(PreparationError::Invalid(format!("limit:{label}")));
    }
    pub(super) fn start(mut self, budget: &Budget) -> CoreYield {
        let step = self.machine.start(budget);
        self.accept(step)
    }
    pub(super) fn resume(mut self, reply: HostReply, budget: &Budget) -> CoreYield {
        self.trace.inlay_failed = matches!(reply, HostReply::Inlay(risunest_ir::stage::InlayAnswer::Failed { .. }));
        let step = self.machine.resume(reply, budget);
        self.accept(step)
    }
    fn accept(mut self, step: Result<Step<PromptOutcome>, StageError>) -> CoreYield {
        match step {
            Ok(Step::NeedsHost(request)) => CoreYield::NeedsHost { core: self, request },
            Ok(Step::Done(mut outcome)) => {
                let effects = take_outcome_effects(&mut outcome);
                CoreYield::Done(RawMachineCompletion { outcome: Ok(outcome), effects, trace: self.trace })
            }
            Err(error) => {
                let effects = self.machine.take_effects();
                CoreYield::Done(RawMachineCompletion { outcome: Err(error), effects, trace: self.trace })
            }
        }
    }
}

impl RawMachineCompletion {
    pub(super) fn diagnostic(&self) -> Option<PreparationError> {
        if let Some(error) = self.outcome.as_ref().err().and_then(|error| self.trace.plugin_error(error)) { return Some(error); }
        if self.outcome.is_err() {
            if let Some(error) = self.trace.failure.lock().unwrap_or_else(PoisonError::into_inner).as_ref() {
                return Some(PreparationError::Tokenizer(error.clone()));
            }
        }
        match &self.outcome {
            Err(StageError::Cancelled) if self.trace.host_stop.is_some() => self.trace.host_stop.clone(),
            Err(StageError::Host(message)) if self.trace.inlay_failed => Some(PreparationError::Inlay(String::from_utf16_lossy(message))),
            Err(StageError::Host(_)) if self.trace.trigger_llm_failure.is_some() =>
                Some(PreparationError::TriggerLlm(self.trace.trigger_llm_failure.unwrap().into())),
            Err(StageError::Host(_)) if self.trace.lua_init_failed => Some(PreparationError::Invalid("trigger-error".into())),
            Err(error) => Some(match error {
                StageError::Unsupported(name) => PreparationError::Unsupported(name.to_string()),
                StageError::Host(message) if self.trace.memory_cut.started() => PreparationError::Memory(String::from_utf16_lossy(message)),
                StageError::Invalid(name) if name == LEGACY_QUERY_MEMO => PreparationError::Memory(LEGACY_QUERY_MEMO_DIAGNOSTIC.into()),
                StageError::Invalid(name) if name == "supa-memory-no-progress" => PreparationError::Memory(name.to_string()),
                StageError::Invalid(name) => PreparationError::Invalid(name.to_string()),
                StageError::Limit(name) => PreparationError::Invalid(format!("limit:{name}")),
                StageError::Cancelled => PreparationError::Invalid("cancelled".into()),
                _ => PreparationError::Invalid("stage".into()),
            }),
            Ok(PromptOutcome::Failed { reason: PromptFailure::ContextLimit { .. }, .. }) => Some(PreparationError::ContextLimit),
            Ok(PromptOutcome::Failed { reason: PromptFailure::Memory(error), .. }) => Some(PreparationError::Memory(saved_text(error))),
            Ok(PromptOutcome::Failed { reason: PromptFailure::Unsupported(name), .. }) => Some(PreparationError::Unsupported(name.to_string())),
            _ => None,
        }
    }
    fn report(self) -> Machine {
        let Self { outcome, effects, mut trace } = self;
        let text = trace.text.take();
        Machine { outcome: outcome.map_err(|error| trace.error(error)), effects, text, bias_counter: trace.bias_counter,
            schema: trace.schema }
    }
    pub(super) fn finish(self, snapshot: &PreparationSnapshot, names: Names, budget: &Budget) -> PreparationAttempt {
        let stoppable_embedding_failure = self.trace.memory_cut.pending(Dependency::StoppableEmbeddingFailure)
            || matches!(&self.outcome, Err(StageError::Invalid(name)) if name == LEGACY_QUERY_MEMO);
        let machine = self.report();
        let mut variables = PreparedVariablePlan::default();
        let dynamic_assets = names.dynamic_assets;
        let result = finish_preparation(snapshot, machine, names, &mut variables, budget);
        PreparationAttempt { result, variables, #[cfg(test)] process_emotions: Vec::new(), stoppable_embedding_failure, dynamic_assets }
    }
}

/// The `ChatTokenizer` of the send with what its `tokenizeMultiModal` reads: whether the main model (`db.aiModel`,
/// with the custom flags when they are on) takes image input, and whether `gptVisionQuality` is `'low'`, which is also
/// the load default of a missing or null field.
fn chat_accounting(settings: &Settings<'_>, host: Option<&HostCapture>, budget: &Budget) -> Result<risunest_tokenizer::counter::ChatAccounting, StageError> {
    let MessageAccounting { additional_tokens, use_name } = message_accounting(settings, budget)?;
    let model = match settings.text("aiModel", budget)? { Some(model) => model, None => Text::from_str("gemini-3-flash-preview", budget)? };
    let flags = if let Some(meta) = host.and_then(HostCapture::provider).and_then(|p| p.model_for(model.as_unicode()?)) {
        super::cbs::PluginProvider::flags(meta)
    } else {
        let source = profile::ProviderSource::new(settings, &["enableCustomFlags", "customFlags", "customModels"], budget)?;
        risunest_providers::catalog::describe(&model, &source, budget).map_err(|error| match error {
            risunest_providers::openai_compatible::BuildError::Budget(error) => StageError::from(error),
            _ => StageError::Unsupported(Cow::Borrowed("model")),
        })?.flags
    };
    let low_vision_quality = match settings.get("gptVisionQuality", budget)? {
        None | Some(Ir::Null) => true,
        Some(Ir::Text(quality)) => quality.equals_ascii(b"low"),
        Some(_) => false,
    };
    Ok(risunest_tokenizer::counter::ChatAccounting { additional_tokens, use_name, low_vision_quality,
        inlay_images: flags.contains(&risunest_ir::provider::LlmFlag::HasImageInput) })
}

#[cfg(test)]
#[test]
fn the_multimodal_term_reads_the_main_model_flags_and_the_vision_quality() {
    let budget = Budget::new(PREPARATION_LIMITS, Arc::default()).unwrap();
    let read = |root: Value, preset: Value| {
        let (root, preset) = (ir_value(&root, 0, &budget).unwrap(), ir_value(&preset, 0, &budget).unwrap());
        let settings = Settings::derive(Root::new(&root).unwrap(), Some(Preset::new(&preset).unwrap()), &budget).unwrap();
        chat_accounting(&settings, None, &budget).map(|read| (read.additional_tokens, read.use_name, read.inlay_images, read.low_vision_quality))
    };
    let model = |id: &str| json!({"aiModel": id});
    // A missing or null quality reads as the load default `'low'`; any other value, text or not, is not low.
    assert_eq!(read(json!({}), model("openrouter")), Ok((3, true, true, true)));
    assert_eq!(read(json!({"gptVisionQuality": null}), model("reverse_proxy")), Ok((3, true, false, true)));
    assert_eq!(read(json!({"gptVisionQuality": "high"}), model("gpt4o")), Ok((5, false, true, false)));
    assert_eq!(read(json!({"gptVisionQuality": "auto"}), model("gpt4_turbo")), Ok((5, false, false, false)));
    assert_eq!(read(json!({"gptVisionQuality": "low"}), model("ollama-hosted")), Ok((3, true, false, true)));
    assert_eq!(read(json!({"gptVisionQuality": 1}), model("openrouter")), Ok((3, true, true, false)));
    // The custom flags replace the catalog's only when they are on.
    let flags = |id: &str, on: bool, flags: Value| json!({"aiModel": id, "enableCustomFlags": on, "customFlags": flags});
    assert_eq!(read(json!({}), flags("reverse_proxy", true, json!([6, 0]))), Ok((3, true, true, true)));
    assert_eq!(read(json!({}), flags("openrouter", true, json!([6, 8]))), Ok((3, true, false, true)));
    assert_eq!(read(json!({}), flags("reverse_proxy", false, json!([0]))), Ok((3, true, false, true)));
    assert_eq!(read(json!({}), flags("openrouter", false, json!([]))), Ok((3, true, true, true)));
    assert_eq!(read(json!({}), model("custom")), Ok((3, true, false, true)));
    assert_eq!(read(json!({}), flags("custom", true, json!([0]))), Ok((3, true, true, true)));
    // A model the catalog does not hold cannot say whether it takes images, so the send does not run.
    assert_eq!(read(json!({}), model("pluginmodel:::missing")), Err(StageError::Unsupported(Cow::Borrowed("model"))));
}

#[cfg(test)]
#[test]
fn only_output_get_tokens_needs_the_refreshed_tokenizer() {
    use super::{ollama_decode::Cancellation, owner_response::{descriptor, Response}};
    use crate::native_tokenizer::tests::with_generation_assets;
    use crate::persistent_store::generation::preparation_tests::{database, stored};

    super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let card = database(&json!({"root":{"googleClaudeTokenizing":false},"preset":{"aiModel":"custom",
        "currentPluginProvider":"first","seperateModelsForAxModels":true,"seperateModels":{"model":"ollama-hosted"}}}));
    let (_directory, mut store, mut intent) = stored(&card);
    let mut host = HostCapture::new(vec![(0, 0)], 8_640_000_000_000_000);
    host.plugins = Some(super::cbs::PluginCapture { settled: true, provider: Some(super::cbs::PluginProvider {
        name: "first".into(), registered: true, tokenizer: Some("custom".into()), tokenizer_function: false, model: None,
    }), ..Default::default() });
    intent.host = Some(host);
    let response = Response::new(store.generation_preparation_snapshot(&intent).unwrap(), "reply".into());
    let count = "return s .. getTokens(id, 'one two three'):await()";
    let failure = |name| Some(descriptor("unsupported-output", Some(name), Some("output")));
    for (model, provider, body, expected, failure) in [
        ("gemini-2.0-flash", "first", "return s .. ' edited'", "Reply edited", None),
        ("gemini-2.0-flash", "first", count, "Reply", failure("tokenizerModel")),
        ("custom", "first", count, "Reply1", None),
        ("custom", "", count, "Reply3", None),
        ("custom", "second", count, "Reply", failure("tokenizer")),
    ] {
        let mut current = store.generation_preparation_snapshot(&intent).unwrap();
        current.preset["aiModel"] = json!(model);
        current.preset["currentPluginProvider"] = json!(provider);
        let code = format!("listenEdit('editOutput', function(id, s) {body} end)");
        current.history.character["triggerscript"] = json!([{"type":"manual","comment":"","conditions":[],"effect":[{"type":"triggerlua","code":code}]}]);
        let cancel = Cancellation::new();
        let budget = Budget::new(PREPARATION_LIMITS, cancel.flag()).unwrap();
        let reply = Ir::Text(Text::from_str("Reply", &budget).unwrap());
        let Ok(result) = with_generation_assets(|_| None, || response.apply(current, 0, &reply, &budget, &cancel, 1024, None, &Default::default(),
            |_, _| unreachable!("no later listener or plugin"), |_, _, _| unreachable!("no output trigger")))
            else { panic!("no response for {body}") };
        assert_eq!(result.failure, failure, "{model}/{provider}: {body}");
        assert_eq!(result.text.as_deref(), Some(expected), "{model}/{provider}: {body}");
    }
}

// `tokenizeGoogleCloud` asks the count API for the texts only; TS adds each `tokenizeMultiModal` term after the text
// counts whatever the tokenizer, an entry of any type included.
#[cfg(test)]
#[test]
fn the_google_count_adds_the_multimodal_terms_after_the_api_counts() {
    use risunest_ir::chat::{Multimodal, MultimodalData, MultimodalKind};
    let budget = Budget::new(PREPARATION_LIMITS, Arc::default()).unwrap();
    let text = |value: &str| Text::from_str(value, &budget).unwrap();
    let cloud = GoogleCloud { internal_id: text("gemini-2.0-flash"), access_token: None,
        memo: risunest_tokenizer::counter::google::GoogleCloudMemo::new() };
    let accounting = risunest_tokenizer::counter::ChatAccounting { additional_tokens: 3, use_name: true, inlay_images: true, low_vision_quality: false };
    let mut tokens = Tokens { accounting, counter: profile::route_counter(&json!("gemini-2.0-flash"), &Value::Null, &budget).unwrap(), screen: false,
        failure: TokenizerFailure::default(), google: Some(GoogleCount { cloud: Arc::new(cloud), pending: None, waiting: Arc::default() }) };
    let entry = |kind, side: Option<f64>| Multimodal { kind, data: MultimodalData::Inline(text("data:image/png;base64,AAAA")),
        width: side, height: side, extra: Vec::new() };
    let mut message = PromptMessage::new(Role::User, text("Synthetic pictured question."));
    message.multimodals = Some(vec![entry(MultimodalKind::Image, Some(2048.0)), entry(MultimodalKind::Audio, None)]);
    // The square image clamps to 768: 3 + 2 * 2 * 2 + 85. The audio entry has no dimensions: 3 + 0 + 85.
    let expected = 3 + 7 + (3 + 8 + 85) + (3 + 85);
    let done = |step: Result<Step<u32>, StageError>| match step { Ok(Step::Done(total)) => Some(total), _ => None };
    assert!(matches!(tokens.count(TokenInput::Message(&message), &budget), Ok(Step::NeedsHost(HostRequest::Http(_)))));
    assert_eq!(done(tokens.resume(HostReply::Http { status: 200, body: br#"{"totalTokens":7}"#.to_vec() }, &budget)), Some(expected));
    // The kept answer counts the same message again without a request.
    assert_eq!(done(tokens.count(TokenInput::Message(&message), &budget)), Some(expected));
}

pub(super) fn provider_error(error: PreparationError) -> StageError {
    match error {
        PreparationError::Unsupported(name) => StageError::Unsupported(Cow::Owned(name)),
        _ => invalid("provider-profile"),
    }
}

fn build_machine(snapshot: &PreparationSnapshot, db: &Value, scripts: &[&Value], evaluation: Evaluation, budget: &Budget,
    draws: &Draws, memory: Option<Box<dyn MemoryStage + Send>>, cache: Option<(&Operation, NativeCache)>, emotions: ProcessEmotions)
    -> Result<MachineCore, RawMachineCompletion> {
    let mut trace = MachineTrace::default();
    let request_triggers = super::request_triggers::active(snapshot, &evaluation);
    let Evaluation { input, modules, module_lua, .. } = evaluation;
    let build = || -> Result<(PromptMachine, bool, Option<LuaSeed>), StageError> {
        let counter = profile::snapshot_counter(snapshot, budget).map_err(provider_error)?;
        let google = profile::google_count(snapshot, db, budget).map_err(provider_error)?.map(Arc::new);
        let preset = input.preset.as_ref().map(Preset::new).transpose()?;
        let settings = Settings::derive(Root::new(&input.root)?, preset, budget)?;
        let accounting = chat_accounting(&settings, snapshot.host.as_ref(), budget)?;
        let capture = super::lore::capture(&input, &modules, budget)?;
        let trigger = super::triggers::input(&input, &modules, budget)?;
        if request_triggers {
            // Root and module settings can change between reservation and the owned snapshot.
            super::triggers::admit_llm(&trigger, snapshot, db, true, budget)?;
            super::memory::admit_summary(snapshot, db, true, budget)?;
            super::request_triggers::admit(snapshot, &input, &trigger, budget)?;
        }
        let trigger_counts = super::triggers::reaches_counts(&trigger, budget)?;
        let screen = capture.bearing() || trigger_counts || super::memory::active(snapshot, db);
        let runtime = super::rng::RunEntropy::new(draws);
        trace.memory_cut = runtime.cut.clone();
        let text = SharedText::new(super::cbs::processor_with_runtime(&input, budget, runtime.rng.clone(), runtime.clock.clone(),
            snapshot.host.as_ref())?);
        trace.text = Some(text.clone());
        trace.schema = RequestSchema::capture(&settings, &text, budget)?;
        drop(settings);
        let lua_seed = if !module_lua.as_slice().is_empty() || super::lua_admission::has_lua(&snapshot.history.character) {
            Some(LuaSeed::capture(&input, &modules, runtime.rng.clone(), runtime.clock.clone(), snapshot.host.as_ref(), budget)?)
        } else { None };
        // The trigger evaluates CBS against its own variables, drawing from the same `Math.random()`.
        let scoped = super::cbs::scoped_processor(&input, budget, runtime.rng.clone(), runtime.clock, snapshot.host.as_ref())?;
        let entries = super::scripts::with_modules(snapshot, scripts, &modules, "editprocess", budget)?;
        let mut scripts = RouteScripts::new(&entries, &input.character, text.clone(), budget)?.with_process_hooks(snapshot.host.as_ref());
        if !entries.is_empty() { scripts.set_process_emotions(emotions); }
        let tokens = || Tokens { accounting, counter: counter.clone(), screen, failure: trace.failure.clone(),
            google: google.clone().map(|cloud| GoogleCount { cloud, pending: None, waiting: trace.count_http.clone() }) };
        let lore = super::lore::stage(capture, text.clone(), tokens(), runtime.rng.clone());
        let additional: Option<Box<dyn SimilaritySearch + Send>> = match additional_model(snapshot, db)? {
            Some(model) => Some(Box::new(super::trigger_similarity::Search::capture(db, model, runtime.cut.clone(), cache.clone(), budget)?)),
            None => None,
        };
        let search = super::trigger_similarity::stage(snapshot, db, &trigger, runtime.cut.clone(), cache.clone(), budget)?;
        let triggers = super::triggers::stage(trigger, scoped, tokens(), runtime.rng.clone(), search, page_calls(snapshot));
        let prompt_tokens = tokens();
        let memory = match memory {
            Some(stage) => stage,
            None => super::memory::stage(snapshot, db, tokens(), text.clone(), (runtime.cut, runtime.rng), cache, budget)?,
        };
        // An override changes the request format, but bias still uses the prompt tokenizer.
        trace.bias_counter = Some(counter);
        let stages = PromptStages { text: Box::new(text), scripts: Box::new(scripts), lore, triggers,
            additional, memory, tokens: Box::new(prompt_tokens) };
        Ok((PromptMachine::with_captured_modules(input, stages, PromptPolicy::Owned, modules), accounting.inlay_images, lua_seed))
    };
    match build() {
        Ok((machine, image_input, lua_seed)) => Ok(MachineCore { machine, image_input, trace, module_lua: Arc::new(module_lua), lua_seed }),
        Err(error) => Err(RawMachineCompletion { outcome: Err(error), effects: Vec::new(), trace }),
    }
}

#[cfg(test)]
pub(super) fn lower_machine(snapshot: &PreparationSnapshot, budget: &Budget, memory: Box<dyn MemoryStage + Send>)
    -> Result<MachineCore, StageError> {
    let evaluation = evaluation_with_budget(snapshot, budget)?;
    let db = effective_settings(snapshot).map_err(|_| StageError::Invalid("lower-settings".into()))?;
    let scripts = edit_process_scripts(snapshot, &db).map_err(|_| StageError::Invalid("lower-scripts".into()))?;
    build_machine(snapshot, &db, &scripts, evaluation, budget, &Draws::Fresh, Some(memory), None, ProcessEmotions::default())
        .map_err(|raw| raw.outcome.err().unwrap())
}

// The owned run on the calling thread, for the tests: Lua through the test chain's Lua thread, as the owner's dispatch
// answers it.
#[cfg(test)]
fn serve_to_completion(mut progress: CoreYield, snapshot: &PreparationSnapshot, budget: &Budget) -> RawMachineCompletion {
    let mut records = super::lua_admission::LuaRecords::preparation();
    loop {
        progress = match progress {
            CoreYield::Done(completion) => return completion,
            CoreYield::NeedsHost { mut core, request: request @ HostRequest::Lua { .. } } => {
                core.seed_lua(&mut records);
                let (reply, ran) = super::lua_admission::answer_in_test(request, snapshot, &mut records, core.module_lua.as_slice(), budget)
                    .unwrap_or_else(|error| (HostReply::Unsupported(Cow::Owned(format!("lua-host:{error:?}"))), false));
                if ran { core.served_lua(&reply); }
                core.resume(reply, budget)
            }
            CoreYield::NeedsHost { core, request } => core.resume(HostReply::Unsupported(Cow::Borrowed(host_refusal(&request))), budget),
        };
    }
}

fn take_outcome_effects(outcome: &mut PromptOutcome) -> Vec<Effect> {
    match outcome {
        PromptOutcome::Ready(output) => std::mem::take(&mut output.effects),
        PromptOutcome::Failed { effects, .. } => std::mem::take(effects),
    }
}

fn finite_metadata(value: f64, field: &'static str) -> Result<Number, PreparationError> {
    if !value.is_finite() { return Err(PreparationError::Invalid(field.into())); }
    // Keep ordinary whole counters in their existing JSON form and preserve an exact fractional value.
    let number = if value.fract() == 0.0 {
        let value = if value == 0.0 { 0.0 } else { value };
        serde_json::from_str(ryu_js::Buffer::new().format_finite(value)).ok()
    } else {
        Number::from_f64(value)
    };
    number.ok_or_else(|| PreparationError::Invalid(field.into()))
}

fn unescape_replacement(unit: u16) -> Option<&'static str> {
    match unit {
        0xe9b8 => Some("{"), 0xe9b9 => Some("}"), 0xe9ba => Some("("), 0xe9bb => Some(")"),
        0xe9bc => Some("&lt;"), 0xe9bd => Some("&gt;"), 0xe9be => Some(":"), 0xe9bf => Some(";"),
        _ => None,
    }
}

pub(super) fn unescape_text(text: &Text, budget: &Budget) -> Result<Text, risunest_ir::Error> {
    let mut output = risunest_ir::TextBuilder::new(budget)?;
    for unit in text.units() {
        if let Some(replacement) = unescape_replacement(unit) {
            for unit in replacement.encode_utf16() { output.unit(unit)?; }
        } else { output.unit(unit)?; }
    }
    output.finish()
}

// `risuUnescape`, which `requestChatData` applies after the token recheck.
pub(super) fn unescape_messages(messages: &mut [PromptMessage], budget: &Budget) -> Result<(), risunest_ir::Error> {
    for message in messages {
        if message.content.units().any(|unit| unescape_replacement(unit).is_some()) {
            message.content = unescape_text(&message.content, budget)?;
        }
    }
    Ok(())
}

fn unescape(text: &Text) -> String {
    saved_text(text).chars().map(|c| {
        match u16::try_from(c as u32).ok().and_then(unescape_replacement) {
            Some(replacement) => replacement.into(), None => c.to_string(),
        }
    }).collect()
}

pub(super) fn lower_messages(messages: &[PromptMessage], content: impl Fn(&Text) -> String) -> Vec<PreparedMessage> {
    messages.iter().map(|message| {
        let role = match message.role { Role::System => "system", Role::User => "user", Role::Assistant => "assistant", Role::Function => "function" };
        let name = message.name.as_ref().map(saved_text);
        PreparedMessage { role: role.into(), content: content(&message.content), name }
    }).collect()
}

fn prepared_turn(output: PromptOutput, variables: &PreparedVariablePlan, mut names: Names, profile: Profile, snapshot: &PreparationSnapshot,
    ollama_format: Option<risunest_providers::common::reformat::MessageFormat>, retain_bias: bool)
    -> Result<PreparedOllamaTurn, PreparationError>
{
    let before_request = snapshot.host.as_ref().is_some_and(HostCapture::has_before_request);
    if let (Some(info), Some(text)) = (&mut names.prompt_info, output.prompt_text.as_ref().and_then(stored)) {
        info["promptText"] = text;
    }
    let (messages, before_request, buffered_messages) = match profile {
        Profile::OpenAiCompatible | Profile::Anthropic | Profile::Gemini | Profile::Mistral | Profile::TextTemplate(_)
            | Profile::NovelAi | Profile::NovelList | Profile::LegacyInstruct | Profile::Echo | Profile::Cohere | Profile::Plugin => (Vec::new(), None, Some(output.messages)),
        Profile::Ollama | Profile::OllamaCloud if before_request || names.request_triggers => (Vec::new(), Some(output.messages), None),
        Profile::Ollama | Profile::OllamaCloud if ollama_format.is_some() => (Vec::new(), None, Some(output.messages)),
        Profile::Ollama | Profile::OllamaCloud => (lower_messages(&output.messages, unescape), None, Some(output.messages)),
    };
    let bias = if retain_bias { output.biases } else { Vec::new() };
    Ok(PreparedOllamaTurn { messages, before_request, buffered_messages, ollama_format, bias, bias_tokens: Default::default(),
        chat_bias: Vec::new(), deferred_chat_bias_error: None, deferred_novelai_bias_error: None, input_tokens: finite_metadata(output.input_tokens, "inputTokens")?,
        output_tokens: finite_metadata(output.output_tokens, "outputTokens")?, max_context: finite_metadata(output.max_context, "maxContext")?,
        last_memory: variables.last_memory.as_ref().map(|memory| memory.value.clone()),
        character_name: names.character_name, user_name: names.user_name, prompt_info: names.prompt_info, stop_strings: None, schema: None,
        lua_edit_output: names.lua_edit_output, request_triggers: names.request_triggers, tools: names.tools, banned: names.banned.into() })
}

// A machine refusal found after its first host request ends the run as a failed outcome; both forms refuse here.
fn refused(outcome: PromptOutcome) -> Result<PromptOutcome, PreparationError> {
    match outcome {
        PromptOutcome::Failed { reason: PromptFailure::Unsupported(name), .. } => Err(PreparationError::Unsupported(name.into_owned())),
        PromptOutcome::Failed { reason: PromptFailure::Memory(error), .. } => Err(PreparationError::Memory(saved_text(&error))),
        outcome => Ok(outcome),
    }
}

// The admission that reserves a send reads the stored records and the host capture, and runs nothing: what only a run
// reaches (CBS of host state, Lua, a memory or tokenizer outcome, a stop) belongs to the owned send.
pub(crate) fn admit_ollama(snapshot: &PreparationSnapshot) -> Result<Admission, PreparationError> {
    admit_route(snapshot, AdmissionStage::Reservation)
}

fn admit_route(snapshot: &PreparationSnapshot, stage: AdmissionStage) -> Result<Admission, PreparationError> {
    let db = effective_settings(snapshot)?;
    let targets = profile::send_targets(snapshot)?;
    let (scripts, streaming, banned) = admit(snapshot, &db, &targets, stage)?;
    let preview = matches!(stage, AdmissionStage::Preview);
    if !preview { super::emotion::admit(snapshot, &db)?; }
    if preview && !banned.is_empty() { return Err(unsupported("banCharacterset")); }
    let (budget, mut evaluation) = evaluation(snapshot)?;
    let tools = super::tool_entries::admit(snapshot, &evaluation.modules, &targets, preview, &budget)?;
    super::igp::admit(snapshot, &db, &budget)?;
    if preview && streaming && (evaluation.module_start || evaluation.module_output) {
        return Err(unsupported("modules"));
    }
    admit_module_start(snapshot, &db, &evaluation, streaming)?;
    super::lua_admission::require_thread(&snapshot.history.character, !evaluation.module_lua.as_slice().is_empty())?;
    let mut records = None;
    for target in &targets { target.capture_provider(snapshot, &mut records)?; }
    let all_streaming = targets.iter().all(|target| target.streaming);
    // Even a streamed send can prepare buffered summaries. Keep the reserved list for page edits.
    let preparation_only_bans = targets.iter().all(|target| target.streaming || target.profile == Profile::NovelList || target.multi_gen);
    let ban_characterset = array(&db["banCharacterset"]).iter().filter_map(Value::as_str).map(str::to_owned).collect();
    names(snapshot, &db, &budget)?;
    let (output_page, tokenize, output_record_units) = admit_output_scripts(snapshot, &db, &mut evaluation, &budget, OutputScope::Preflight)?;
    // Prompt and Body previews have no response to rewrite.
    let local_assets = matches!(stage, AdmissionStage::Reservation) && evaluation.dynamic_assets
        && super::trigger_similarity::model(snapshot, &db).map_err(|error| preparation_error(error, &TokenizerFailure::default()))?
            == super::trigger_similarity::Model::Local;
    let lua = super::lua_admission::interactions(&snapshot.history.character, evaluation.module_lua.as_slice(),
        evaluation.module_manual_targets.as_slice());
    if preview && lua.request { return Err(unsupported("lua-host:request")); }
    let local_lua = admit_lua_hosts(snapshot, &db, &lua, page_calls(snapshot))
        .map_err(|error| preparation_error(error, &TokenizerFailure::default()))?;
    if lua.tokens || tokenize { profile::script_tokenizer_provider(snapshot)?; }
    let igp_page = page_calls(snapshot) && super::igp::enabled(&db);
    let graphmem_page = tools.has_graphmem() && super::memory::remote_embedding(&snapshot.root).is_none();
    let (search, page_calls, records) = admit_stored(snapshot, &db, &scripts, &evaluation, preview, &budget)?;
    let local_search = search == Some(super::trigger_similarity::Model::Local);
    // A memory policy keeps its own Stop rule for the page's embedding calls.
    let local_embedding = super::memory::local_embedding(snapshot, &db)
        .or((local_search || local_lua || local_assets).then_some(LocalEmbedding::FinishOnStop));
    let local_distil_bart = super::memory::local_distil_bart(snapshot, &db);
    let summary_calls = super::memory::summary_page_calls(snapshot);
    let image_page = inline_image(&snapshot.history.character);
    let page_calls = page_calls || output_page || lua.page.is_some() || igp_page || summary_calls || image_page
        || tools.has_page() || graphmem_page;
    let mut record_units = record_units(snapshot, records.into_iter().chain(super::lua_admission::record_writes(&snapshot.history.character)))?;
    for unit in &output_record_units {
        if !record_units.contains(unit) { record_units.push(unit.clone()); }
    }
    Ok(Admission { streaming, all_streaming, local_embedding, local_distil_bart, page_calls, remote_mcp: tools.needs_mcp_page(),
        preparation_only_bans, ban_characterset, record_units, output_record_units })
}

// Reserve the selected persona, even for a chat bound to another one. A removed persona's reserved unit goes unused.
fn record_units(snapshot: &PreparationSnapshot, fields: impl Iterator<Item = &'static str>) -> Result<Vec<RecordUnit>, PreparationError> {
    let persona = selected_persona_id(&snapshot.root, &snapshot.history.conversation).or_else(|| {
        snapshot.record_units.as_ref()?.iter().find_map(|unit| match unit { RecordUnit::Persona(id) => Some(id.as_str()), _ => None })
    });
    let mut units = Vec::new();
    for field in fields {
        let unit = RecordUnit::of(field, persona).ok_or_else(|| unsupported("triggers"))?;
        if !units.contains(&unit) { units.push(unit); }
    }
    Ok(units)
}

pub(crate) fn admit_preview(snapshot: &PreparationSnapshot, _body: bool) -> Result<Admission, PreparationError> {
    admit_route(snapshot, AdmissionStage::Preview)
}

/// Whether the page that captured the host state answers page calls.
fn page_calls(snapshot: &PreparationSnapshot) -> bool {
    snapshot.host.as_ref().is_some_and(|host| host.page_calls)
}

pub(super) struct OwnedStart { pub(super) names: Names, #[cfg_attr(not(test), allow(dead_code))] pub(super) budget: Budget, pub(super) progress: CoreYield }

fn start_owned_with(snapshot: &PreparationSnapshot, draws: &Draws, cache: Option<(&Operation, NativeCache)>, emotions: ProcessEmotions,
    evaluation: impl FnOnce() -> Result<(Budget, Evaluation), PreparationError>) -> Result<OwnedStart, PreparationError> {
    let db = effective_settings(snapshot)?;
    let targets = profile::send_targets(snapshot)?;
    let (scripts, streaming, banned) = admit(snapshot, &db, &targets, AdmissionStage::Owned)?;
    let (budget, mut evaluation) = evaluation()?;
    // Previews share this preparation path without a reservation.
    let tools = super::tool_entries::admit(snapshot, &evaluation.modules, &targets, snapshot.record_units.is_none(), &budget)?;
    admit_module_start(snapshot, &db, &evaluation, streaming)?;
    let names = names(snapshot, &db, &budget)?;
    admit_output_scripts(snapshot, &db, &mut evaluation, &budget, OutputScope::Preflight)?;
    let names = Names { prompt_info: prompt_info(&evaluation, &budget)?, tools, banned,
        request_triggers: super::request_triggers::active(snapshot, &evaluation),
        lua_edit_output: has_output_listener(snapshot, &evaluation), dynamic_assets: evaluation.dynamic_assets, ..names };
    let progress = match build_machine(snapshot, &db, &scripts, evaluation, &budget, draws, None, cache, emotions) {
        Ok(core) => core.start(&budget), Err(raw) => CoreYield::Done(raw),
    };
    Ok(OwnedStart { names, budget, progress })
}

pub(super) fn start_owned(snapshot: &PreparationSnapshot, operation: &Operation, cache: Option<NativeCache>, emotions: ProcessEmotions)
    -> Result<OwnedStart, PreparationError> {
    let budget = operation.budget();
    start_owned_with(snapshot, &Draws::Fresh, cache.map(|cache| (operation, cache)), emotions, || {
        let evaluation = evaluation_with_budget(snapshot, budget).map_err(|error| preparation_error(error, &TokenizerFailure::default()))?;
        Ok((budget.clone(), evaluation))
    })
}

#[cfg(test)]
pub(crate) fn prepare_ollama_owned(snapshot: &PreparationSnapshot) -> PreparationAttempt {
    prepare_ollama_with(snapshot, &Draws::Fresh)
}

/// The owned run under `draws`, which the oracle comparisons pin.
#[cfg(test)]
pub(crate) fn prepare_ollama_with(snapshot: &PreparationSnapshot, draws: &Draws) -> PreparationAttempt {
    let emotions = ProcessEmotions::default();
    match start_owned_with(snapshot, draws, None, emotions.clone(), || evaluation(snapshot)) {
        Ok(OwnedStart { names, budget, progress }) => {
            let mut attempt = serve_to_completion(progress, snapshot, &budget).finish(snapshot, names, &budget);
            attempt.process_emotions = emotions.take();
            attempt
        }
        Err(error) => PreparationAttempt { result: Err(error), variables: PreparedVariablePlan::default(), process_emotions: Vec::new(), stoppable_embedding_failure: false, dynamic_assets: false },
    }
}

pub(super) fn uses_local_stop_strings(targets: &[SendTarget<'_>]) -> bool {
    targets.iter().any(|target| matches!(target.profile, Profile::TextTemplate(profile::TextModel::Ooba | profile::TextModel::Mancer)))
}

// `db.localStopStrings.map((v) => risuChatParser(v.replace(/\\n/g, "\n")))`, which `requestOoba` and `requestOobaLegacy`
// send in place of `getStopStrings` when the stored list is truthy, evaluated with the run's CBS.
fn local_stop_strings(snapshot: &PreparationSnapshot, targets: &[SendTarget<'_>], text: Option<SharedText>, budget: &Budget)
    -> Result<Option<Vec<Text>>, PreparationError> {
    if !uses_local_stop_strings(targets) {
        return Ok(None);
    }
    let Some(entries) = profile::local_stop_strings(snapshot, budget)? else { return Ok(None) };
    let mut text = text.ok_or_else(|| PreparationError::Invalid("localStopStrings".into()))?;
    let context = risunest_ir::stage::TextContext::default();
    entries.iter().map(|entry| text.process(entry, &context, budget).map(|output| output.text)
        .map_err(|error| preparation_error(error, &TokenizerFailure::default()))).collect::<Result<_, _>>().map(Some)
}

// Only the active provider can fail its request, after its request hooks. Budget and cancellation failures remain immediate.
fn prepare_bias<T: Default>(result: Result<T, GenerationCountError>, defer: bool)
    -> Result<(T, Option<Box<super::owner::Diagnostic>>), PreparationError> {
    let (category, field) = match result {
        Ok(value) => return Ok((value, None)),
        Err(GenerationCountError::Tokenizer(code)) if defer => ("tokenizer", code),
        Err(GenerationCountError::Stage(StageError::Invalid(name))) if defer => ("invalid", name.into_owned()),
        Err(GenerationCountError::Stage(StageError::Unsupported(name))) if defer => ("unsupported", name.into_owned()),
        Err(GenerationCountError::Tokenizer(code)) => return Err(PreparationError::Tokenizer(code)),
        Err(GenerationCountError::Stage(error)) => return Err(preparation_error(error, &TokenizerFailure::default())),
    };
    let failure = super::owner_response::descriptor(category, Some(&field), Some("request"));
    Ok((T::default(), Some(Box::new(super::owner::Diagnostic { failure, message: None, prefix: None }))))
}

fn finish_preparation(snapshot: &PreparationSnapshot, machine: Machine, names: Names, variables: &mut PreparedVariablePlan,
    budget: &Budget) -> Result<PreparedSend, PreparationError>
{
    let (plan, conversion) = preparation_variables(snapshot, &machine.effects);
    *variables = plan;
    // Preserve the original failure even when a later effect cannot be represented.
    match refused(machine.outcome?)? {
        PromptOutcome::Ready(output) => {
            conversion?;
            qualify_continue_edits(snapshot, variables)?;
            let targets = profile::send_targets(snapshot)?;
            let profile = targets[0].profile.transport(&snapshot.root);
            let stop_strings = local_stop_strings(snapshot, &targets, machine.text, budget)?;
            let format = if profile.is_ollama() {
                super::ollama_transport::message_format(snapshot, profile == Profile::OllamaCloud, budget)?
            } else { None };
            // NovelAI previews return before tokenizing bias. NovelList needs it even as a later preview target.
            let novelai = snapshot.record_units.is_some() && targets.iter().any(|target| target.profile == Profile::NovelAi);
            let retain_bias = novelai || targets.iter().any(|target| target.profile == Profile::NovelList);
            let chat = targets.iter().any(|target| target.uses_chat(snapshot));
            let mut turn = prepared_turn(output, variables, names, profile, snapshot, format, retain_bias || chat)?;
            if let Some(counter) = machine.bias_counter.filter(|_| !turn.bias.is_empty()) {
                let defer = targets.len() > 1 || turn.request_triggers || snapshot.host.as_ref().is_some_and(HostCapture::has_before_request);
                if novelai {
                    let tokens = super::novelai_transport::bias_tokens(&counter, &turn.bias, budget);
                    (turn.bias_tokens, turn.deferred_novelai_bias_error) = prepare_bias(tokens, defer)?;
                }
                if chat {
                    let tokens = risunest_providers::openai_compatible::request::resolve_logit_bias(
                        &[], &turn.bias, &mut |text| counter.model_ids(text, budget),
                        &mut |text| counter.strong_ban_ids(text, budget), budget,
                    );
                    (turn.chat_bias, turn.deferred_chat_bias_error) = prepare_bias(tokens, defer)?;
                    if !retain_bias { turn.bias = Vec::new(); }
                }
            }
            turn.stop_strings = stop_strings;
            turn.schema = machine.schema;
            Ok(PreparedSend::Turn(turn))
        }
        PromptOutcome::Failed { reason: PromptFailure::StopSending, .. } => { conversion?; Ok(PreparedSend::Stopped) }
        PromptOutcome::Failed { reason: PromptFailure::ContextLimit { .. }, .. } => Err(PreparationError::ContextLimit),
        PromptOutcome::Failed { .. } => Err(PreparationError::Invalid("outcome".into())),
    }
}

#[cfg(test)]
pub(crate) fn prepare_ollama(snapshot: &PreparationSnapshot) -> Result<PreparedOllamaTurn, PreparationError> {
    prepare_ollama_owned(snapshot).result.map(PreparedSend::turn)
}

#[cfg(test)]
pub(crate) fn openai_request_body(snapshot: &PreparationSnapshot, budget: &Budget) -> Value {
    let target = profile::send_targets(snapshot).unwrap()[0];
    let provider = target.capture_provider(snapshot, &mut None).unwrap().unwrap().provider;
    let super::owner::CompatibleProvider::OpenAiCompatible(config) = provider else { panic!("expected OpenAI-compatible provider") };
    let built = super::openai_transport::build(Vec::new(), &config, budget).unwrap();
    serde_json::from_slice(&built.spec.body).unwrap()
}

#[cfg(test)]
pub(crate) fn preparation_from_outcome(snapshot: &PreparationSnapshot, mut outcome: Result<PromptOutcome, PreparationError>,
    mut effects: Vec<Effect>) -> PreparationAttempt
{
    if let Ok(outcome) = &mut outcome { effects.extend(take_outcome_effects(outcome)); }
    let mut variables = PreparedVariablePlan::default();
    let budget = Budget::new(PREPARATION_LIMITS, Arc::new(AtomicBool::new(false))).unwrap();
    let names = names(snapshot, &effective_settings(snapshot).unwrap(), &budget).unwrap();
    let result = finish_preparation(snapshot, Machine { outcome, effects, text: None, bias_counter: None, schema: None },
        names, &mut variables, &budget);
    PreparationAttempt { result, variables, process_emotions: Vec::new(), stoppable_embedding_failure: false, dynamic_assets: false }
}

#[cfg(test)]
pub(crate) fn record_value(value: &Value, budget: &Budget) -> Result<Ir, risunest_ir::Error> { ir_value(value, 0, budget) }
