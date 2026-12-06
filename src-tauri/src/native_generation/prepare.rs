use super::cbs::{Draws, Entropy, HostCapture, Recorder};
use super::inputs::{array, effective_settings, selected_persona, truth, unsupported, LocalEmbedding, PreparationError, PreparationSnapshot};
use super::preparation_effects::{lua_preparation_variables, preparation_plan, preparation_variables, saved_text, PreparedVariablePlan};
use super::modules::Evaluation;
use super::{memory_http::Operation, rng::Dependency};
use crate::persistent_store::commands::hypa::native_cache::NativeCache;
use super::profile::{self, Profile};
use crate::native_tokenizer::{GenerationCountError, GenerationCounter};
use super::scripts::{edit_output_scripts, edit_process_scripts, RouteScripts, SharedText};
use risunest_ir::chat::{PromptMessage, Role};
use risunest_ir::stage::{
    Effect, HostReply, HostRequest, LuaMode, MemoryStage, StageError, Step, TextProcessor, TokenCounter, TokenInput,
};
use risunest_ir::{Budget, Limits, OwnedVec, Text, Value as Ir};
use risunest_memory::supa::LEGACY_QUERY_MEMO;
use risunest_prompt::accounting::{message_accounting, MessageAccounting};
use risunest_prompt::machine::{PromptFailure, PromptInput, PromptMachine, PromptOutcome, PromptOutput, PromptPolicy, PromptStages};
use risunest_records::{preset::Preset, root::Root, settings::Settings};
use serde::Serialize;
use serde_json::{json, Number, Value};
use std::borrow::Cow;
use std::collections::BTreeSet;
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
    pub(super) buffered_messages: Option<Vec<PromptMessage>>,
    pub input_tokens: Number,
    pub output_tokens: Number,
    pub max_context: Number,
    /// None keeps the old marker. A present effect deletes it or writes its JSON value.
    pub last_memory: Option<Option<Value>>,
    pub character_name: String,
    pub user_name: String,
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
    pub(super) stoppable_embedding_failure: bool,
}

/// The admission that reserves a send: the clock reading and draws later runs replay, and whether its start trigger
/// stopped the send, which the owned run must reach as well.
#[derive(Debug)]
pub(crate) struct Admission { pub entropy: Entropy, pub stops: bool, pub streaming: bool, pub local_embedding: Option<LocalEmbedding> }

// Request and streamed output triggers stay on the TS route, as does a trigger whose first
// effect is `triggercode`, which TS runs in every mode (it has no effect case for `triggercode`, so that effect does
// nothing). TS runs a trigger led by `triggerlua` in every mode too, with all its effects; one whose only effect is that
// Lua call goes to the Lua screen, which decides from its source whether the request and output runs do anything. The
// start trigger stage runs or declines the `start` triggers.
fn active_triggers(value: &Value, streaming: bool) -> bool {
    array(value).iter().any(|trigger| {
        let effects = array(&trigger["effect"]);
        match effects.first().map(|effect| effect["type"].as_str()) {
            None => false,
            Some(Some("triggercode")) => true,
            Some(Some("triggerlua")) => effects.len() > 1,
            Some(_) => trigger["type"] == "request" || (streaming && trigger["type"] == "output"),
        }
    })
}

fn plugin_participation(db: &Value, host: Option<&HostCapture>, uses_body_interceptors: bool, live_display: bool) -> Result<(), PreparationError> {
    match host.and_then(|host| host.plugins.as_ref()) {
        Some(report) if !report.settled => Err(unsupported("plugins.starting")),
        Some(report) if report.edit_process != 0 => Err(unsupported("plugins.editProcess")),
        Some(report) if report.edit_output != 0 => Err(unsupported("plugins.editOutput")),
        Some(report) if live_display && report.edit_display != 0 => Err(unsupported("plugins.editDisplay")),
        Some(report) if uses_body_interceptors && report.body_intercepters != 0 => Err(unsupported("plugins")),
        None if array(&db["plugins"]).iter().any(|plugin| truth(&plugin["enabled"]) && plugin["version"] == "3.0") =>
            Err(unsupported("plugins")),
        _ => Ok(()),
    }
}

fn admit_view_screen(chara: &Value) -> Result<(), PreparationError> {
    if matches!(chara["viewScreen"].as_str(), Some("emotion" | "imggen")) {
        if truth(&chara["inlayViewScreen"]) { return Err(unsupported("inlayViewScreen")); }
        return Err(unsupported("viewScreen"));
    }
    Ok(())
}

pub(super) fn auto_continue_settings(db: &Value) -> (f64, bool) {
    (db["autoContinueMinTokens"].as_f64().unwrap_or(0.0), truth(&db["autoContinueChat"]))
}

fn admit_response_prompts(snapshot: &PreparationSnapshot, db: &Value, issued_preset: &Value, streaming: bool)
    -> Result<(), PreparationError> {
    let (minimum, unfinished) = auto_continue_settings(db);
    if minimum > 0.0 || unfinished {
        if streaming || Profile::select(issued_preset).ok() != Some(Profile::Ollama)
            || Profile::select(&snapshot.preset).ok() != Some(Profile::Ollama) {
            return Err(if minimum > 0.0 { unsupported("autoContinueMinTokens") } else { unsupported("autoContinueChat") });
        }
        let conversation = &snapshot.history.conversation;
        let recovery = &conversation["rerollRecovery"];
        if snapshot.mode.is_ordinary() && !recovery.is_null()
            && !(super::send_mode::generating_reroll(conversation).is_some() && recovery["firstOutput"].is_null()
                && recovery["outputs"].as_object().is_some_and(serde_json::Map::is_empty)) {
            return Err(unsupported("autoContinue.reroll"));
        }
    }
    if db["igpPrompt"].as_str().is_some_and(|prompt| !prompt.is_empty()) {
        return Err(unsupported("igpPrompt"));
    }
    Ok(())
}

// The route refusals: options the prompt machine prepares but this route cannot send, and stages without a native
// runner yet. The machine refuses the inputs it does not prepare. Returns the `editprocess` scripts the send runs.
fn admit<'a>(snapshot: &'a PreparationSnapshot, db: &'a Value, allow_nullish_ids: bool) -> Result<(Vec<&'a Value>, bool), PreparationError> {
    let chara = &snapshot.history.character;
    let profile = Profile::select(&snapshot.preset)?;
    if snapshot.mode.is_continue() && profile != Profile::Ollama && !super::send_mode::compatible_continue(snapshot) {
        return Err(unsupported("sendMode.continue"));
    }
    let streaming = profile.check_streaming(snapshot.mode, &snapshot.root, snapshot.streaming)?;
    let live_display = streaming && !snapshot.streaming_display_deferred()
        && !snapshot.host.as_ref().is_some_and(|host| host.display_recovery);
    profile.admit(snapshot, db)?;
    if truth(&db["seperateModelsForAxModels"]) && truth(&db["seperateModels"]["model"]) { return Err(unsupported("modelOverride")); }
    let scripts = edit_process_scripts(snapshot, db)?;
    if active_triggers(&chara["triggerscript"], streaming) { return Err(unsupported("triggers")); }
    super::lua_admission::screen(chara)?;
    super::lua_admission::screen_output(chara, !streaming && snapshot.mode.is_ordinary())?;
    super::lua_admission::screen_history(chara, &snapshot.history.messages)?;
    plugin_participation(db, snapshot.host.as_ref(), profile.uses_body_interceptors(), live_display)?;
    if live_display { super::lua_admission::screen_live_display(chara)?; }
    super::memory::eligibility(snapshot, db)?;
    admit_view_screen(chara)?;
    if truth(&chara["escapeOutput"]) { return Err(unsupported("escapeOutput")); }
    admit_response_prompts(snapshot, db, &snapshot.preset, streaming)?;
    if truth(&db["enableCustomFlags"]) { return Err(unsupported("customFlags")); }
    if !array(&db["modelTools"]).is_empty() { return Err(unsupported("tools")); }
    if profile.is_ollama() && truth(&db["applyAdditionalParamsToAll"])
        && array(&db["additionalParams"]).iter().any(|pair| truth(&pair[0]) && truth(&pair[1])) {
        return Err(unsupported("additionalParams"));
    }
    if array(&db["fallbackModels"]["model"]).iter().any(truth) { return Err(unsupported("fallbackModels")); }
    for field in ["ttsAutoSpeech", "removeIncompleteResponse", "autoTranslate", "inlayErrorResponse"] {
        if truth(&db[field]) { return Err(unsupported(field)); }
    }
    if !array(&db["banCharacterset"]).is_empty() { return Err(unsupported("banCharacterset")); }
    let start = snapshot.history.messages.iter().rposition(|entry| entry["disabled"] == "allBefore");
    let mut ids = BTreeSet::new();
    for entry in snapshot.history.messages.iter().skip(start.map(|index| index + 1).unwrap_or(0)) {
        if !entry.is_object() || entry["disabled"] == true || entry["disabled"] == "allBefore" { continue; }
        let id = &entry["chatId"];
        // Nullish IDs on objects are filled before the owned run. Falsy IDs selected by the prompt need a later write.
        if !(allow_nullish_ids && id.is_null()) && (!truth(id) || id.as_str().is_some_and(|id| !ids.insert(id))) {
            return Err(unsupported("messageIdNormalization"));
        }
        if entry["role"] == "char" && truth(&entry["saying"]) && entry["saying"] != chara["chaId"] {
            return Err(unsupported("historySpeakerLookup"));
        }
    }
    Ok((scripts, streaming))
}

pub(super) struct Names { pub(super) character_name: String, pub(super) user_name: String }

// The greeting index after `characterFormatUpdate`, which sets `chat.fmIndex ??= cha.firstMsgIndex ?? -1`.
fn greeting_index(snapshot: &PreparationSnapshot) -> Value {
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
    Ok(Names { character_name, user_name })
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

// The stored records as the machine reads them, the conversation with its complete `message` array. A row with a
// nullish ID carries a placeholder: admission reads the history before `generation_ensure_history_ids` stores those
// IDs, and preparation refuses such a row inside the prompt (`admit`), so a placeholder never reaches a sent prompt.
pub(super) fn prompt_input(snapshot: &PreparationSnapshot, budget: &Budget) -> Result<PromptInput, risunest_ir::Error> {
    let mut messages = OwnedVec::new(budget)?;
    for (index, entry) in snapshot.history.messages.iter().enumerate() {
        let mut message = ir_value(entry, 2, budget)?;
        if entry.is_object() && entry["chatId"].is_null() {
            message.define(Text::from_str("chatId", budget)?, Ir::Text(Text::from_str(&format!("admission-{index}"), budget)?), budget)?;
        }
        messages.push(message)?;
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
    let mut root = ir_value(&snapshot.root, 0, budget)?;
    if snapshot.root["supaModelType"].is_null() {
        root.define(Text::from_str("supaModelType", budget)?, Ir::Text(Text::from_str("none", budget)?), budget)?;
    }
    Ok(PromptInput { root, preset: Some(ir_value(&snapshot.preset, 0, budget)?), character,
        conversation, history_start: snapshot.history.window.map(|window| window.start),
        history_ended_at_all_before: snapshot.history.window.is_some_and(|window| window.ended_at_all_before),
        continue_instruction: super::send_mode::compatible_continue(snapshot) })
}

fn invalid(name: &'static str) -> StageError { StageError::Invalid(Cow::Borrowed(name)) }

type TokenizerFailure = Arc<Mutex<Option<String>>>;

/// `tokenizeChat` under the profile's counter; a tokenizer error leaves its code in
/// `failure`. Probes whose lore or start trigger reads counts count exactly; other probes only screen capabilities.
/// An editRequest probe also counts exactly so Lua sees the size after history trimming.
/// Text counts have no message overhead, and supported tokenizer failures retain their production-boundary identity.
struct Tokens { accounting: MessageAccounting, counter: GenerationCounter, count: bool, screen: bool, failure: TokenizerFailure }
impl Tokens {
    fn encode(&self, text: &Text, budget: &Budget) -> Result<u32, StageError> {
        self.counter.evaluate(text, budget, self.count, self.screen).map_err(|error| match error {
            GenerationCountError::Stage(error) => error,
            GenerationCountError::Tokenizer(code) => {
                *self.failure.lock().unwrap_or_else(PoisonError::into_inner) = Some(code);
                invalid("tokenizer")
            }
        })
    }
}
impl TokenCounter for Tokens {
    fn count(&mut self, input: TokenInput<'_>, budget: &Budget) -> Result<Step<u32>, StageError> {
        let message = match input {
            TokenInput::Text(text) => return self.encode(text, budget).map(Step::Done),
            TokenInput::Message(message) => message,
            TokenInput::Messages(_) => return Err(invalid("token-input")),
        };
        let mut total = self.accounting.additional_tokens.saturating_add(self.encode(&message.content, budget)?);
        if let Some(name) = message.name.as_ref().filter(|name| self.accounting.use_name && name.len_units() != 0) {
            total = total.saturating_add(self.encode(name, budget)?).saturating_add(1);
        }
        Ok(Step::Done(if self.count { total } else { 0 }))
    }
    fn resume(&mut self, _: HostReply, _: &Budget) -> Result<Step<u32>, StageError> { Err(invalid("resume")) }
}

// The owner does not run plugin callbacks (L25) yet, nor Lua outside the start trigger and the `editRequest` listeners;
// the machine ends a send that reaches one.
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

fn admit_module_lua(snapshot: &PreparationSnapshot, evaluation: &Evaluation, streaming: bool)
    -> Result<(), PreparationError> {
    let buffered = !streaming && snapshot.mode.is_ordinary();
    super::lua_admission::screen_selected_modules(&snapshot.history.character, evaluation.module_lua.as_slice(),
        &snapshot.history.messages, buffered)
}

fn admit_module_start(snapshot: &PreparationSnapshot, evaluation: &Evaluation, streaming: bool)
    -> Result<(), PreparationError> {
    if evaluation.module_start && (streaming || !snapshot.mode.is_ordinary()) { return Err(unsupported("modules")); }
    admit_module_lua(snapshot, evaluation, streaming)?;
    super::lua_admission::screen_module_manual_targets(&snapshot.history.character, evaluation.module_lua.as_slice(),
        evaluation.module_manual_targets.as_slice(), &snapshot.history.messages)
}

pub(super) fn admit_response(snapshot: &PreparationSnapshot, issued_preset: &Value) -> Result<Evaluation, StageError> {
    let check = || -> Result<Evaluation, PreparationError> {
        let db = effective_settings(snapshot)?;
        let chara = &snapshot.history.character;
        let streaming = snapshot.streaming.unwrap_or_else(|| truth(&snapshot.root["useStreaming"]));
        // Revalidate response hosts and effects only. Prompt admission also checks the next send's statics and IDs,
        // which this response neither increments nor normalizes again.
        if active_triggers(&chara["triggerscript"], streaming) { return Err(unsupported("triggers")); }
        super::lua_admission::screen_output(chara, !streaming && snapshot.mode.is_ordinary())?;
        if super::lua_admission::has_output_listener(chara) || super::lua_admission::has_output_trigger(chara) {
            super::lua_admission::screen_history(chara, &snapshot.history.messages)?;
            super::lua_admission::require_thread(chara, false)?;
        }
        plugin_participation(&db, snapshot.host.as_ref(), false, false)?;
        admit_view_screen(chara)?;
        admit_response_prompts(snapshot, &db, issued_preset, streaming)?;
        for field in ["ttsAutoSpeech", "removeIncompleteResponse", "autoTranslate", "inlayErrorResponse", "promptInfoInsideChat"] {
            if truth(&db[field]) { return Err(unsupported(field)); }
        }
        let (budget, evaluation) = evaluation(snapshot)?;
        admit_module_lua(snapshot, &evaluation, streaming)?;
        if !evaluation.module_lua.as_slice().is_empty() { super::lua_admission::require_thread(chara, true)?; }
        admit_output_scripts(snapshot, &db, &evaluation, &budget)?;
        Ok(evaluation)
    };
    check().map_err(output_script_error)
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

fn output_scripts_with_text(snapshot: &PreparationSnapshot, evaluation: &Evaluation, budget: &Budget, text: Box<dyn TextProcessor + Send>)
    -> Result<RouteScripts, StageError> {
    let db = effective_settings(snapshot).map_err(output_script_error)?;
    let scripts = edit_output_scripts(snapshot, &db).map_err(output_script_error)?;
    let text = SharedText::new(text);
    let scripts = super::scripts::with_modules(snapshot, &scripts, &evaluation.modules, "editoutput", budget)?;
    RouteScripts::new(&scripts, &evaluation.input.character, text, budget)
}

fn admit_output_scripts(snapshot: &PreparationSnapshot, db: &Value, evaluation: &Evaluation, budget: &Budget)
    -> Result<(), PreparationError> {
    // Dynamic assets can run even when no editoutput rule matched.
    let chara = &snapshot.history.character;
    if truth(&db["dynamicAssets"]) && matches!(chara["type"].as_str(), Some("simple" | "character"))
        && !array(&chara["additionalAssets"]).is_empty() { return Err(unsupported("regex.dynamicAssets")); }
    let run = || -> Result<(), StageError> {
        if snapshot.mode.is_continue() {
            if let Some(row) = snapshot.history.messages.last() {
                admit_continue_base(snapshot, &evaluation.input, row, budget)?;
            }
        }
        let modules = (!evaluation.module_lua.as_slice().is_empty()).then_some(&evaluation.modules);
        if modules.is_some() || super::triggers::has_card_output(chara) {
            let lua = modules.is_some() || super::lua_admission::has_output_trigger(chara);
            super::triggers::BufferedOutput::admit_selected(&evaluation.input, modules, snapshot.host.as_ref(), lua, budget)?;
        }
        let mut scripts = output_scripts(snapshot, evaluation, budget, &Draws::Fresh)?;
        let admit_replacement = |replacement: &[u16]| {
            super::cbs::admit_output_replacement(&evaluation.input, snapshot.host.as_ref(), replacement, budget)
        };
        let total = snapshot.history.total() as i64;
        scripts.admit_output(total, budget, admit_replacement)?;
        if snapshot.mode.is_continue() { scripts.admit_output(total - 1, budget, admit_replacement)?; }
        Ok(())
    };
    run().map_err(|error| preparation_error(error, &TokenizerFailure::default()))
}

fn admit_continue_base(snapshot: &PreparationSnapshot, input: &PromptInput, row: &Value, budget: &Budget)
    -> Result<(), StageError> {
    let Some(source) = row["data"].as_str() else { return Ok(()); };
    let _charge = budget.reserve_owned(source.len().saturating_mul(2))?;
    let units = source.encode_utf16().collect::<Vec<_>>();
    if !risunest_cbs_experimental::cbs::parser::has_cbs_syntax(&units) { return Ok(()); }
    super::cbs::admit_output_replacement(input, snapshot.host.as_ref(), &units, budget).map_err(|error| match error {
        StageError::Unsupported(_) => StageError::Unsupported(Cow::Borrowed("continue.base")),
        error => error,
    })
}

fn qualify_continue_edits(snapshot: &PreparationSnapshot, plan: &PreparedVariablePlan, probing: bool)
    -> Result<(), PreparationError> {
    let Some(edits) = plan.messages.as_ref().filter(|_| snapshot.mode.is_continue()) else { return Ok(()); };
    let offset = snapshot.history.offset();
    if edits.count() <= offset {
        // The owned failure still keeps the writes that removed the target.
        return if probing { Ok(()) } else { Err(PreparationError::Invalid("continue-empty-conversation".into())) };
    }
    if edits.start + edits.delete_count != edits.base_count { return Ok(()); }
    let row = edits.rows.last().or_else(|| {
        edits.start.checked_sub(offset + 1).and_then(|index| snapshot.history.messages.get(index))
    }).ok_or_else(|| PreparationError::Invalid("continue-empty-conversation".into()))?;
    let (budget, evaluation) = evaluation(snapshot)?;
    admit_continue_base(snapshot, &evaluation.input, row, &budget)
        .map_err(|error| preparation_error(error, &TokenizerFailure::default()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeDisposition { Complete, Stop, RuntimeFailure, Decline }

struct Machine {
    outcome: Result<PromptOutcome, PreparationError>, effects: Vec<Effect>, probe: ProbeDisposition, exact_counts: bool,
    /// An admission's conversion of the effects its probe completed, and whether the send can store them.
    plan: Option<PreparedVariablePlan>,
    stored: Result<(), PreparationError>,
    #[cfg_attr(not(test), allow(dead_code))] lore_failure: Option<risunest_lorebook::selector::LoreFailureSite>,
    /// The host requests other than Lua the run made.
    #[cfg_attr(not(test), allow(dead_code))] host_requests: usize,
    /// Whether the run reached a start trigger's Lua call, which the owned run may answer with a stop.
    lua_reached: bool,
    /// Whether the owned run's Lua thread ran a call, after which the run may part from the path its admission took.
    lua_served: bool,
    memory_drew_after_cut: bool,
}

fn probe_disposition(outcome: &Result<PromptOutcome, StageError>, failure: &TokenizerFailure) -> ProbeDisposition {
    match outcome {
        Ok(PromptOutcome::Ready(_)) => ProbeDisposition::Complete,
        Ok(PromptOutcome::Failed { reason: PromptFailure::StopSending, .. }) => ProbeDisposition::Stop,
        Ok(PromptOutcome::Failed { reason: PromptFailure::ContextLimit { .. } | PromptFailure::Memory(_), .. }) =>
            ProbeDisposition::RuntimeFailure,
        Err(StageError::Invalid(name)) if name == "supa-memory-no-progress" || name == LEGACY_QUERY_MEMO => ProbeDisposition::RuntimeFailure,
        Err(StageError::Invalid(name)) if name == "tokenizer" && failure.lock().unwrap_or_else(PoisonError::into_inner).is_some() =>
            ProbeDisposition::RuntimeFailure,
        _ => ProbeDisposition::Decline,
    }
}

fn probe_result(machine: Machine) -> Result<Option<PromptOutput>, PreparationError> {
    match machine.probe {
        // A stopped send stores the writes its start trigger made, so they must be ones the send can store.
        ProbeDisposition::Complete => {
            machine.stored?;
            Ok(match machine.outcome { Ok(PromptOutcome::Ready(output)) => Some(output), _ => None })
        }
        ProbeDisposition::Stop | ProbeDisposition::RuntimeFailure => machine.stored.map(|_| None),
        ProbeDisposition::Decline => machine.outcome.and_then(refused).map(|_| None),
    }
}

#[derive(Default)]
struct MachineTrace {
    failure: TokenizerFailure,
    lore_failure: super::lore::LoreFailureTrace,
    exact_counts: bool,
    host_requests: usize,
    lua_triggers: usize,
    /// Shared with draws that continue fresh once Lua has run.
    lua_served: Arc<AtomicBool>,
    lua_init_failed: bool,
    memory_cut: super::rng::DependencyCut,
    pending_summary_refusal: Option<Cow<'static, str>>,
}

impl MachineTrace {
    // An init error of trigger Lua: TS throws out of `runTrigger`, and the send fails with what it stored.
    fn error(&self, error: StageError) -> PreparationError {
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
    machine: PromptMachine,
    trace: MachineTrace,
    pub(super) module_lua: Arc<OwnedVec<(Text, bool)>>,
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
    pub(super) fn waiting_on_hypa_v3_summary(&self) -> bool { self.trace.memory_cut.pending(Dependency::HypaV3Summary) }
    pub(super) fn waiting_on_hypa_v3_embedding(&self) -> bool { self.trace.memory_cut.pending(Dependency::HypaV3Embedding) }
    pub(super) fn waiting_on_local_embedding(&self) -> bool {
        self.trace.memory_cut.pending(Dependency::LocalEmbedding) || self.waiting_on_hypa_v3_embedding()
    }
    pub(super) fn waiting_on_memory_http(&self) -> bool {
        self.trace.memory_cut.pending(Dependency::Summary) || self.trace.memory_cut.pending(Dependency::Embedding)
            || self.waiting_on_hypa_v3_embedding()
    }

    /// Records that the owned run's Lua thread answered the request this core yielded last.
    pub(super) fn served_lua(&mut self, reply: &HostReply) {
        self.trace.lua_served.store(true, Ordering::Release);
        if matches!(reply, HostReply::Failed { .. }) { self.trace.lua_init_failed = true; }
    }
    pub(super) fn start(mut self, budget: &Budget) -> CoreYield {
        let step = self.machine.start(budget);
        self.accept(step)
    }
    pub(super) fn resume(mut self, reply: HostReply, budget: &Budget) -> CoreYield {
        let step = self.machine.resume(reply, budget);
        self.accept(step)
    }
    fn accept(mut self, step: Result<Step<PromptOutcome>, StageError>) -> CoreYield {
        match step {
            Ok(Step::NeedsHost(request)) => {
                match &request {
                    HostRequest::Lua { mode: LuaMode::EditRequest, .. } => {}
                    HostRequest::Lua { .. } => self.trace.lua_triggers += 1,
                    _ => self.trace.host_requests += 1,
                }
                CoreYield::NeedsHost { core: self, request }
            }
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
        if self.outcome.is_err() {
            if let Some(error) = self.trace.failure.lock().unwrap_or_else(PoisonError::into_inner).as_ref() {
                return Some(PreparationError::Tokenizer(error.clone()));
            }
        }
        match &self.outcome {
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
    fn report(self, snapshot: &PreparationSnapshot, admission: bool) -> Machine {
        let Self { outcome, mut effects, trace } = self;
        let probe = probe_disposition(&outcome, &trace.failure);
        let outcome = outcome.map_err(|error| trace.error(error));
        let (plan, stored) = match admission && probe != ProbeDisposition::Decline {
            true => { let (plan, stored) = preparation_plan(snapshot, &effects); (Some(plan), stored) }
            false => (None, Ok(())),
        };
        if admission { effects.clear(); }
        Machine { outcome, effects, probe, exact_counts: trace.exact_counts, plan, stored,
            lore_failure: trace.lore_failure.site(), host_requests: trace.host_requests, lua_reached: trace.lua_triggers > 0,
            lua_served: trace.lua_served.load(Ordering::Acquire), memory_drew_after_cut: trace.memory_cut.drew() }
    }
    pub(super) fn finish(self, snapshot: &PreparationSnapshot, names: Names) -> PreparationAttempt {
        let stoppable_embedding_failure = self.trace.memory_cut.pending(Dependency::StoppableEmbeddingFailure)
            || matches!(&self.outcome, Err(StageError::Invalid(name)) if name == LEGACY_QUERY_MEMO);
        let machine = self.report(snapshot, false);
        let mut variables = PreparedVariablePlan::default();
        let result = finish_preparation(snapshot, machine, names, &mut variables);
        PreparationAttempt { result, variables, stoppable_embedding_failure }
    }
}

fn build_machine(snapshot: &PreparationSnapshot, db: &Value, scripts: &[&Value], evaluation: Evaluation, budget: &Budget,
    admission: bool, draws: &Draws, memory: Option<Box<dyn MemoryStage + Send>>, cache: Option<(&Operation, NativeCache)>)
    -> Result<MachineCore, RawMachineCompletion> {
    let mut trace = MachineTrace { lua_served: draws.lua_served(), ..MachineTrace::default() };
    let Evaluation { input, modules, module_lua, .. } = evaluation;
    let build = || -> Result<PromptMachine, StageError> {
        let to_stage = |error| match error {
            PreparationError::Unsupported(name) => StageError::Unsupported(Cow::Owned(name)),
            _ => invalid("provider-profile"),
        };
        let counter = profile::route_counter(&snapshot.preset["aiModel"], snapshot.root["customTokenizer"].as_str(), budget).map_err(to_stage)?;
        let preset = input.preset.as_ref().map(Preset::new).transpose()?;
        let accounting = message_accounting(&Settings::derive(Root::new(&input.root)?, preset, budget)?, budget)?;
        let capture = super::lore::capture(&input, &modules, budget)?;
        let trigger = super::triggers::input(&input, &modules, budget)?;
        let trigger_counts = super::triggers::reaches_counts(&trigger, budget)?;
        // The native text-only request check and the memory policy need the same exact counts as the owned send.
        trace.exact_counts = (admission && (
            matches!(Profile::select(&snapshot.preset).map_err(to_stage)?, Profile::Anthropic | Profile::Gemini)
            || snapshot.preset["aiModel"].as_str().is_some_and(risunest_providers::catalog::is_direct_deepseek)
        )) || capture.bearing() || trigger_counts || super::memory::active(snapshot, db)
            || (admission && (!module_lua.as_slice().is_empty() || super::lua_admission::has_edit_triggers(&snapshot.history.character)));
        let runtime = super::rng::RunEntropy::new(draws, admission);
        trace.memory_cut = runtime.cut.clone();
        let text = SharedText::new(super::cbs::processor_with_runtime(&input, budget, runtime.rng.clone(), runtime.clock.clone(),
            snapshot.host.as_ref())?);
        // The trigger evaluates CBS against its own variables, drawing from the same `Math.random()`.
        let scoped = super::cbs::scoped_processor(&input, budget, runtime.rng.clone(), runtime.clock, snapshot.host.as_ref())?;
        let scripts = super::scripts::with_modules(snapshot, scripts, &modules, "editprocess", budget)?;
        let scripts = RouteScripts::new(&scripts, &input.character, text.clone(), budget)?;
        let tokens = || Tokens { accounting, counter: counter.clone(), count: !admission || trace.exact_counts, screen: admission || trace.exact_counts, failure: trace.failure.clone() };
        let lore = super::lore::stage(capture, text.clone(), tokens(), runtime.rng.clone(), trace.lore_failure.clone());
        let triggers = super::triggers::stage(trigger, scoped, tokens(), runtime.rng.clone(), admission);
        let prompt_tokens = tokens();
        let memory = match memory {
            Some(stage) => stage,
            None => {
                let (stage, pending_refusal) = super::memory::stage(snapshot, db, tokens(), text.clone(),
                    (runtime.cut, runtime.rng), cache, admission, budget)?;
                trace.pending_summary_refusal = pending_refusal;
                stage
            }
        };
        let stages = PromptStages { text: Box::new(text), scripts: Box::new(scripts), lore, triggers,
            memory, tokens: Box::new(prompt_tokens) };
        Ok(PromptMachine::with_captured_modules(input, stages, PromptPolicy::Owned, modules))
    };
    match build() {
        Ok(machine) => Ok(MachineCore { machine, trace, module_lua: Arc::new(module_lua) }),
        Err(error) => Err(RawMachineCompletion { outcome: Err(error), effects: Vec::new(), trace }),
    }
}

fn start_machine(snapshot: &PreparationSnapshot, db: &Value, scripts: &[&Value], evaluation: Evaluation, budget: &Budget,
    admission: bool, draws: &Draws, cache: Option<(&Operation, NativeCache)>) -> CoreYield {
    match build_machine(snapshot, db, scripts, evaluation, budget, admission, draws, None, cache) {
        Ok(core) => core.start(budget), Err(raw) => CoreYield::Done(raw),
    }
}

#[cfg(test)]
pub(super) fn lower_machine(snapshot: &PreparationSnapshot, budget: &Budget, memory: Box<dyn MemoryStage + Send>)
    -> Result<MachineCore, StageError> {
    let evaluation = evaluation_with_budget(snapshot, budget)?;
    let db = effective_settings(snapshot).map_err(|_| StageError::Invalid("lower-settings".into()))?;
    let scripts = edit_process_scripts(snapshot, &db).map_err(|_| StageError::Invalid("lower-scripts".into()))?;
    let draws = snapshot.entropy.as_ref().map_or(Draws::Fresh, Draws::Replay);
    build_machine(snapshot, &db, &scripts, evaluation, budget, false, &draws, Some(memory), None).map_err(|raw| raw.outcome.err().unwrap())
}

// The probe never runs Lua: it answers each Lua request neutrally and refuses every other host request.
fn probe_to_completion(mut progress: CoreYield, budget: &Budget) -> RawMachineCompletion {
    loop {
        progress = match progress {
            CoreYield::Done(completion) => return completion,
            CoreYield::NeedsHost { core, request } => {
                if matches!(request, HostRequest::Lua { mode: LuaMode::Trigger(_), .. }) {
                    if let Some(name) = core.trace.pending_summary_refusal.clone() {
                        return RawMachineCompletion { outcome: Err(StageError::Unsupported(name)), effects: Vec::new(), trace: core.trace };
                    }
                }
                let reply = super::lua_admission::neutral(&request, budget)
                    .unwrap_or_else(|| HostReply::Unsupported(Cow::Borrowed(host_refusal(&request))));
                core.resume(reply, budget)
            }
        };
    }
}

// The owned run on the calling thread, for the tests: Lua through the test chain's Lua thread, as the owner's dispatch
// answers it.
#[cfg(test)]
fn serve_to_completion(mut progress: CoreYield, snapshot: &PreparationSnapshot, budget: &Budget) -> RawMachineCompletion {
    let mut records = super::lua_admission::LuaRecords::default();
    loop {
        progress = match progress {
            CoreYield::Done(completion) => return completion,
            CoreYield::NeedsHost { mut core, request: request @ HostRequest::Lua { .. } } => {
                let (reply, ran) = super::lua_admission::answer_in_test(request, snapshot, &mut records, core.module_lua.as_slice(), budget)
                    .unwrap_or_else(|error| (HostReply::Unsupported(Cow::Owned(format!("lua-host:{error:?}"))), false));
                if ran { core.served_lua(&reply); }
                core.resume(reply, budget)
            }
            CoreYield::NeedsHost { core, request } => core.resume(HostReply::Unsupported(Cow::Borrowed(host_refusal(&request))), budget),
        };
    }
}

fn run_machine(snapshot: &PreparationSnapshot, db: &Value, scripts: &[&Value], evaluation: Evaluation, budget: &Budget,
    draws: &Draws) -> Machine {
    probe_to_completion(start_machine(snapshot, db, scripts, evaluation, budget, true, draws, None), budget).report(snapshot, true)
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

fn prepared_turn(output: PromptOutput, variables: &PreparedVariablePlan, names: Names, profile: Profile, before_request: bool)
    -> Result<PreparedOllamaTurn, PreparationError>
{
    let (messages, before_request, buffered_messages) = match profile {
        Profile::OpenAiCompatible | Profile::Anthropic | Profile::Gemini => (Vec::new(), None, Some(output.messages)),
        Profile::Ollama | Profile::OllamaCloud if before_request => (Vec::new(), Some(output.messages), None),
        Profile::Ollama | Profile::OllamaCloud => (lower_messages(&output.messages, unescape), None, None),
    };
    Ok(PreparedOllamaTurn { messages, before_request, buffered_messages, input_tokens: finite_metadata(output.input_tokens, "inputTokens")?,
        output_tokens: finite_metadata(output.output_tokens, "outputTokens")?, max_context: finite_metadata(output.max_context, "maxContext")?,
        last_memory: variables.last_memory.as_ref().map(|memory| memory.value.clone()),
        character_name: names.character_name, user_name: names.user_name })
}

// A machine refusal found after its first host request ends the run as a failed outcome; both forms refuse here.
fn refused(outcome: PromptOutcome) -> Result<PromptOutcome, PreparationError> {
    match outcome {
        PromptOutcome::Failed { reason: PromptFailure::Unsupported(name), .. } => Err(PreparationError::Unsupported(name.into_owned())),
        PromptOutcome::Failed { reason: PromptFailure::Memory(error), .. } => Err(PreparationError::Memory(saved_text(&error))),
        outcome => Ok(outcome),
    }
}

// Admission simulates one isolated run. A reached capability declines before reservation; a supported terminal
// runtime failure or a start trigger's `stopSending` belongs to the owned send. Its captured clock and shared draw tape
// replay the same path up to the first Lua call the owned run serves. A run that reaches a start trigger's Lua may stop
// where the probe's neutral reply did not.
pub(crate) fn admit_ollama(snapshot: &PreparationSnapshot) -> Result<Admission, PreparationError> {
    admit_with_probe(snapshot, |_| {})
}

fn admit_with_probe(snapshot: &PreparationSnapshot, observe: impl FnOnce(usize)) -> Result<Admission, PreparationError> {
    let db = effective_settings(snapshot)?;
    let (scripts, streaming) = admit(snapshot, &db, true)?;
    let (budget, evaluation) = evaluation(snapshot)?;
    admit_module_start(snapshot, &evaluation, streaming)?;
    super::lua_admission::require_thread(&snapshot.history.character, !evaluation.module_lua.as_slice().is_empty())?;
    let profile = Profile::select(&snapshot.preset)?;
    let config = profile.capture_provider(snapshot)?;
    names(snapshot, &db, &budget)?;
    admit_output_scripts(snapshot, &db, &evaluation, &budget)?;
    let recorder = Recorder::new();
    let draws = snapshot.entropy.as_ref().map_or(Draws::Record(&recorder), Draws::Replay);
    let machine = run_machine(snapshot, &db, &scripts, evaluation, &budget, &draws);
    observe(machine.host_requests);
    if machine.memory_drew_after_cut { return Err(unsupported("memory-draws")); }
    if !machine.lua_reached && matches!(&machine.outcome, Ok(PromptOutcome::Ready(_))) {
        if let Some(plan) = &machine.plan { qualify_continue_edits(snapshot, plan, true)?; }
    }
    let (exact_counts, stops) = (machine.exact_counts, machine.probe == ProbeDisposition::Stop || machine.lua_reached);
    let output = probe_result(machine)?;
    if let (Some(config), Some(output)) = (config, output) {
        config.dry_check(output.messages)?;
    }
    let entropy = snapshot.entropy.clone().unwrap_or_else(|| recorder.entropy());
    if !exact_counts && entropy.drew() && memory_card_repeats(snapshot, &db) { return Err(unsupported("cbs.random-draws")); }
    let local_embedding = super::memory::local_embedding(snapshot, &db);
    Ok(Admission { entropy, stops, streaming, local_embedding })
}

#[cfg(test)]
pub(crate) fn route_admission_host_requests(snapshot: &PreparationSnapshot) -> (Result<(), PreparationError>, usize) {
    let mut requests = 0;
    let result = admit_with_probe(snapshot, |count| { requests = count; });
    (result.map(|_| ()), requests)
}

// A memory card formats each memory chat the trimmed history keeps, so how often its CBS runs depends on token counts
// the admission does not take, and draws after it would not replay.
fn memory_card_repeats(snapshot: &PreparationSnapshot, db: &Value) -> bool {
    array(&db["promptTemplate"]).iter().any(|card| card["type"] == "memory" && truth(&card["innerFormat"]))
        && snapshot.history.messages.iter().any(|row| matches!(row["chatId"].as_str(), Some("supaMemory" | "hypaMemory")))
}

/// The admission's result and the host requests other than Lua its probe made.
#[cfg(test)]
pub(crate) fn admission_host_requests(snapshot: &PreparationSnapshot) -> (Result<(), PreparationError>, usize) {
    let db = match effective_settings(snapshot) { Ok(db) => db, Err(error) => return (Err(error), 0) };
    if let Err(error) = super::memory::eligibility(snapshot, &db) { return (Err(error), 0); }
    let scripts = match edit_process_scripts(snapshot, &db) { Ok(scripts) => scripts, Err(error) => return (Err(error), 0) };
    let (budget, evaluation) = match evaluation(snapshot) { Ok(capture) => capture, Err(error) => return (Err(error), 0) };
    if let Err(error) = admit_output_scripts(snapshot, &db, &evaluation, &budget) { return (Err(error), 0); }
    let recorder = Recorder::new();
    let machine = run_machine(snapshot, &db, &scripts, evaluation, &budget,
        &snapshot.entropy.as_ref().map_or(Draws::Record(&recorder), Draws::Replay));
    let requests = machine.host_requests;
    let result = if machine.memory_drew_after_cut { Err(unsupported("memory-draws")) } else { probe_result(machine).map(|_| ()) };
    (result, requests)
}

pub(super) struct OwnedStart { pub(super) names: Names, #[cfg_attr(not(test), allow(dead_code))] pub(super) budget: Budget, pub(super) progress: CoreYield }

fn start_owned_with(snapshot: &PreparationSnapshot, cache: Option<(&Operation, NativeCache)>, evaluation: impl FnOnce() -> Result<(Budget, Evaluation), PreparationError>)
    -> Result<OwnedStart, PreparationError> {
    let db = effective_settings(snapshot)?;
    let (scripts, streaming) = admit(snapshot, &db, false)?;
    let (budget, evaluation) = evaluation()?;
    admit_module_start(snapshot, &evaluation, streaming)?;
    let names = names(snapshot, &db, &budget)?;
    admit_output_scripts(snapshot, &db, &evaluation, &budget)?;
    let draws = snapshot.entropy.as_ref()
        .map_or(Draws::Fresh, |entropy| Draws::ReplayThenFresh { entropy, served: Arc::new(AtomicBool::new(false)) });
    let progress = start_machine(snapshot, &db, &scripts, evaluation, &budget, false, &draws, cache);
    Ok(OwnedStart { names, budget, progress })
}

pub(super) fn start_owned(snapshot: &PreparationSnapshot, operation: &Operation, cache: Option<NativeCache>) -> Result<OwnedStart, PreparationError> {
    let budget = operation.budget();
    start_owned_with(snapshot, cache.map(|cache| (operation, cache)), || {
        let evaluation = evaluation_with_budget(snapshot, budget).map_err(|error| preparation_error(error, &TokenizerFailure::default()))?;
        Ok((budget.clone(), evaluation))
    })
}

#[cfg(test)]
pub(crate) fn prepare_ollama_owned(snapshot: &PreparationSnapshot) -> PreparationAttempt {
    match start_owned_with(snapshot, None, || evaluation(snapshot)) {
        Ok(OwnedStart { names, budget, progress }) => serve_to_completion(progress, snapshot, &budget).finish(snapshot, names),
        Err(error) => PreparationAttempt { result: Err(error), variables: PreparedVariablePlan::default(), stoppable_embedding_failure: false },
    }
}

fn finish_preparation(snapshot: &PreparationSnapshot, machine: Machine, names: Names, variables: &mut PreparedVariablePlan)
    -> Result<PreparedSend, PreparationError>
{
    let (plan, conversion) = if machine.lua_served { lua_preparation_variables(snapshot, &machine.effects) }
        else { preparation_variables(snapshot, &machine.effects) };
    *variables = plan;
    // Preserve the original failure even when a later effect cannot be represented.
    let outcome = refused(machine.outcome?)?;
    // The send stops only where the admission that reserved it stopped; a run that parts from that admission took a
    // path it never admitted, and fails. Once Lua has run, a run the admission let stop may go on.
    let stopped = matches!(outcome, PromptOutcome::Failed { reason: PromptFailure::StopSending, .. });
    if stopped && !snapshot.admitted_stop || !stopped && snapshot.admitted_stop && !machine.lua_served {
        return Err(PreparationError::Invalid("stopSending".into()));
    }
    match outcome {
        PromptOutcome::Ready(output) => {
            conversion?;
            qualify_continue_edits(snapshot, variables, false)?;
            let before_request = snapshot.host.as_ref().is_some_and(HostCapture::has_before_request);
            let profile = Profile::select(&snapshot.preset)?;
            prepared_turn(output, variables, names, profile, before_request).map(PreparedSend::Turn)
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
pub(crate) fn preparation_from_outcome(snapshot: &PreparationSnapshot, mut outcome: Result<PromptOutcome, PreparationError>,
    mut effects: Vec<Effect>) -> PreparationAttempt
{
    if let Ok(outcome) = &mut outcome { effects.extend(take_outcome_effects(outcome)); }
    let mut variables = PreparedVariablePlan::default();
    let budget = Budget::new(PREPARATION_LIMITS, Arc::new(AtomicBool::new(false))).unwrap();
    let names = names(snapshot, &effective_settings(snapshot).unwrap(), &budget).unwrap();
    let result = finish_preparation(snapshot, Machine { outcome, effects, probe: ProbeDisposition::Decline, exact_counts: false,
        plan: None, stored: Ok(()), lore_failure: None, host_requests: 0, lua_reached: false, lua_served: false, memory_drew_after_cut: false }, names, &mut variables);
    PreparationAttempt { result, variables, stoppable_embedding_failure: false }
}

/// The variable and author note plan the admission that reserves the send converts from its probe's effects.
#[cfg(test)]
pub(crate) fn admission_variable_plan(snapshot: &PreparationSnapshot) -> Option<PreparedVariablePlan> {
    let db = effective_settings(snapshot).unwrap();
    let (scripts, _) = admit(snapshot, &db, true).unwrap();
    let (budget, evaluation) = evaluation(snapshot).unwrap();
    let recorder = Recorder::new();
    let draws = snapshot.entropy.as_ref().map_or(Draws::Record(&recorder), Draws::Replay);
    run_machine(snapshot, &db, &scripts, evaluation, &budget, &draws).plan
}

#[cfg(test)]
pub(crate) fn admission_lore_failure_site(snapshot: &PreparationSnapshot) -> Option<risunest_lorebook::selector::LoreFailureSite> {
    let db = effective_settings(snapshot).unwrap();
    let (scripts, _) = admit(snapshot, &db, true).unwrap();
    let draws = snapshot.entropy.as_ref().map_or(Draws::Fresh, Draws::Replay);
    let (budget, evaluation) = evaluation(snapshot).unwrap();
    run_machine(snapshot, &db, &scripts, evaluation, &budget, &draws).lore_failure
}

#[cfg(test)]
pub(crate) fn admission_effect_count(snapshot: &PreparationSnapshot) -> usize {
    let db = effective_settings(snapshot).unwrap();
    let (scripts, _) = admit(snapshot, &db, true).unwrap();
    let (budget, evaluation) = evaluation(snapshot).unwrap();
    run_machine(snapshot, &db, &scripts, evaluation, &budget, &Draws::Fresh).effects.len()
}

#[cfg(test)]
pub(crate) fn record_value(value: &Value, budget: &Budget) -> Result<Ir, risunest_ir::Error> { ir_value(value, 0, budget) }
