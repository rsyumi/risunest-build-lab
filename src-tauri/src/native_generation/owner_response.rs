use super::{cbs::Draws, inputs::PreparationSnapshot, modules::Evaluation, ollama_decode::Cancellation, preparation_effects::{self, PreparedVariablePlan}, prepare};
use risunest_ir::{chat::MessageRole, clock::Fixed, Budget, Error as CompatError, Limits, Text, Value};
use risunest_ir::stage::{ConversationRead, Effect, HostReply, HostRequest, LuaMode, MessageEdit, ScriptMode, StageError, Step, TextProcessor, TriggerMode};
use risunest_prompt::response::{self, OutputTriggers, PassPolicy, Reply, ResponseEffect, ResponseInput, ResponseOutcome, ResponseSettings, ResponseStage, ResponseStages};
use crate::persistent_store::generation::FailureDescriptor;
use crate::native_script::lua_thread::RequestListenerNoticeSink;
use crate::native_tokenizer::{GenerationCountError, GenerationCounter};
use super::{inputs::SendMode, operation::FollowUp, send_mode::MAX_CONTINUE_TOKENS};
use super::host_port::{HostAnswer, HostCall, HostPort};
use risunest_ir::stage::PluginHookKind;
use risunest_ir::stage::ScriptRunner;
use risunest_regex::runner::OutputLimits;
use std::sync::Arc;

// Receives the text TS speaks for a reply with Auto Speech on, and whether the reply was streamed.
pub(super) type SpeechSink = Arc<dyn Fn(String, bool) + Send + Sync>;

// Text admitted for storage. A failure means output application wrote this fallback and then rethrew.
pub(super) struct StorageText {
    /// None only for a buffered multiline reply with zero choices. An empty string still appends a row.
    pub text: Option<String>,
    pub effects: PreparedVariablePlan,
    pub failure: Option<FailureDescriptor>,
    pub follow_up: Option<FollowUp>,
    pub igp: bool,
    pub resend_chat: bool,
    /// What the route shows for a failed plugin call: the handler's message, or the text of a lost sandbox.
    pub message: Option<Vec<u16>>,
    pub emotions: Vec<String>,
    pub count: Option<super::output_count::OutputCount>,
    /// The texts of the output row's response variants, in order; empty when the stage committed none.
    pub variants: Vec<String>,
}

const MAX_EMOTIONS: usize = 5;
const MAX_EMOTION_UNITS: usize = 256;

// The `@@emo` names the WebView records in `CharEmotion`, which keeps the last five. A name past the unit bound or
// with a lone surrogate is dropped.
fn emotion_names(effects: &[ResponseEffect]) -> Vec<String> {
    let mut names: Vec<String> = effects.iter().filter_map(|effect| match effect {
        ResponseEffect::Emotion(emotion) if emotion.image.is_some() && emotion.name.len_units() <= MAX_EMOTION_UNITS =>
            char::decode_utf16(emotion.name.units()).collect::<Result<String, _>>().ok(),
        _ => None,
    }).collect();
    names.drain(..names.len().saturating_sub(MAX_EMOTIONS));
    names
}

fn follow_up(snapshot: &PreparationSnapshot, text: &Text, budget: &Budget) -> Result<Option<FollowUp>, Refusal> {
    let (minimum, unfinished) = prepare::auto_continue_settings(&snapshot.root);
    if minimum <= 0.0 && !unfinished { return Ok(None); }
    budget.work(text.len_units()).map_err(|error| compat(error, "auto-continue"))?;
    let counter = GenerationCounter::Tiktoken(risunest_tokenizer::tiktoken::Encoding::Cl100kBase);
    let tokens = counter.evaluate(text, budget, false).map_err(|error| match error {
        GenerationCountError::Stage(error) => stage_error(error),
        GenerationCountError::Tokenizer(code) => Refusal::Failed(descriptor("tokenizer", Some(&code), Some("auto-continue"))),
    })?;
    let carried = match snapshot.mode { SendMode::Continue { used_continue_tokens } => used_continue_tokens, SendMode::Ordinary => 0 };
    let Some((used_continue_tokens, unfinished)) = response::auto_continue_tokens(text, tokens, carried, minimum, unfinished)
        else { return Ok(None); };
    if used_continue_tokens > MAX_CONTINUE_TOKENS {
        return Err(Refusal::Failed(descriptor("limit", Some("continue-tokens"), Some("auto-continue"))));
    }
    Ok(Some(FollowUp::Continue { used_continue_tokens, unfinished }))
}

pub(super) enum Refusal {
    Cancelled,
    Failed(FailureDescriptor),
}

pub(super) fn descriptor(category: &str, detail: Option<&str>, stage: Option<&str>) -> FailureDescriptor {
    FailureDescriptor { category: category.into(), detail: detail.map(Into::into), stage: stage.map(Into::into), http_status: None }
}

fn compat(error: CompatError, stage: &str) -> Refusal {
    match error {
        CompatError::Cancelled => Refusal::Cancelled,
        CompatError::Limit(kind) => Refusal::Failed(descriptor("limit", Some(kind), Some(stage))),
        CompatError::Allocation => Refusal::Failed(descriptor("limit", Some("allocation"), Some(stage))),
        CompatError::Type { operation } => Refusal::Failed(descriptor("type", Some(operation), Some(stage))),
        _ => Refusal::Failed(descriptor("compat", None, Some(stage))),
    }
}

// Response CBS reads the owner's current stored context after HTTP, with the original target/preset and host
// identities. One processor takes fresh draws across its input and every replacement parse.
pub(super) struct Response {
    snapshot: PreparationSnapshot,
    message_id: String,
    output_listener_notice: Option<RequestListenerNoticeSink>,
    output_trigger_notice: Option<RequestListenerNoticeSink>,
    pub(super) lua_embedding: Option<Arc<HostPort>>,
    pub(super) lua_cache: Option<crate::persistent_store::commands::hypa::native_cache::NativeCache>,
    pub(super) lua_transport: super::ollama_transport::TransportLimits,
    #[cfg(test)]
    entropy: Option<super::cbs::Entropy>,
    #[cfg(test)]
    count_origin: Option<url::Url>,
    speech: Option<SpeechSink>,
    pub(super) user_agent: Arc<str>,
    output_limits: Arc<OutputLimits>,
}

impl Response {
    pub(super) fn new(snapshot: PreparationSnapshot, message_id: String) -> Self {
        Self { snapshot, message_id, output_listener_notice: None, output_trigger_notice: None,
            lua_embedding: None, lua_cache: None, lua_transport: super::owner::OwnerLimits::production().transport,
            #[cfg(test)] entropy: None, #[cfg(test)] count_origin: None, speech: None, user_agent: Arc::from(""), output_limits: Arc::default() }
    }

    pub(super) fn answers_page_calls(&self) -> bool {
        self.snapshot.host.as_ref().is_some_and(|host| host.page_calls)
    }

    pub(super) fn igp_primary_call(&self, hash: &str, budget: &Budget) -> Result<HostCall, Refusal> {
        Ok(HostCall::IgpPrimary { message_id: output_text(&self.message_id, budget)?, output_hash: output_text(hash, budget)? })
    }

    pub(super) fn has_edit_output(&self) -> bool {
        self.snapshot.host.as_ref().is_some_and(|host| host.has_edit_output())
    }

    pub(super) fn set_output_notices(&mut self, listener: Option<RequestListenerNoticeSink>, trigger: Option<RequestListenerNoticeSink>) {
        self.output_listener_notice = listener;
        self.output_trigger_notice = trigger;
    }

    pub(super) fn set_regex_notice(&mut self, notice: Arc<dyn Fn() + Send + Sync>) {
        self.output_limits = Arc::new(OutputLimits::new(Some(notice)));
    }

    pub(super) fn set_speech(&mut self, speech: Option<SpeechSink>) { self.speech = speech; }

    pub(super) fn refresh_host(&self, current: &mut PreparationSnapshot) -> Result<(), Refusal> {
        let previous = &self.snapshot;
        // The journal clears host values once preparation is ready; the executing owner retains that capture.
        current.host = previous.host.clone();
        // Compare GUI identities separately from the captured send override; equivalent ID/index/default forms agree.
        if previous.selected_preset_id != current.selected_preset_id {
            return Err(Refusal::Failed(descriptor("unsupported-output", Some("preset-selection-changed"), Some("output"))));
        }
        // A changed module selection/configuration cannot reuse the captured contribution proof, and response
        // processing must not rerun prompt stages to obtain one.
        let module_fields = ["modules", "enabledModules", "moduleIntergration"];
        let changed_modules = module_fields.iter().any(|field| previous.root[*field] != current.root[*field])
            || previous.preset["moduleIntergration"] != current.preset["moduleIntergration"]
            || previous.history.character["modules"] != current.history.character["modules"]
            || previous.history.conversation["modules"] != current.history.conversation["modules"];
        let embedded = |snapshot: &PreparationSnapshot| {
            let (selected, bound) = super::inputs::selected_persona(&snapshot.root, &snapshot.history.conversation);
            [selected, bound].map(|persona| persona.and_then(|value| value.get("embeddedModule")).cloned())
        };
        if changed_modules || embedded(previous) != embedded(current) {
            return Err(Refusal::Failed(descriptor("unsupported-output", Some("modules-changed"), Some("output"))));
        }

        Ok(())
    }

    #[cfg(test)]
    pub(super) fn pin_entropy(&mut self, entropy: super::cbs::Entropy) { self.entropy = Some(entropy); }
    #[cfg(test)]
    pub(super) fn set_count_origin(&mut self, origin: url::Url) { self.count_origin = Some(origin); }

    fn admit_buffered(&self, snapshot: &PreparationSnapshot, port: Option<&HostPort>) -> Result<Evaluation, StageError> {
        let evaluation = prepare::admit_response(snapshot, &self.snapshot)?;
        prepare::admit_output_hosts(snapshot, &evaluation, port.is_some_and(HostPort::page_available),
            self.lua_embedding.as_deref().is_some_and(HostPort::page_available), self.lua_cache.is_some())?;
        Ok(evaluation)
    }

    pub(super) fn apply(&self, mut snapshot: PreparationSnapshot, message_time: u64, value: &Value,
        budget: &Budget, cancel: &Cancellation, max_bytes: usize, port: Option<&HostPort>) -> Result<StorageText, Refusal> {
        self.refresh_host(&mut snapshot)?;
        let fallback = |failure| raw_fallback(&snapshot, value, failure, budget, cancel, max_bytes);
        let Value::Text(reply) = value else {
            // processOutput trims first, so non-text fails there after TS saves its coerced, trimmed text.
            return fallback(descriptor("type", Some("trim"), Some("output")));
        };
        let evaluation = match self.admit_buffered(&snapshot, port) {
            Ok(evaluation) => evaluation,
            Err(StageError::Unsupported(name)) => return fallback(descriptor("unsupported-output", Some(&name), Some("output"))),
            Err(error) => return Err(stage_error(error)),
        };
        let reply = Reply::Success(reply.copy(budget).map_err(|error| compat(error, "output"))?);
        match self.run(&snapshot, evaluation, message_time, reply, None, budget, max_bytes, Some((port, cancel)), &mut None, None) {
            Err(Refusal::Failed(failure)) if failure.category == "limit" => fallback(failure),
            result => result,
        }
    }

    /// A `multiline` result, whose texts each run as an output: the first is stored, and with two or more each becomes a
    /// response variant. TS neither escapes it nor runs the after-request replacers on it.
    pub(super) fn apply_multiline(&self, mut snapshot: PreparationSnapshot, message_time: u64, role: MessageRole, value: &Value,
        budget: &Budget, cancel: &Cancellation, max_bytes: usize, port: Option<&HostPort>,
        mut save_first: impl FnMut(&str) -> Result<(), Refusal>) -> Result<StorageText, Refusal> {
        self.refresh_host(&mut snapshot)?;
        let mut outputs = Vec::new();
        for line in value.array().ok_or_else(|| Refusal::Failed(descriptor("invalid", Some("multiline"), Some("output"))))? {
            let Value::Text(text) = line else { return Err(Refusal::Failed(descriptor("invalid", Some("multiline"), Some("output")))) };
            outputs.push((role, text.copy(budget).map_err(|error| compat(error, "output"))?));
        }
        // A failure before the first output's scripts commits that output's trimmed text, as TS does when it throws.
        let first = outputs.first().map(|(_, text)| text.copy(budget).map(Value::Text)).transpose()
            .map_err(|error| compat(error, "output"))?;
        let fallback = |failure| match &first {
            Some(first) => raw_fallback(&snapshot, first, failure, budget, cancel, max_bytes),
            None => Err(Refusal::Failed(failure)),
        };
        let evaluation = match self.admit_buffered(&snapshot, port) {
            Ok(evaluation) => evaluation,
            Err(StageError::Unsupported(name)) => return fallback(descriptor("unsupported-output", Some(&name), Some("output"))),
            Err(error) => return Err(stage_error(error)),
        };
        // A card can gain an editOutput listener during HTTP. Only a single reply can resume its edits.
        if first.is_some() && super::lua_admission::has_output_listener(&snapshot.history.character) {
            return fallback(descriptor("unsupported-output", Some("lua-output"), Some("output")));
        }
        let mut first_saved = false;
        let mut checkpoint = |text: &str| {
            save_first(text)?;
            first_saved = true;
            Ok(())
        };
        match self.run(&snapshot, evaluation, message_time, Reply::Multiline(outputs), None, budget, max_bytes,
            Some((port, cancel)), &mut None, Some(&mut checkpoint)) {
            // A later limit must not replace a processed, durable choice with its raw input.
            Err(Refusal::Failed(failure)) if failure.category == "limit" && !first_saved => fallback(failure),
            result => result,
        }
    }

    pub(super) fn apply_after_request_fallback(&self, mut snapshot: PreparationSnapshot, text: Text,
        budget: &Budget, cancel: &Cancellation, max_bytes: usize) -> Result<StorageText, Refusal> {
        self.refresh_host(&mut snapshot)?;
        let failure = descriptor("plugin", Some("result"), Some("replacer-after"));
        raw_fallback(&snapshot, &Value::Text(text), failure, budget, cancel, max_bytes)
    }

    /// A buffered reply with the send's `escapeOutput`, escaped before the after-request replacers and the stage see
    /// it; `None` when the setting is off.
    pub(super) fn escape_reply(&self, value: &Value, budget: &Budget) -> Result<Option<Value>, Refusal> {
        if !super::inputs::truth(&self.snapshot.history.character["escapeOutput"]) { return Ok(None); }
        // `risuEscape` calls `text.replace`, so a reply that is not text fails before anything is stored.
        let Value::Text(text) = value else { return Err(Refusal::Failed(descriptor("type", Some("replace"), Some("request")))) };
        response::risu_escape(text, budget).map(|text| Some(Value::Text(text))).map_err(stage_error)
    }

    pub(super) fn draws(&self) -> Draws {
        #[cfg(test)]
        if let Some(entropy) = &self.entropy { return Draws::Pinned(entropy.clone()); }
        Draws::Fresh
    }

    pub(super) fn preview(&self, mut snapshot: PreparationSnapshot, limits: Limits, cancel: &Cancellation,
        port: Option<Arc<HostPort>>) -> Result<StreamPreview, Refusal> {
        self.refresh_host(&mut snapshot)?;
        let budget = Budget::new(limits, cancel.flag()).map_err(|error| compat(error, "output"))?;
        let evaluation = prepare::admit_response(&snapshot, &self.snapshot).map_err(stage_error)?;
        let (mut text, mut scripts) = prepare::output_scripts(&snapshot, &evaluation, &budget, &self.draws())
            .map_err(stage_error)?.for_stream_preview();
        scripts.set_output_limits(self.output_limits.clone());
        let plugins = self.has_edit_output().then(|| (port, cancel.clone()));
        if plugins.is_some() { scripts.enable_plugin_output(); }
        // The appended char slot changes with each snapshot. Its preceding rows and greeting do not.
        let index = snapshot.history.total();
        let repeat_back = if scripts.needs_repeat_back(index as i64, &budget).map_err(stage_error)? {
            Some(response::preview_repeat_back_source(&evaluation.input.conversation, &evaluation.input.character, &budget)
                .map_err(stage_error)?)
        } else { None };
        let slot = Effect::Message(MessageEdit::Append { role: MessageRole::Char, data: Value::Text(output_text("", &budget)?),
            chat_id: output_text(&self.message_id, &budget)? });
        text.apply(&slot, &budget).map_err(stage_error)?;
        let remove_incomplete_response = super::inputs::truth(&snapshot.root["removeIncompleteResponse"]);
        Ok(StreamPreview { text, scripts, budget, index, repeat_back, plugins, message: None, remove_incomplete_response })
    }

    /// `shown` receives what the route shows for a failed plugin call of the run.
    pub(super) fn apply_stream(&self, mut snapshot: PreparationSnapshot, message_time: u64, value: &Value, previous: &str,
        budget: &Budget, max_bytes: usize, cancel: &Cancellation, port: Option<&HostPort>, shown: &mut Option<Vec<u16>>)
        -> Result<StorageText, Refusal> {
        self.refresh_host(&mut snapshot)?;
        let reply = match value {
            Value::Text(reply) => Reply::Streamed { cumulative: reply.copy(budget).map_err(|error| compat(error, "output"))?,
                previous: output_text(previous, budget)? },
            Value::Undefined => Reply::EmptyStream,
            _ => return Err(missing_output()),
        };
        let evaluation = prepare::admit_response(&snapshot, &self.snapshot).map_err(stage_error)?;
        self.run(&snapshot, evaluation, message_time, reply, Some(previous), budget, max_bytes, Some((port, cancel)), shown, None)
    }

    /// `plugins` is how the run reaches the WebView for the sampled `editoutput` handlers. A streamed run that fails at
    /// a plugin call leaves what the route shows for it in `shown`; a buffered run returns it with its fallback row.
    /// `previous` is set for a stream, including a stream that ended before its first snapshot.
    fn run(&self, snapshot: &PreparationSnapshot, evaluation: Evaluation, message_time: u64, reply: Reply, previous: Option<&str>,
        budget: &Budget, max_bytes: usize, plugins: Option<(Option<&HostPort>, &Cancellation)>, shown: &mut Option<Vec<u16>>,
        mut checkpoint: Option<&mut dyn FnMut(&str) -> Result<(), Refusal>>) -> Result<StorageText, Refusal> {
        let draws = self.draws();
        // Only a multiline reply adds variants; a continued row keeps the ones it already has.
        let multiline = matches!(reply, Reply::Multiline(_));
        let has_module_lua = previous.is_none() && !evaluation.module_lua.as_slice().is_empty();
        let has_output_trigger = previous.is_none() && (has_module_lua || super::triggers::has_card_output(&snapshot.history.character));
        let module_triggers = if has_module_lua {
            super::modules::copy_triggers(&evaluation.modules, budget).map_err(stage_error)?
        } else {
            Vec::new()
        };
        let (route_scripts, triggers) = if has_output_trigger {
            let runtime = super::rng::RunEntropy::new(&draws);
            let scripts = prepare::output_scripts_with_runtime(snapshot, &evaluation, budget, &runtime).map_err(stage_error)?;
            let lua = has_module_lua || super::lua_admission::has_output_trigger(&snapshot.history.character);
            let modules = has_module_lua.then_some(evaluation.modules);
            let trigger = super::triggers::BufferedOutput::capture(&evaluation.input, modules, snapshot.host.as_ref(), runtime, lua, budget)
                .map_err(stage_error)?;
            (scripts, Some(Box::new(trigger) as Box<dyn OutputTriggers + Send>))
        } else {
            (prepare::output_scripts(snapshot, &evaluation, budget, &draws).map_err(stage_error)?, None)
        };
        let module_lua = evaluation.module_lua;
        let (text, mut scripts) = route_scripts.for_response();
        scripts.set_output_limits(self.output_limits.clone());
        if previous.is_none() && (has_module_lua || super::lua_admission::has_output_listener(&snapshot.history.character)) {
            scripts.enable_lua_output();
        }
        let lua = |request, records: &mut super::lua_admission::LuaRecords, modules: &[(Text, bool)], notice| {
            let (page, cancel) = plugins.ok_or(StageError::Cancelled)?;
            let active = super::owner::OutputLua::begin(cancel);
            let services = super::lua_admission::Services { snapshot, budget, cancel, page,
                embedding: self.lua_embedding.as_deref(), cache: self.lua_cache.as_ref(), transport: self.lua_transport };
            let answer = super::lua_admission::answer(request, snapshot, records, modules, budget, notice, &mut |call| services.serve(call));
            if matches!(answer, Err(StageError::Cancelled)) && !cancel.is_cancelled() { active.lost(); }
            answer
        };
        let plugins = plugins.filter(|_| self.has_edit_output());
        if plugins.is_some() { scripts.enable_plugin_output(); }
        let mut character = evaluation.input.character;
        // A screened Lua start handler runs nothing in output mode.
        if triggers.is_none() {
            character.define(output_text("triggerscript", budget)?, Value::Undefined, budget)
                .map_err(|error| compat(error, "output"))?;
        }
        let mut conversation = evaluation.input.conversation;
        // The store tracks a reroll with the final saved row, including the output metadata added at commit.
        conversation.define(output_text("rerollRecovery", budget)?, Value::Undefined, budget)
            .map_err(|error| compat(error, "output"))?;
        let mut stage = ResponseStage::new(ResponseInput {
            character,
            conversation,
            history_start: snapshot.history.offset(),
            module_triggers,
            reply,
            continue_generation: snapshot.mode.is_continue(),
            generation_id: output_text(&self.message_id, budget)?,
            saying: output_text(snapshot.history.character["chaId"].as_str().unwrap_or_default(), budget)?,
            generation_info: Value::Undefined,
            prompt_info: Value::Undefined,
            settings: ResponseSettings {
                remove_incomplete_response: super::inputs::truth(&snapshot.root["removeIncompleteResponse"]),
                ..ResponseSettings::default()
            },
        }, ResponseStages {
            pass: PassPolicy::Defer,
            text: Box::new(text),
            scripts: Box::new(scripts),
            triggers,
            clock: Box::new(Fixed(message_time as f64)),
        });
        let mut step = stage.start(budget);
        let mut records = super::lua_admission::LuaRecords::default();
        let mut output_records = super::lua_admission::LuaRecords::default();
        let mut plugin_failure = None;
        let mut reported = 0;
        while let Ok(Step::NeedsHost(request)) = step {
            step = match request {
                HostRequest::PluginHook { kind: PluginHookKind::Script(ScriptMode::EditOutput), payload } if plugins.is_some() => {
                    let Some((port, cancel)) = plugins else { unreachable!() };
                    // TS checkpoints the first answer before a later hook can read the conversation.
                    let completed = stage.buffered_results();
                    let processed = if checkpoint.is_some() && completed.len() > reported {
                        let last = &completed[reported];
                        let text = if let Some(save) = checkpoint.as_mut().filter(|_| reported == 0) {
                            let text = bounded_text(last, budget, max_bytes, "output")?;
                            save(&text)?;
                            Some(text)
                        } else if last.utf8_accounting_len(budget).is_ok_and(|length| length <= max_bytes) {
                            Some(preparation_effects::saved_text(last))
                        } else { None };
                        if let (Some(speech), Some(text)) = (&self.speech, &text) { speech(text.clone(), false); }
                        reported = completed.len();
                        text
                    } else { None };
                    let (reply, failure) = plugin_output(payload, port, cancel, budget, processed.as_deref())?;
                    let next = stage.resume(reply, budget);
                    // The run ends at the reply it could not use, so a failed step names the plugin's cause.
                    if next.is_err() { plugin_failure = failure; }
                    next
                }
                request @ HostRequest::Lua { mode: LuaMode::Script(ScriptMode::EditOutput), .. } if previous.is_none() => {
                    let (reply, _) = lua(request, &mut records, module_lua.as_slice(), self.output_listener_notice.clone()).map_err(stage_error)?;
                    stage.resume_buffered_edit(reply, budget)
                }
                mut request @ HostRequest::Lua { mode: LuaMode::Trigger(TriggerMode::Output), .. } if previous.is_none() => {
                    drop(std::mem::take(&mut records));
                    let HostRequest::Lua { view, .. } = &mut request else { unreachable!() };
                    let response = output_records.prepare_output(snapshot, stage.conversation(), view, budget).and_then(|_| {
                        lua(request, &mut output_records, &[], self.output_trigger_notice.clone())
                    });
                    match response {
                        Ok((reply, _)) => stage.resume(reply, budget),
                        Err(error) => Err(error),
                    }
                }
                // RepeatBackSource is handled by the stage itself.
                request => stage.resume(HostReply::Unsupported(prepare::host_refusal(&request).into()), budget),
            };
        }
        let output_at = snapshot.history.messages.len().checked_sub(usize::from(snapshot.mode.is_continue())).ok_or_else(missing_output)?;
        // TS speaks each buffered result before the current-chat pass, or just the final snapshot of a stream.
        let speak = |results: &[Text]| if let Some(speech) = self.speech.as_ref() {
            for result in results {
                if result.utf8_accounting_len(budget).is_ok_and(|length| length <= max_bytes) {
                    speech(preparation_effects::saved_text(result), previous.is_some());
                }
            }
        };
        let mut message = None;
        let (output, effects, failure, follow_up, resend_chat, count) = match step {
            Ok(Step::Done(ResponseOutcome::Applied(applied))) => {
                if applied.target != response::OutputTarget::Committed {
                    let mut effects = preparation_effects::buffered_response_variables(snapshot, applied.effects)
                        .map_err(|_| Refusal::Failed(descriptor("invalid", Some("output-effects"), Some("output"))))?;
                    // The pass already includes the tail in any edited suffix. Otherwise only its existing timings
                    // can change, and only if the stage retained ownership of that tail.
                    if applied.target == response::OutputTarget::Tail && effects.messages.is_none() {
                        let tail = snapshot.history.messages.get(applied.output).ok_or_else(missing_output)?;
                        if tail.pointer("/generationInfo/stageTiming").is_some_and(serde_json::Value::is_object) {
                            effects.messages = Some(preparation_effects::PreparedMessages { base_count: snapshot.history.total(),
                                start: snapshot.history.offset() + applied.output, delete_count: 1, rows: vec![tail.clone()] });
                        }
                    }
                    return Ok(StorageText { text: None, effects, failure: None, igp: false, follow_up: None, resend_chat: applied.resend_chat, message: None,
                        emotions: Vec::new(), count: None, variants: Vec::new() });
                }
                if snapshot.mode.is_continue() && applied.deferred.as_slice().iter().any(|row| row.index == output_at) {
                    return Err(Refusal::Failed(descriptor("unsupported-output", Some("continue.base"), Some("output"))));
                }
                if previous.is_some() { speak(std::slice::from_ref(&applied.result)); }
                else { speak(&stage.buffered_results()[reported..]); }
                let (follow_up, failure) = match if previous.is_none() {
                    // TS counts its semantic result, even if a later parser or output trigger edited the stored row.
                    follow_up(snapshot, &applied.result, budget)
                } else { Ok(None) } {
                    Ok(follow_up) => (follow_up, None),
                    Err(Refusal::Failed(failure)) => (None, Some(failure)),
                    Err(Refusal::Cancelled) => return Err(Refusal::Cancelled),
                };
                let count = match failure {
                    Some(_) => Ok(None),
                    None => super::output_count::request(snapshot, applied.result, budget),
                };
                #[cfg(test)]
                let count = count.map(|count| count.map(|count| count.send_to(self.count_origin.clone())));
                let (count, failure) = match count {
                    Ok(count) => (count, failure),
                    Err(Refusal::Failed(failure)) => (None, Some(failure)),
                    Err(Refusal::Cancelled) => return Err(Refusal::Cancelled),
                };
                (applied.output, applied.effects, failure, follow_up, applied.resend_chat, count)
            }
            Ok(Step::Done(ResponseOutcome::Stale { .. })) => return Err(missing_output()),
            Err(error) if previous.is_some() => return Err(match plugin_failure {
                Some(PluginFailure { cause, message }) => {
                    *shown = message;
                    Refusal::Failed(descriptor("plugin", Some(cause), Some("output")))
                }
                None => stage_error(error),
            }),
            Err(error) => match stage_error(error) {
                Refusal::Cancelled => return Err(Refusal::Cancelled),
                Refusal::Failed(failure) => {
                    speak(&stage.buffered_results()[reported..]);
                    let failure = match plugin_failure {
                        Some(PluginFailure { cause, message: shown }) => {
                            message = shown;
                            descriptor("plugin", Some(cause), Some("output"))
                        }
                        None => failure,
                    };
                    (output_at, stage.take_effects(), Some(failure), None, false, None)
                }
            },
            Ok(Step::NeedsHost(_)) => unreachable!("response host step was answered"),
        };
        let row = stage.conversation().get(b"message", budget).map_err(|error| compat(error, "output"))?
            .and_then(Value::array).and_then(|rows| rows.get(output));
        let Some(row) = row.filter(|_| output == output_at) else {
            return Err(failure.map_or_else(missing_output, Refusal::Failed));
        };
        let get = |field: &[u8]| row.get(field, budget).map_err(|error| compat(error, "output"));
        if !matches!(get(b"chatId")?, Some(Value::Text(id)) if id.as_unicode() == Some(self.message_id.as_str())) {
            return Err(missing_output());
        }
        let Some(Value::Text(data)) = get(b"data")? else { return Err(missing_output()); };
        let text = bounded_text(data, budget, max_bytes, "output")?;
        let variants = if multiline { variant_texts(get(b"responseVariants")?, budget, max_bytes)? } else { Vec::new() };
        let emotions = emotion_names(&effects);
        let effects = preparation_effects::buffered_response_variables(snapshot, effects)
            .map_err(|_| Refusal::Failed(descriptor("invalid", Some("output-effects"), Some("output"))))?;
        Ok(StorageText { text: Some(text), effects, failure, follow_up, resend_chat, igp: super::igp::enabled(&snapshot.root), message, emotions, count, variants })
    }
}

/// The candidate texts of the response variants the stage committed on the output row. The store builds the stored
/// candidates from its own row, as `precomputedResponseVariants` builds them from the row TS appended.
fn variant_texts(variants: Option<&Value>, budget: &Budget, max_bytes: usize) -> Result<Vec<String>, Refusal> {
    let Some(variants) = variants else { return Ok(Vec::new()) };
    fn get<'a>(value: &'a Value, field: &[u8], budget: &Budget) -> Result<Option<&'a Value>, Refusal> {
        value.get(field, budget).map_err(|error| compat(error, "output"))
    }
    let invalid = || Refusal::Failed(descriptor("invalid", Some("response-variants"), Some("output")));
    let candidates = get(variants, b"candidates", budget)?.and_then(Value::array).ok_or_else(invalid)?;
    candidates.iter().map(|candidate| {
        let messages = get(candidate, b"messages", budget)?.and_then(Value::array).ok_or_else(invalid)?;
        let [message] = messages else { return Err(invalid()) };
        let Some(Value::Text(data)) = get(message, b"data", budget)? else { return Err(invalid()) };
        bounded_text(data, budget, max_bytes, "output")
    }).collect()
}

const PLUGIN_LOST: &str = "Plugin sandbox terminated";
const MAX_DIAGNOSTIC_UNITS: usize = 4096;

// Why an `editoutput` call failed, and the text the route shows for it when that is not a fixed text.
struct PluginFailure {
    cause: &'static str,
    message: Option<Vec<u16>>,
}

/// One `editoutput` chain over `payload` in the WebView. The response worker owns its thread, so it waits here; Stop
/// ends the wait at once and the WebView drops what the handler returns later.
fn plugin_output(payload: Value, port: Option<&HostPort>, cancel: &Cancellation, budget: &Budget, processed_choice: Option<&str>)
    -> Result<(HostReply, Option<PluginFailure>), Refusal> {
    let failed = |message: &str, cause, shown: bool| -> Result<(HostReply, Option<PluginFailure>), Refusal> {
        Ok((HostReply::Failed { message: output_text(message, budget)? },
            Some(PluginFailure { cause, message: shown.then(|| message.encode_utf16().collect()) })))
    };
    let Value::Text(text) = payload else { return Err(Refusal::Failed(descriptor("invalid", Some("plugin-hook-payload"), Some("output")))) };
    let Some(port) = port else { return failed(PLUGIN_LOST, "lost", true) };
    let call = HostCall::Script { mode: output_text("editoutput", budget)?, text };
    let answer = futures::executor::block_on(port.call_script(call, cancel, budget, processed_choice));
    budget.check().map_err(|error| compat(error, "output"))?;
    match answer {
        HostAnswer::Unchanged => Ok((HostReply::Value(Value::Undefined), None)),
        // The runner ends the run at a value that is not text or nullish.
        HostAnswer::Value(value) => {
            let unusable = !matches!(value, Value::Text(_) | Value::Undefined | Value::Null);
            Ok((HostReply::Value(value), unusable.then_some(PluginFailure { cause: "result", message: None })))
        }
        HostAnswer::Failed { message } => {
            let shown = message.units().take(MAX_DIAGNOSTIC_UNITS).collect();
            Ok((HostReply::Failed { message }, Some(PluginFailure { cause: "thrown", message: Some(shown) })))
        }
        HostAnswer::Cancelled => Ok((HostReply::Cancelled, None)),
        HostAnswer::Lost => failed(PLUGIN_LOST, "lost", true),
        HostAnswer::Limit => failed("plugin-limit", "limit", false),
        HostAnswer::Fallback { .. } | HostAnswer::Invalid => failed("plugin-result", "result", false),
    }
}

pub(super) struct StreamPreview {
    text: super::scripts::SharedText,
    scripts: super::scripts::ResponseScripts,
    budget: Budget,
    index: usize,
    repeat_back: Option<HostReply>,
    // The port and Stop of the sampled `editoutput` handlers each processed snapshot calls.
    plugins: Option<(Option<Arc<HostPort>>, Cancellation)>,
    // What the route shows for the plugin call a failed snapshot ended at.
    message: Option<Vec<u16>>,
    remove_incomplete_response: bool,
}

impl StreamPreview {
    pub(super) fn take_message(&mut self) -> Option<Vec<u16>> { self.message.take() }

    pub(super) fn process(&mut self, value: &Value, max_bytes: usize) -> Result<String, Refusal> {
        let budget = &mut self.budget;
        budget.restart_work_interval().map_err(|error| compat(error, "output"))?;
        let Value::Text(cumulative) = value else { return Err(missing_output()); };
        let mut step = response::stream_snapshot_run(&mut self.scripts, cumulative, self.index, self.remove_incomplete_response, budget)
            .map_err(stage_error)?;
        let processed = loop {
            step = match (step, &self.plugins) {
                (Step::NeedsHost(HostRequest::PluginHook { kind: PluginHookKind::Script(ScriptMode::EditOutput), payload }),
                    Some((port, cancel))) => {
                    let (reply, failure) = plugin_output(payload, port.as_deref(), cancel, budget, None)?;
                    match self.scripts.resume(reply, budget) {
                        Ok(step) => step,
                        Err(error) => return Err(match failure {
                            Some(PluginFailure { cause, message }) => {
                                self.message = message;
                                Refusal::Failed(descriptor("plugin", Some(cause), Some("output")))
                            }
                            None => stage_error(error),
                        }),
                    }
                }
                (Step::NeedsHost(HostRequest::Conversation(ConversationRead::RepeatBackSource { chat_index })), _)
                    if chat_index == self.index as i64 => {
                    let reply = match &self.repeat_back {
                        Some(HostReply::Value(Value::Text(source))) =>
                            HostReply::Value(Value::Text(source.copy(budget).map_err(|error| compat(error, "output"))?)),
                        Some(HostReply::Failed { message }) =>
                            HostReply::Failed { message: message.copy(budget).map_err(|error| compat(error, "output"))? },
                        _ => return Err(stage_error(StageError::Invalid("stream-snapshot-source".into()))),
                    };
                    self.scripts.resume(reply, budget).map_err(stage_error)?
                }
                (step, _) => break response::stream_snapshot_text(step).map_err(stage_error)?,
            };
        };
        let display = bounded_text(&processed, budget, max_bytes, "output")?;
        let slot = Effect::Message(MessageEdit::SetData { index: self.index as f64, data: Value::Text(output_text(&display, budget)?) });
        self.text.apply(&slot, budget).map_err(stage_error)?;
        Ok(display)
    }
}

fn raw_fallback(snapshot: &PreparationSnapshot, value: &Value, failure: FailureDescriptor, stage_budget: &Budget, cancel: &Cancellation,
    max_bytes: usize) -> Result<StorageText, Refusal> {
    // An exhausted processing budget must not prevent storing the bounded, unprocessed reply.
    let budget = Budget::new(*stage_budget.limits(), cancel.flag()).map_err(|error| compat(error, "fallback"))?;
    let coerced;
    let input = match value {
        Value::Text(text) => text,
        other => {
            coerced = other.to_text(&budget).map_err(|error| compat(error, "fallback"))?;
            &coerced
        }
    };
    let combined;
    let input = if snapshot.mode.is_continue() {
        let row = snapshot.history.messages.last().ok_or_else(missing_output)?;
        let base = prepare::stored_scalar(&row["data"], &budget).and_then(|value| value.stored_text(&budget))
            .map_err(|error| compat(error, "fallback"))?;
        let mut text = match base {
            Some(base) => base,
            None => Text::from_str("", &budget).map_err(|error| compat(error, "fallback"))?,
        };
        text.append(input).map_err(|error| compat(error, "fallback"))?;
        combined = text;
        &combined
    } else { input };
    let text = input.trim(&budget).map_err(|error| compat(error, "fallback"))?;
    let text = bounded_text(&text, &budget, max_bytes, "fallback")?;
    Ok(StorageText { text: Some(text), effects: PreparedVariablePlan::default(), failure: Some(failure), igp: false, follow_up: None, resend_chat: false, message: None,
        emotions: Vec::new(), count: None, variants: Vec::new() })
}

fn missing_output() -> Refusal {
    Refusal::Failed(descriptor("invalid", Some("missing-output"), Some("output")))
}

fn output_text(text: &str, budget: &Budget) -> Result<Text, Refusal> {
    Text::from_str(text, budget).map_err(|error| compat(error, "output"))
}

fn bounded_text(text: &Text, budget: &Budget, max_bytes: usize, stage: &str) -> Result<String, Refusal> {
    if text.utf8_accounting_len(budget).map_err(|error| compat(error, stage))? > max_bytes {
        return Err(Refusal::Failed(descriptor("limit", Some("output-bytes"), Some(stage))));
    }
    Ok(preparation_effects::saved_text(text))
}

pub(super) fn stage_error(error: StageError) -> Refusal {
    match error {
        StageError::Cancelled => Refusal::Cancelled,
        StageError::Unsupported(name) => Refusal::Failed(descriptor("unsupported-output", Some(&name), Some("output"))),
        StageError::Limit(name) => Refusal::Failed(descriptor("limit", Some(&name), Some("output"))),
        StageError::Invalid(name) => Refusal::Failed(descriptor("invalid", Some(&name), Some("output"))),
        _ => Refusal::Failed(descriptor("stage", None, Some("output"))),
    }
}
