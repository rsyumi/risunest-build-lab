use super::{cbs::Draws, inputs::PreparationSnapshot, modules::Evaluation, ollama_decode::Cancellation, preparation_effects::{self, PreparedVariablePlan}, prepare};
use risunest_ir::{chat::MessageRole, clock::Fixed, Budget, Error as CompatError, Limits, Text, Value};
use risunest_ir::stage::{ConversationRead, Effect, HostReply, HostRequest, LuaMode, MessageEdit, PageCall, ScriptMode, StageError, Step, TextProcessor, TriggerMode};
use risunest_prompt::response::{self, BeforeTrigger, OutputTriggers, PassPolicy, Reply, ResponseEffect, ResponseInput, ResponseOutcome, ResponseSettings, ResponseStage, ResponseStages};
use crate::persistent_store::generation::FailureDescriptor;
use crate::native_script::lua_thread::RequestListenerNoticeSink;
use crate::native_tokenizer::GenerationCountError;
use super::{inputs::SendMode, live_output::LiveOutput, operation::FollowUp, send_mode::MAX_CONTINUE_TOKENS};
use super::host_port::{HostAnswer, HostCall, HostPort, ScriptProgress, ScriptVariables, StreamRow};
use super::redraw::RedrawSink;
use super::scripts::dynamic_assets::{self, AssetMatches, DynamicAssets};
use risunest_ir::stage::PluginHookKind;
use risunest_ir::stage::ScriptRunner;
use risunest_regex::runner::OutputLimits;
use std::cell::RefCell;
use std::sync::{Arc, OnceLock};

mod stream_lua;
pub(super) use stream_lua::Replay as StreamReplay;
mod waits;

// Receives the text TS speaks for a reply with Auto Speech on, and whether the reply was streamed.
pub(super) type SpeechSink = Arc<dyn Fn(String, bool) + Send + Sync>;

/// Answers false when the store is held and the write is not to wait for it.
type CommitListener<'a> = dyn FnMut(&PreparedVariablePlan, Option<&str>, bool) -> Result<bool, Refusal> + 'a;

struct StreamPass<'a> {
    previous: &'a str,
    replay: Option<StreamReplay>,
    latest: &'a Arc<LiveOutput>,
    terminal_repeat: bool,
}

/// Runs before the output triggers of a stream. The scripts of the reply are done, so a Stop no longer waits for them, and
/// after a Stop that did wait nothing more may start.
fn trigger_gate(latest: Arc<LiveOutput>, cancel: Cancellation, id: String, max_bytes: usize) -> super::triggers::OutputGate {
    Box::new(move |conversation, history, budget| {
        let keep = |data: Option<&Value>| {
            if let Some(Value::Text(data)) = data {
                if let Ok(text) = bounded_text(data, budget, max_bytes, "output") { latest.keep(text); }
            }
        };
        if let Some(history) = history {
            use risunest_ir::history::Projection;
            for index in (history.floor()..history.len()).rev() {
                if matches!(history.read(index, Projection::Field("chatId"), budget)?, Value::Text(value) if value.as_unicode() == Some(id.as_str())) {
                    keep(Some(&history.read(index, Projection::Field("data"), budget)?));
                    break;
                }
            }
        } else {
            let rows = conversation.get(b"message", budget)?.and_then(Value::array).unwrap_or_default();
            for row in rows.iter().rev() {
                if matches!(row.get(b"chatId", budget)?, Some(Value::Text(value)) if value.as_unicode() == Some(id.as_str())) {
                    keep(row.get(b"data", budget)?);
                    break;
                }
            }
        }
        latest.processed();
        latest.hold_worker(&cancel);
        Ok(budget.check()?)
    })
}

struct FirstChoice<'a> {
    save: &'a mut dyn FnMut(&str, &PreparedVariablePlan, Vec<String>) -> Result<(), Refusal>,
    stored: bool,
    inlays: &'a RefCell<Vec<String>>,
    progress: &'a RefCell<Option<ReplyProgress>>,
}

/// What a script leaves to the reply's owner around a wait: its writes before, and after it the changes of others, as
/// [`crate::native_script::lua_thread::HostCall::Reread`] asks for them. `Last` are all its writes once it has ended,
/// which stay with the reply when another writer holds the store.
enum LuaWait { Write(Vec<Effect>), Last(Vec<Effect>), Read { edits: Vec<Effect>, lore: bool } }

struct OutputWait<'a> {
    /// Returns what a read found.
    run: &'a mut dyn FnMut(LuaWait) -> Result<Vec<Effect>, StageError>,
    inlays: &'a RefCell<Vec<String>>,
}

// Only a marker returned by the page for this send's image call participates in the deletion fence.
fn record_image(inlays: &RefCell<Vec<String>>, reply: &HostReply) -> bool {
    let HostReply::Value(Value::Text(text)) = reply else { return false; };
    let Some(key) = super::host_port::image_key(text) else { return false; };
    inlays.borrow_mut().push(key.to_owned());
    true
}

impl FirstChoice<'_> {
    fn checkpoint(&mut self, text: &str, effects: &PreparedVariablePlan, variants: Vec<String>) -> Result<(), Refusal> {
        (self.save)(text, effects, variants)?;
        self.stored = true;
        Ok(())
    }

    fn inline_answer(&self, request: HostRequest, snapshot: &PreparationSnapshot, budget: &Budget,
        hosts: Option<(Option<&HostPort>, &Cancellation)>) -> Result<HostReply, Refusal> {
        let reply = answer_trigger(request, snapshot, budget, hosts).map_err(stage_error)?;
        if !matches!(&reply, HostReply::Value(Value::Text(text)) if text.equals_ascii(b"null"))
            && !record_image(self.inlays, &reply) {
            return Err(Refusal::Failed(descriptor("stage", Some("inline-image-failed"), Some("output"))));
        }
        Ok(reply)
    }
}

// Text admitted for storage. A failure means output application wrote this fallback and then rethrew.
pub(super) struct StorageText {
    /// None only for a buffered multiline reply with zero choices. An empty string still appends a row.
    pub text: Option<String>,
    pub effects: PreparedVariablePlan,
    pub failure: Option<FailureDescriptor>,
    /// `text` is the received reply, which its scripts did not process.
    pub raw: bool,
    pub igp: bool,
    pub resend_chat: bool,
    /// What the route shows for a failed plugin call: the handler's message, or the text of a lost sandbox.
    pub message: Option<Vec<u16>>,
    pub emotions: Vec<String>,
    pub emotion_view: Option<Box<super::emotion::Pending>>,
    pub count: Option<super::output_count::OutputCount>,
    /// The texts of the output row's response variants, in order; empty when the stage committed none.
    pub variants: Vec<String>,
}

fn emotion_names(effects: &[ResponseEffect]) -> Vec<String> {
    let mut names = Vec::new();
    for effect in effects {
        if let ResponseEffect::Emotion(emotion) = effect {
            if emotion.image.is_some() { super::scripts::record_emotion(&mut names, &emotion.name); }
        }
    }
    names
}

pub(super) struct AutoContinue {
    minimum: f64,
    unfinished: bool,
    carried: u64,
    tokenizer: super::profile::SelectedTokenizer,
    budget: Budget,
}

impl AutoContinue {
    pub(super) fn capture(snapshot: &PreparationSnapshot, text: &Text, budget: &Budget) -> Result<Option<Self>, Refusal> {
        let (minimum, unfinished) = prepare::auto_continue_settings(&snapshot.root);
        if minimum <= 0.0 && !unfinished { return Ok(None); }
        budget.work(text.len_units()).map_err(|error| compat(error, "auto-continue"))?;
        let tokenizer = super::profile::snapshot_tokenizer(snapshot, budget).map_err(prepare::provider_error).map_err(stage_error)?;
        let carried = match snapshot.mode { SendMode::Continue { used_continue_tokens } => used_continue_tokens, SendMode::Ordinary => 0 };
        Ok(Some(Self { minimum, unfinished, carried, tokenizer, budget: budget.clone() }))
    }

    pub(super) fn follow_up(self, text: &Text, google: Option<u64>) -> Result<Option<FollowUp>, Refusal> {
        self.budget.check().map_err(|error| compat(error, "auto-continue"))?;
        let tokens = match google {
            Some(total) => u32::try_from(total).map_err(|_| Refusal::Failed(descriptor("invalid", Some("token-count"), Some("output"))))?,
            None => {
                let counter = super::profile::resolve_counter(self.tokenizer).map_err(prepare::provider_error).map_err(stage_error)?;
                self.budget.check().map_err(|error| compat(error, "auto-continue"))?;
                counter.evaluate(text, &self.budget).map_err(|error| match error {
                    GenerationCountError::Stage(error) => stage_error(error),
                    GenerationCountError::Tokenizer(code) => Refusal::Failed(descriptor("tokenizer", Some(&code), Some("auto-continue"))),
                })?
            }
        };
        let Some((used_continue_tokens, unfinished)) = response::auto_continue_tokens(text, tokens, self.carried, self.minimum, self.unfinished)
            else { return Ok(None); };
        if used_continue_tokens > MAX_CONTINUE_TOKENS {
            return Err(Refusal::Failed(descriptor("limit", Some("continue-tokens"), Some("auto-continue"))));
        }
        Ok(Some(FollowUp::Continue { used_continue_tokens, unfinished }))
    }
}

#[cfg(test)]
#[tokio::test]
async fn automatic_continue_counts_with_the_base_plugin_even_when_ollama_answers() {
    use super::cbs::{HostCapture, PluginCapture, PluginProvider};
    use crate::persistent_store::generation::preparation_tests::{database, stored};
    use serde_json::json;

    let card = database(&json!({"root":{"autoContinueMinTokens":2,"autoContinueChat":false,"useStreaming":false},
        "preset":{"aiModel":"custom","currentPluginProvider":"fixture","seperateModelsForAxModels":true,
            "seperateModels":{"model":"ollama-hosted"}}}));
    let (_directory, mut store, mut intent) = stored(&card);
    // A custom plugin tokenizer without a callback counts the whole reply as one token.
    let provider = PluginProvider { name: "fixture".into(), registered: true,
        tokenizer: Some("custom".into()), model: None };
    let mut host = HostCapture::new(Vec::new(), 0);
    host.plugins = Some(PluginCapture { settled: true, provider: Some(provider), ..Default::default() });
    intent.host = Some(host);
    let response = Response::new(store.generation_preparation_snapshot(&intent).unwrap(), "reply".into());
    let current = store.generation_preparation_snapshot(&intent).unwrap();
    assert_eq!(super::inputs::request_model(&current.preset, &current.root), "ollama-hosted");
    let budget = Budget::new(prepare::PREPARATION_LIMITS, Arc::default()).unwrap();
    let reply = Value::Text(Text::from_str("Several words in this reply.", &budget).unwrap());
    let cancel = Cancellation::new();
    let Ok(output) = response.apply(current, 1, &reply, &budget, &cancel, 4096, None, &RefCell::default(), &RefCell::default(),
        |_, _, _| panic!("no listener"), |_, _, _| panic!("no checkpoint"))
        else { panic!("buffered reply failed"); };
    assert!(output.failure.is_none());
    let follow_up = super::output_count::send(output.count.unwrap(), super::owner::OwnerLimits::production().transport, &cancel).await.unwrap();
    assert_eq!(follow_up, Some(FollowUp::Continue { used_continue_tokens: 1, unfinished: false }));
}

/// A reply as far as its scripts got, for a write that a receive holds up or refuses.
pub(super) struct ReplyProgress { pub(super) text: String, pub(super) variants: Vec<String> }

impl ReplyProgress {
    fn read(stage: &ResponseStage, input: Option<&Text>, limits: Limits, max_bytes: usize) -> Option<Self> {
        // Neither the send's spent budget nor its Stop may cost it the reply.
        let budget = Budget::new(limits, Arc::default()).ok()?;
        let (text, variants) = stage.buffered_progress(input, &budget).ok()??;
        let saved = |text: &Text| bounded_text(text, &budget, max_bytes, "output").ok();
        Some(Self { text: saved(&text)?, variants: variants.iter().map(saved).collect::<Option<_>>()? })
    }

    // A listener sees all of a streamed reply, which its previews may not have shown yet.
    fn streamed(input: &Text, limits: Limits, max_bytes: usize) -> Option<Self> {
        let budget = Budget::new(limits, Arc::default()).ok()?;
        Some(Self { text: bounded_text(input, &budget, max_bytes, "output").ok()?, variants: Vec::new() })
    }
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
    pub(super) lua_request: Option<super::lua_admission::LuaRequest>,
    pub(super) lua_host: Option<super::owner::OwnerHost>,
    pub(super) redraw: Option<RedrawSink>,
    pub(super) lua_embedding: Option<Arc<HostPort>>,
    pub(super) lua_cache: Option<crate::persistent_store::commands::hypa::native_cache::NativeCache>,
    /// Reads what others stored while the output trigger waited.
    pub(super) waits: Option<super::wait_reads::StoreWaits>,
    pub(super) lua_transport: super::ollama_transport::TransportLimits,
    #[cfg(test)]
    entropy: Option<super::cbs::Entropy>,
    #[cfg(test)]
    count_origin: Option<url::Url>,
    speech: Option<SpeechSink>,
    pub(super) user_agent: Arc<str>,
    output_limits: Arc<OutputLimits>,
    asset_matches: OnceLock<AssetMatches>,
}

impl Response {
    pub(super) fn new(mut snapshot: PreparationSnapshot, message_id: String) -> Self {
        // Keep the issued settings and host capture. Output processing reads fresh rows from the store.
        snapshot.history.messages = Vec::new();
        snapshot.history.lua_history = None;
        Self { snapshot, message_id, output_listener_notice: None, output_trigger_notice: None,
            lua_request: None, lua_host: None, redraw: None, lua_embedding: None, lua_cache: None, waits: None, lua_transport: super::owner::OwnerLimits::production().transport,
            #[cfg(test)] entropy: None, #[cfg(test)] count_origin: None, speech: None, user_agent: Arc::from(""),
            output_limits: crate::render_display_regex::run_limits(None),
            asset_matches: OnceLock::new() }
    }

    pub(super) fn answers_page_calls(&self) -> bool {
        self.snapshot.host.as_ref().is_some_and(|host| host.page_calls)
    }

    pub(super) fn message_id(&self) -> &str { &self.message_id }

    /// Whether the reply extends the last row.
    pub(super) fn continues(&self) -> bool { self.snapshot.mode.is_continue() }

    pub(super) fn igp_primary_call(&self, streamed_tail: Option<&str>, hash: &str, budget: &Budget) -> Result<HostCall, Refusal> {
        let message_id = output_text(streamed_tail.unwrap_or(&self.message_id), budget)?;
        Ok(HostCall::IgpPrimary { message_id, output_hash: output_text(hash, budget)? })
    }

    pub(super) fn has_edit_output(&self) -> bool {
        self.snapshot.host.as_ref().is_some_and(|host| host.has_edit_output())
    }

    // Response stages read fresh variables. Reuse the original map as the request hook's comparison base.
    pub(super) fn take_schema_variables(&mut self, plan: PreparedVariablePlan) -> serde_json::Value {
        let mut fields = match self.snapshot.history.conversation.get_mut("scriptstate").map(serde_json::Value::take) {
            Some(serde_json::Value::Object(fields)) => fields,
            _ => Default::default(),
        };
        for (name, value) in plan.assignments { fields.insert(format!("${name}"), value); }
        for name in plan.removed { fields.remove(&format!("${name}")); }
        serde_json::Value::Object(fields)
    }

    pub(super) fn has_before_request(&self) -> bool {
        self.snapshot.host.as_ref().is_some_and(|host| host.has_before_request())
    }

    pub(super) fn set_output_notices(&mut self, listener: Option<RequestListenerNoticeSink>, trigger: Option<RequestListenerNoticeSink>) {
        self.output_listener_notice = listener;
        self.output_trigger_notice = trigger;
    }

    pub(super) fn set_output_limits(&mut self, limits: Arc<OutputLimits>) { self.output_limits = limits; }

    pub(super) fn output_limits(&self) -> Arc<OutputLimits> { self.output_limits.clone() }

    pub(super) fn set_speech(&mut self, speech: Option<SpeechSink>) { self.speech = speech; }

    /// The GUI selection this send used. A binding or an override keeps its own preset instead.
    pub(super) fn followed_preset(&self) -> Option<String> {
        let id = &self.snapshot.preset["id"];
        self.snapshot.selected_preset_id.clone()
            .filter(|selected| id == selected.as_str() && self.snapshot.history.conversation["promptPresetId"] != *id)
    }

    // The journal clears host values once preparation is ready; the executing owner retains that capture. The settings
    // stay those of the response, as on the page: a change during the request applies to this reply.
    pub(super) fn refresh_host(&self, current: &mut PreparationSnapshot) {
        current.host = self.snapshot.host.clone();
    }

    /// Before another request the send keeps the modules and the preset it was admitted with.
    pub(super) fn keep_issued_modules(&self, current: &mut PreparationSnapshot) {
        fn keep(current: &mut serde_json::Value, issued: &serde_json::Value, fields: &[&str]) {
            for field in fields {
                if current.get(field) == issued.get(field) { continue; }
                match issued.get(field) {
                    Some(value) => current[*field] = value.clone(),
                    None => if let Some(current) = current.as_object_mut() { current.remove(*field); }
                }
            }
        }
        let issued = &self.snapshot;
        if current.preset["id"] != issued.preset["id"] { current.preset = issued.preset.clone(); }
        keep(&mut current.preset, &issued.preset, &["moduleIntergration"]);
        keep(&mut current.root, &issued.root, &["modules", "enabledModules", "moduleIntergration"]);
        keep(&mut current.history.character, &issued.history.character, &["modules"]);
        keep(&mut current.history.conversation, &issued.history.conversation, &["modules"]);
        fn embedded(snapshot: &PreparationSnapshot) -> [Option<&serde_json::Value>; 2] {
            let (selected, bound) = super::inputs::selected_persona(&snapshot.root, &snapshot.history.conversation);
            [selected, bound].map(|persona| persona.and_then(|value| value.get("embeddedModule")))
        }
        if !embedded(current).into_iter().zip(embedded(issued)).all(|(module, previous)| {
            current.assets.same_module(module, &issued.assets, previous)
        }) {
            keep(&mut current.root, &issued.root, &["personas", "selectedPersona"]);
            keep(&mut current.history.conversation, &issued.history.conversation, &["bindedPersona"]);
        }
        current.assets.keep_referenced(&issued.assets, &current.root, &current.history.character);
    }

    /// The card may have changed while the reply was on its way. A script that reads the messages which the memory of this
    /// send left out must not find them missing.
    pub(super) fn history_withheld(&self, current: &PreparationSnapshot) -> bool {
        current.history.explicit_window().is_some()
            && self.snapshot.hypa_v3_window.as_ref().is_some_and(|window| window.boundary_memo.is_some())
            && !super::service::hypa_v3_boundary_response_allowed(current).unwrap_or(false)
    }

    #[cfg(test)]
    pub(super) fn pin_entropy(&mut self, entropy: super::cbs::Entropy) { self.entropy = Some(entropy); }
    #[cfg(test)]
    pub(super) fn set_count_origin(&mut self, origin: url::Url) { self.count_origin = Some(origin); }

    fn dynamic_assets(&self, snapshot: &PreparationSnapshot, evaluation: &Evaluation, budget: &Budget,
        cancel: Option<&Cancellation>) -> Result<Option<DynamicAssets>, StageError> {
        use tokio::sync::Semaphore;
        static SLOTS: OnceLock<Arc<Semaphore>> = OnceLock::new();
        let Some(sources) = dynamic_assets::sources(evaluation, budget)? else { return Ok(None); };
        let cancel = cancel.ok_or(StageError::Cancelled)?;
        // The HTTP decoder reserves more than the response budget. Use the embedding limits with this reply's Stop.
        let search_budget = Budget::new(prepare::PREPARATION_LIMITS, cancel.flag())?;
        let operation = super::memory_http::Operation::admit(SLOTS.get_or_init(|| Arc::new(Semaphore::new(64))).clone(),
            search_budget, cancel.clone()).map_err(super::memory_retrieval::terminal_failure)?;
        let search = super::trigger_similarity::asset_search(snapshot, &operation, self.lua_cache.clone(), self.lua_transport,
            self.lua_embedding.clone())?;
        let matches = self.asset_matches.get_or_init(AssetMatches::default).clone();
        Ok(Some(DynamicAssets::new(sources, search, matches)))
    }

    fn output_hosts(&self, port: Option<&HostPort>) -> (bool, bool) {
        (port.is_some_and(HostPort::page_available), self.lua_embedding.as_deref().is_some_and(HostPort::page_available))
    }

    fn admit_output(&self, snapshot: &PreparationSnapshot, port: Option<&HostPort>) -> Result<Evaluation, StageError> {
        if self.history_withheld(snapshot) { return Err(StageError::Invalid(HISTORY_WITHHELD.into())); }
        let (evaluation, trigger_page) = prepare::admit_response(snapshot)?;
        let (page, embedding) = self.output_hosts(port);
        let admit = |page, embedding| prepare::admit_output_hosts(snapshot, &evaluation, trigger_page, page, embedding);
        if let Err(error) = admit(page, embedding) {
            // The send kept the page these scripts need, and that page is gone.
            return Err(if admit(port.is_some(), self.lua_embedding.is_some()).is_ok() { page_lost() } else { error });
        }
        Ok(evaluation)
    }

    pub(super) fn apply(&self, mut snapshot: PreparationSnapshot, message_time: u64, value: &Value,
        budget: &Budget, cancel: &Cancellation, max_bytes: usize, port: Option<&HostPort>, inlays: &RefCell<Vec<String>>,
        progress: &RefCell<Option<ReplyProgress>>, mut commit_listener: impl FnMut(&PreparedVariablePlan, Option<&str>, bool) -> Result<bool, Refusal>,
        mut save_first: impl FnMut(&str, &PreparedVariablePlan, Vec<String>) -> Result<(), Refusal>) -> Result<StorageText, Refusal> {
        self.refresh_host(&mut snapshot);
        let fallback = |failure| raw_fallback(&snapshot, value, failure, budget, cancel, max_bytes);
        let Value::Text(reply) = value else {
            // processOutput trims first, so non-text fails there after TS saves its coerced, trimmed text.
            return fallback(descriptor("type", Some("trim"), Some("output")));
        };
        // Settings changed since the request may ask for something this send cannot do. The reply is stored as received.
        let evaluation = match self.admit_output(&snapshot, port) {
            Ok(evaluation) => evaluation,
            Err(error) => return fallback(failed(error)?),
        };
        let reply = Reply::Success(reply.copy(budget).map_err(|error| compat(error, "output"))?);
        let mut first = FirstChoice { save: &mut save_first, stored: false, inlays, progress };
        match self.run(&snapshot, evaluation, message_time, reply, None, budget, max_bytes,
            Some((port, cancel)), &mut None, Some(&mut commit_listener), &mut first, Some(value)) {
            Err(Refusal::Failed(failure)) if !first.stored => fallback(failure),
            result => result,
        }
    }

    /// A `multiline` result, whose texts each run as an output: the first is stored, and with two or more each becomes a
    /// response variant. TS neither escapes it nor runs the after-request replacers on it.
    pub(super) fn apply_multiline(&self, mut snapshot: PreparationSnapshot, message_time: u64, role: MessageRole, value: &Value,
        budget: &Budget, cancel: &Cancellation, max_bytes: usize, port: Option<&HostPort>, inlays: &RefCell<Vec<String>>,
        progress: &RefCell<Option<ReplyProgress>>, mut commit_listener: impl FnMut(&PreparedVariablePlan, Option<&str>, bool) -> Result<bool, Refusal>,
        mut save_first: impl FnMut(&str, &PreparedVariablePlan, Vec<String>) -> Result<(), Refusal>) -> Result<StorageText, Refusal> {
        self.refresh_host(&mut snapshot);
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
        let evaluation = match self.admit_output(&snapshot, port) {
            Ok(evaluation) => evaluation,
            Err(error) => return fallback(failed(error)?),
        };
        let mut checkpoint = FirstChoice { save: &mut save_first, stored: false, inlays, progress };
        match self.run(&snapshot, evaluation, message_time, Reply::Multiline(outputs), None, budget, max_bytes,
            Some((port, cancel)), &mut None, Some(&mut commit_listener), &mut checkpoint, first.as_ref()) {
            // A later failure must not replace a processed, durable choice with its raw input.
            Err(Refusal::Failed(failure)) if !checkpoint.stored => fallback(failure),
            result => result,
        }
    }

    pub(super) fn apply_after_request_fallback(&self, mut snapshot: PreparationSnapshot, text: Text,
        (cause, message): (&str, Option<Vec<u16>>), budget: &Budget, cancel: &Cancellation, max_bytes: usize) -> Result<StorageText, Refusal> {
        self.refresh_host(&mut snapshot);
        let failure = descriptor("plugin", Some(cause), Some("replacer-after"));
        raw_fallback(&snapshot, &Value::Text(text), failure, budget, cancel, max_bytes).map(|stored| StorageText { message, ..stored })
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

    #[allow(clippy::too_many_arguments)]
    fn answer_lua(&self, request: HostRequest, snapshot: &PreparationSnapshot, records: &mut super::lua_admission::LuaRecords,
        modules: &[(Text, bool)], budget: &Budget, notice: Option<RequestListenerNoticeSink>, redraw: Option<&RedrawSink>,
        hosts: Option<(Option<&HostPort>, &Cancellation)>, mut output: Option<OutputWait<'_>>)
        -> Result<(HostReply, bool), StageError> {
        use crate::native_script::lua_thread::{HostAnswer as LuaAnswer, HostCall as LuaCall};
        use super::lua_admission::Served;
        let (page, cancel) = hosts.ok_or(StageError::Cancelled)?;
        let active = super::owner::OutputLua::begin(cancel);
        let listener = matches!(request, HostRequest::Lua { mode: LuaMode::Script(_), .. });
        // A listener whose writes the store takes runs on to its end after a Stop, as in the page. Those behind it do not run.
        let runs_on = listener && output.is_some();
        let stoppable = (!runs_on).then_some(&active);
        records.stopped = runs_on.then(|| active.stop_signal());
        // A page that is gone, before the call or during it, ends the scripts that call it.
        let page_gone = page.is_some_and(|port| !port.page_available());
        let page = page.filter(|_| !page_gone);
        let served = |answer| match answer {
            Served::Failed(StageError::Unsupported(name)) if page_gone && name.starts_with("lua-host:") && name != "lua-host:request" =>
                Served::Failed(page_lost()),
            answer => answer,
        };
        let models = page.map(HostPort::follow_up);
        let mut stored = false;
        let services = super::lua_admission::Services { snapshot, budget, cancel, page, page_gone, request: self.lua_request.as_ref(),
            embedding: self.lua_embedding.as_deref(), cache: self.lua_cache.as_ref(), transport: self.lua_transport, redraw,
            models: self.lua_host.as_ref().map(|host| super::lua_models::ModelHost { host, port: models.as_ref(), lost: None }) };
        let answer = super::lua_admission::answer(request, snapshot, records, modules, budget, notice, &mut |call| {
            let call = match call {
                LuaCall::OutputWait(call, effects) => {
                    if runs_on || !active.stop_requested() {
                        let Some(wait) = output.as_mut() else {
                            return Served::Failed(StageError::Invalid("lua-output-wait".into()));
                        };
                        stored |= !effects.is_empty();
                        if let Err(error) = (wait.run)(LuaWait::Write(effects)) { return Served::Failed(error); }
                    }
                    let Some(call) = call else { return Served::Now(LuaAnswer::Elapsed); };
                    *call
                }
                LuaCall::Reread { edits, lore } => return match output.as_mut().map(|wait| (wait.run)(LuaWait::Read { edits, lore })) {
                    Some(Err(error)) => Served::Failed(error),
                    read => Served::Now(LuaAnswer::Stored { effects: read.and_then(Result::ok).unwrap_or_default(), cloned: !listener }),
                },
                call => call,
            };
            // A user Stop lets an open dialog finish, but cannot authorize another image write.
            if matches!(call, LuaCall::Page(PageCall::Image { .. } | PageCall::GetMainImage { .. })) {
                let answer = served(active.image(|| services.serve(call)).unwrap_or(Served::Failed(StageError::Cancelled)));
                if let (Some(wait), Served::Now(LuaAnswer::Page(reply))) = (&output, &answer) {
                    record_image(wait.inlays, reply);
                    if let Some(port) = page { wait.inlays.borrow_mut().extend(port.take_prepared_inlays()); }
                }
                return answer;
            }
            if matches!(call, LuaCall::Tokens(_) | LuaCall::Similarity { .. } | LuaCall::Request(_) | LuaCall::Model(_))
                && stoppable.is_some_and(super::owner::OutputLua::stop_requested) {
                return Served::Failed(StageError::Cancelled);
            }
            // Another script must stop after an open question, even without a variable publisher.
            served(services.serve_until(call, stoppable))
        });
        if let (Ok((HostReply::Lua(reply), _)), Some(wait)) = (&answer, output.as_mut().filter(|_| runs_on)) {
            let written = || reply.effects.iter().map(|effect| effect.copy(budget)).collect::<Result<_, _>>();
            // A Stop from here on drops the reply, but never leaves what the listener stored only for the time of its wait.
            if stored { (wait.run)(LuaWait::Last(written()?))?; }
            // The send ends here after a Stop. What the listener wrote stays, as every write of it does in the page.
            if active.stop_requested() { (wait.run)(LuaWait::Write(written()?))?; }
        }
        match answer {
            Err(StageError::Cancelled) if !cancel.is_cancelled() && !active.stop_requested() => Err(page_lost()),
            answer => answer,
        }
    }

    fn plugin_stream_row(&self, snapshot: &PreparationSnapshot, time: u64, budget: &Budget) -> Result<StreamRow, Refusal> {
        if snapshot.mode.is_continue() {
            // The request has its own ID. Only the physical tail identifies the continued row.
            let tail = snapshot.history.messages.last().ok_or_else(missing_output)?;
            let id = tail["chatId"].as_str().filter(|id| !id.is_empty()).ok_or_else(missing_output)?;
            return Ok(StreamRow {
                index: snapshot.history.total() - 1,
                chat_id: output_text(id, budget)?,
                saying: output_text(tail["saying"].as_str().unwrap_or_default(), budget)?,
                time: tail["time"].as_u64().unwrap_or_default(),
                replace_tail: true,
            });
        }
        Ok(StreamRow {
            index: snapshot.history.total(),
            chat_id: output_text(&self.message_id, budget)?,
            saying: output_text(snapshot.history.character["chaId"].as_str().unwrap_or_default(), budget)?,
            time,
            replace_tail: false,
        })
    }

    pub(super) fn preview(self: &Arc<Self>, mut snapshot: PreparationSnapshot, message_time: u64, limits: Limits,
        cancel: &Cancellation, port: Option<Arc<HostPort>>, lua_edit_output: bool) -> Result<Previewed, Refusal> {
        self.refresh_host(&mut snapshot);
        let budget = Budget::new(limits, cancel.flag()).map_err(|error| compat(error, "output"))?;
        let (page, embedding) = self.output_hosts(port.as_deref());
        let admitted = if self.history_withheld(&snapshot) { Err(StageError::Invalid(HISTORY_WITHHELD.into())) }
            else { prepare::admit_stream_preview(&snapshot, lua_edit_output, page, embedding) };
        let evaluation = match admitted {
            Ok(evaluation) => evaluation,
            // The current settings need something this send cannot do. Keep reading and recheck before processing the reply.
            Err(StageError::Unsupported(_) | StageError::Invalid(_)) =>
                return Ok(Previewed::Withheld(snapshot.mode.is_continue()
                    .then(|| continue_base(&snapshot, &budget, "output")).transpose()?.map(Arc::new))),
            Err(error) => return Err(stage_error(error)),
        };
        let runtime = super::rng::RunEntropy::new(&self.draws());
        let mut base = super::cbs::RouteText::new(&evaluation.input, &budget, runtime.rng.clone(), runtime.clock.clone(),
            snapshot.host.as_ref()).map_err(stage_error)?;
        let (index, prefix) = if snapshot.mode.is_continue() {
            // Scripts see the last publication, but cumulative updates always extend the original data.
            (snapshot.history.total().checked_sub(1).ok_or_else(missing_output)?, Some(Arc::new(continue_base(&snapshot, &budget, "output")?)))
        } else {
            let slot = Effect::Message(MessageEdit::Append { role: MessageRole::Char, data: Value::Text(output_text("", &budget)?),
                chat_id: output_text(&self.message_id, &budget)? });
            base.apply(&slot, &budget).map_err(stage_error)?;
            (snapshot.history.total(), None)
        };
        // Only an initially sampled listener has a demand-paced stream. The terminal pass always checks fresh settings.
        let seed = (lua_edit_output && prepare::has_output_listener(&snapshot, &evaluation)).then(|| base.clone());
        let (text, mut scripts) = prepare::output_scripts_with_text(&snapshot, &evaluation, &budget, Box::new(base))
            .map_err(stage_error)?.for_stream_preview();
        scripts.set_output_limits(self.output_limits.clone());
        scripts.set_dynamic_assets(self.dynamic_assets(&snapshot, &evaluation, &budget, Some(cancel)).map_err(stage_error)?);
        let plugins = if self.has_edit_output() {
            scripts.enable_plugin_output();
            Some(PreviewPlugins { port: port.clone(), cancel: cancel.clone(),
                row: self.plugin_stream_row(&snapshot, message_time, &budget)? })
        } else { None };
        let repeat_back = if scripts.needs_repeat_back(index as i64, &budget).map_err(stage_error)? {
            let conversation = &evaluation.input.conversation;
            let character = &evaluation.input.character;
            let (row, source) = if let Some(history) = &evaluation.input.history {
                let target = snapshot.mode.is_continue().then(|| (history.len() - history.floor()) as i64 - 1);
                response::history_repeat_back(conversation, character, history.as_ref(), target, &budget)
            } else {
                response::preview_repeat_back_row(conversation, character, snapshot.mode.is_continue(), &budget)
            }.map_err(stage_error)?;
            let floor = evaluation.input.history.as_ref().map_or_else(|| snapshot.history.offset(), |history| history.floor());
            Some((row.map(|row| floor + row), source))
        } else { None };
        // The rest of the stream arrives without a database reader open. Only scripts still read messages, from a copy.
        if seed.is_some() || !scripts.is_empty() {
            match snapshot.history.detach(&budget) {
                Ok(()) => {}
                Err(StageError::Cancelled) => return Err(Refusal::Cancelled),
                // The last pass runs the scripts on the whole reply with messages of its own.
                Err(_) => return Ok(Previewed::Withheld(prefix)),
            }
        } else if let Some(source) = &snapshot.history.lua_history { source.release(); }
        let remove_incomplete_response = super::inputs::truth(&snapshot.root["removeIncompleteResponse"]);
        let listener = if let Some(seed) = seed {
            scripts.enable_lua_output();
            let lua = stream_lua::Preview::new(self.clone(), snapshot, evaluation, &runtime, message_time, port, cancel.clone(), &budget)
                .map_err(stage_error)?;
            Some(Box::new(PreviewListener { lua, seed }))
        } else { None };
        Ok(Previewed::Ready(StreamPreview { text, scripts, budget, index, prefix, repeat_back, plugins, listener, message: None,
            remove_incomplete_response }))
    }

    /// `shown` receives what the route shows for a failed plugin call of the run.
    pub(super) fn apply_stream(&self, mut snapshot: PreparationSnapshot, message_time: u64, value: &Value, previous: Option<&str>,
        budget: &Budget, max_bytes: usize, cancel: &Cancellation, port: Option<&HostPort>, inlays: &RefCell<Vec<String>>,
        shown: &mut Option<Vec<u16>>, progress: &RefCell<Option<ReplyProgress>>,
        replay: Option<StreamReplay>, mut commit_listener: impl FnMut(&PreparedVariablePlan, Option<&str>, bool) -> Result<bool, Refusal>,
        mut save_first: impl FnMut(&str, &PreparedVariablePlan, Vec<String>) -> Result<(), Refusal>,
        latest: &Arc<LiveOutput>, terminal_repeat: bool) -> Result<StorageText, Refusal> {
        self.refresh_host(&mut snapshot);
        let reply = match value {
            Value::Text(reply) => Reply::Streamed {
                cumulative: reply.copy(budget).map_err(|error| compat(error, "output"))?,
                previous: match previous {
                    Some(shown) => output_text(shown, budget)?,
                    None if snapshot.mode.is_continue() => continue_base(&snapshot, budget, "output")?,
                    None => output_text("", budget)?,
                },
            },
            Value::Undefined => Reply::EmptyStream,
            _ => return Err(missing_output()),
        };
        let evaluation = match self.admit_output(&snapshot, port) {
            Ok(evaluation) => evaluation,
            // A repeated EOF already has a processed preview for the owner to close. Save any newer paid text.
            Err(error) if !terminal_repeat && matches!(value, Value::Text(_)) =>
                return raw_fallback(&snapshot, value, failed(error)?, budget, cancel, max_bytes),
            Err(error) => return Err(stage_error(error)),
        };
        let previous = previous.or_else(|| snapshot.history.messages.last().filter(|_| snapshot.mode.is_continue())
            .and_then(|row| row["data"].as_str())).unwrap_or_default();
        let stream = StreamPass { previous, replay, latest, terminal_repeat };
        let mut first = FirstChoice { save: &mut save_first, stored: false, inlays, progress };
        match self.run(&snapshot, evaluation, message_time, reply, Some(stream), budget, max_bytes, Some((port, cancel)), shown,
            Some(&mut commit_listener), &mut first, None) {
            // The scripts lost their page, so nothing processed holds the newest text.
            Err(Refusal::Failed(failure)) if lost_page(&failure) && !first.stored && !terminal_repeat && matches!(value, Value::Text(_)) =>
                raw_fallback(&snapshot, value, failure, budget, cancel, max_bytes),
            result => result,
        }
    }

    /// `hosts` carries the output scripts' page and cancellation, even without a plugin. A streamed run that fails at
    /// a plugin call leaves what the route shows for it in `shown`; a buffered run returns it with its fallback row.
    /// `stream` carries the last publication and, at a repeated EOF, the corresponding Lua result.
    fn run(&self, snapshot: &PreparationSnapshot, evaluation: Evaluation, message_time: u64, reply: Reply,
        mut stream: Option<StreamPass<'_>>, budget: &Budget, max_bytes: usize,
        hosts: Option<(Option<&HostPort>, &Cancellation)>, shown: &mut Option<Vec<u16>>,
        commit_listener: Option<&mut CommitListener<'_>>, first: &mut FirstChoice<'_>, raw_reply: Option<&Value>)
        -> Result<StorageText, Refusal> {
        let draws = self.draws();
        // Only a multiline reply can add variants.
        let multiline = matches!(reply, Reply::Multiline(_));
        let has_module_triggers = evaluation.output_modules();
        let output_lua = evaluation.output_lua(&snapshot.history.character);
        let has_output_trigger = has_module_triggers || super::triggers::has_card_output(&snapshot.history.character);
        let module_triggers = if has_module_triggers {
            super::modules::copy_triggers(&evaluation.modules, budget).map_err(stage_error)?
        } else {
            Vec::new()
        };
        let tokenizer_failure = evaluation.output_tokens.as_ref().map(|tokens| tokens.failure.clone());
        let runtime = super::rng::RunEntropy::new(&draws);
        let route_scripts = prepare::output_scripts_with_runtime(snapshot, &evaluation, budget, &runtime).map_err(stage_error)?;
        let (text, mut scripts) = route_scripts.for_response();
        scripts.set_output_limits(self.output_limits.clone());
        scripts.set_dynamic_assets(self.dynamic_assets(snapshot, &evaluation, budget, hosts.map(|(_, cancel)| cancel)).map_err(stage_error)?);
        let mut records = super::lua_admission::LuaRecords::buffered_output();
        let choices = match &reply { Reply::Multiline(outputs) => outputs.len(), Reply::EmptyStream => 0, _ => 1 };
        let empty_choices = multiline && choices == 0;
        let mut listener_passes = choices + usize::from(stream.is_none() && snapshot.mode.is_continue());
        let has_listener = choices != 0 && prepare::has_output_listener(snapshot, &evaluation);
        if has_listener {
            if stream.is_some() {
                records = stream_lua::records(self, snapshot, &evaluation, &runtime, message_time, budget).map_err(stage_error)?;
            } else {
                let seed = super::cbs::LuaSeed::capture(&evaluation.input, &evaluation.modules, runtime.rng.clone(),
                    runtime.clock.clone(), snapshot.host.as_ref(), budget).map_err(stage_error)?;
                records.set_seed(seed);
            }
            scripts.enable_lua_output();
        }
        let calls = if has_output_trigger { super::output_hosts::OutputHosts::capture(snapshot, evaluation.output_trigger_calls,
            self.lua_cache.clone(), &runtime.cut).map_err(stage_error)? } else { None };
        let (mut trigger_hosts, trigger_search) = calls.map_or((None, None), |(hosts, search)| (Some(hosts), search));
        let floor = evaluation.input.history.as_ref().map_or_else(|| snapshot.history.offset(), |history| history.floor());
        let output_at = (snapshot.history.total() - floor).checked_sub(usize::from(snapshot.mode.is_continue())).ok_or_else(missing_output)?;
        let expected_id = if stream.is_some() && snapshot.mode.is_continue() {
            snapshot.history.messages.last().and_then(|row| row["chatId"].as_str()).ok_or_else(missing_output)?
        } else { self.message_id.as_str() };
        let mut trigger_seed = (has_output_trigger && output_lua).then(|| Arc::new(OnceLock::new()));
        // A read-only Lua prefix keeps the complete chat's failure semantics even with a physical suffix.
        let keep_failed_variables = snapshot.history.explicit_window().is_none();
        let triggers = if has_output_trigger {
            let trigger = super::triggers::BufferedOutput::capture(&evaluation.input, evaluation.modules, has_module_triggers,
                evaluation.output_calls, keep_failed_variables, trigger_seed.clone(), snapshot.host.as_ref(), runtime, evaluation.output_tokens,
                self.redraw.clone().map(super::redraw::from_triggers), Some(self.output_limits.clone()), budget).map_err(stage_error)?;
            let trigger = if trigger_hosts.is_some() { trigger.with_calls(trigger_search) } else { trigger };
            let trigger = match (&stream, hosts) {
                (Some(pass), Some((_, cancel))) => trigger.with_gate(trigger_gate(pass.latest.clone(), cancel.clone(), expected_id.to_owned(), max_bytes)),
                _ => trigger,
            };
            Some(Box::new(trigger) as Box<dyn OutputTriggers + Send>)
        } else { None };
        let module_lua = evaluation.module_lua;
        let plugins = hosts.filter(|_| self.has_edit_output());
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
            history_start: floor,
            module_triggers,
            reply,
            continue_generation: snapshot.mode.is_continue(),
            generation_id: output_text(&self.message_id, budget)?,
            saying: output_text(snapshot.history.character["chaId"].as_str().unwrap_or_default(), budget)?,
            generation_info: Value::Undefined,
            prompt_info: Value::Undefined,
            finish_reasons: Vec::new(),
            settings: ResponseSettings {
                remove_incomplete_response: super::inputs::truth(&snapshot.root["removeIncompleteResponse"]),
            },
        }, ResponseStages {
            pass: PassPolicy::Defer,
            text: Box::new(text),
            scripts: Box::new(scripts),
            triggers,
            clock: Box::new(Fixed(message_time as f64)),
        });
        if let Some(history) = &evaluation.input.history { stage = stage.with_history(history.clone()); }
        let read_row = |row: &Value, with_variants: bool| {
            let get = |field: &[u8]| row.get(field, budget).map_err(|error| compat(error, "output"));
            if !matches!(get(b"chatId")?, Some(Value::Text(id)) if id.as_unicode() == Some(expected_id)) {
                return Err(missing_output());
            }
            let Some(Value::Text(data)) = get(b"data")? else { return Err(missing_output()); };
            let text = bounded_text(data, budget, max_bytes, "output")?;
            let variants = if with_variants { variant_texts(get(b"responseVariants")?, &self.message_id, budget, max_bytes)? } else { Vec::new() };
            Ok((text, variants))
        };
        // The output trigger can move the reply, so its row is where the stage follows it.
        let live_row = |stage: &ResponseStage, output: usize, failure: Option<&FailureDescriptor>, with_variants: bool| {
            let row = stage.output_message(budget).map_err(stage_error)?;
            match row.as_ref().filter(|_| output == stage.output_index().unwrap_or(output_at)) {
                Some(row) => read_row(row, with_variants),
                None => Err(failure.cloned().map_or_else(missing_output, Refusal::Failed)),
            }
        };
        let mut step = stage.start(budget);
        let mut output_records = super::lua_admission::LuaRecords::buffered_output();
        let mut trigger_checkpointed = false;
        let mut inline_choice = None;
        let mut image_failed = false;
        let mut plugin_failure = None;
        let mut reported = 0;
        let mut processed_choice = None;
        let mut listener_history = ListenerHistory::default();
        let mut commit_listener = commit_listener.filter(|_| has_listener || empty_choices);
        let mut writes = ListenerWrites {
            saved: preparation_effects::SavedResponse::new(expected_id, floor, (!empty_choices).then_some(output_at))
                .with_history(evaluation.input.history.clone(), budget),
            ..Default::default()
        };
        let mut listener_committed = false;
        let mut reads = waits::OutputReads::new(self.waits.as_ref(), snapshot, (!empty_choices).then_some(expected_id), budget).map_err(stage_error)?;
        // The records of the send once another writer changed the global variables.
        let (issued, mut switched) = (snapshot, None::<PreparationSnapshot>);
        let inlays = first.inlays;
        let utterance = |text: &Text| text.utf8_accounting_len(budget).is_ok_and(|length| length <= max_bytes)
            .then(|| preparation_effects::saved_text(text));
        let streaming = stream.is_some();
        let speak = |result: &Text| if let Some(speech) = self.speech.as_ref() {
            if let Some(text) = utterance(result) { speech(text, streaming); }
        };
        while let Ok(Step::NeedsHost(request)) = step {
            let snapshot = switched.as_ref().unwrap_or(issued);
            let edit_output = matches!(&request,
                HostRequest::Lua { mode: LuaMode::Script(ScriptMode::EditOutput), .. }
                | HostRequest::PluginHook { kind: PluginHookKind::Script(ScriptMode::EditOutput), .. });
            let input = match &request {
                HostRequest::Lua { payload: Value::Text(input), .. } | HostRequest::PluginHook { payload: Value::Text(input), .. } => Some(input),
                _ => None,
            };
            if stream.is_none() {
                first.progress.replace(ReplyProgress::read(&stage, input, *budget.limits(), max_bytes));
            } else if edit_output {
                first.progress.replace(input.and_then(|input| ReplyProgress::streamed(input, *budget.limits(), max_bytes)));
            }
            // Publish the completed batch before another listener sees the first reply or the page reads the chat.
            if let Some(commit) = commit_listener.as_deref_mut().filter(|_| edit_output) {
                let pending = stage.pending_effects();
                let moving = writes.saved.moving(pending);
                listener_committed |= writes.publish(snapshot, &pending[writes.cursor..], moving, true, commit, budget, max_bytes)?;
                writes.cursor = pending.len();
            }
            let completed = stage.buffered_results();
            let new_choice = edit_output && multiline && completed.len() > reported;
            // TS speaks each buffered result before the next one and before the output trigger. The commit of this wait
            // then shows it to the page.
            if !streaming && !new_choice {
                for index in reported..completed.len() { speak(stage.buffered_utterance(index)); }
                reported = completed.len();
            }
            let inline = stage.inline_wait();
            // Stop closes the store before the page returns. Save the paid answer, including any
            // completed substitutions, before each image and before a later candidate's listener.
            if inline.is_some() || (new_choice && completed.len() > 1 && inline_choice.is_some()) {
                let partial = || {
                    let text = stage.inline_partial(budget).map_err(stage_error)?;
                    bounded_text(&text, budget, max_bytes, "output")
                };
                let (text, variants) = if matches!(inline, Some((_, 0))) {
                    (partial()?, Vec::new())
                } else {
                    let (text, _) = live_row(&stage, stage.output_index().unwrap_or(output_at), None, false)?;
                    let mut variants = Vec::new();
                    let include_partial = inline.is_some_and(|(_, index)| inline_choice == Some(index));
                    if completed.len() > 1 || include_partial {
                        for choice in completed { variants.push(bounded_text(choice, budget, max_bytes, "output")?); }
                        if include_partial { variants.push(partial()?); }
                    }
                    (text, variants)
                };
                let pending = stage.pending_effects();
                if !trigger_checkpointed {
                    writes.save_before_edits(snapshot, stage.before_trigger(), pending, first, stream.is_none(),
                        |row| row.map_or_else(|| Ok((text.clone(), variants.clone())), |row| read_row(row, multiline)))?;
                }
                let plan = writes.finish(snapshot, pending)?;
                first.checkpoint(&text, &plan, variants)?;
                writes.saved.acknowledge(plan, snapshot);
                writes.cursor = pending.len();
                if let Some(pass) = &stream {
                    if !trigger_checkpointed && inline_choice.is_none() {
                        pass.latest.finish_emotions(emotion_names(pending), pass.terminal_repeat);
                    }
                    let shown = stage.inline_shown(budget).map_err(stage_error)?;
                    let shown = bounded_text(&shown, budget, max_bytes, "output")?;
                    if !pass.latest.publish_image_wait(text, shown, &inlays.borrow()) { return Err(Refusal::Cancelled); }
                } else {
                    if commit_listener.is_some() { writes.primary = Some(Arc::new(text)); }
                    listener_committed = true;
                }
                if let Some((_, index)) = inline {
                    inline_choice = Some(index);
                    let reply = first.inline_answer(request, snapshot, budget, hosts)?;
                    step = stage.resume(reply, budget);
                    continue;
                }
            }
            // Keep the spoken variant even if the next listener edits the stored first reply before the plugin runs.
            if new_choice {
                let mut primary = None;
                if reported == 0 {
                    let text = Arc::new(bounded_text(&completed[reported], budget, max_bytes, "output")?);
                    first.checkpoint(&text, &PreparedVariablePlan::default(), Vec::new())?;
                    if commit_listener.is_some() { writes.primary = Some(text.clone()); }
                    if inline_choice.is_none() { primary = Some(text); }
                }
                processed_choice = primary.or_else(|| utterance(stage.buffered_utterance(reported)).map(Arc::new));
                if let (Some(speech), Some(text)) = (&self.speech, processed_choice.as_deref()) { speech(text.clone(), false); }
                reported = completed.len();
            }
            // Another listener can wait for a dialog, so it follows the messages the earlier ones moved.
            if edit_output && first.stored && commit_listener.is_some() && writes.saved.moving(stage.pending_effects()) {
                if let Ok((text, _)) = live_row(&stage, stage.output_index().unwrap_or(output_at), None, false) {
                    let pending = stage.pending_effects();
                    let variants = first.progress.borrow().as_ref().map(|reply| reply.variants.clone()).unwrap_or_default();
                    writes.save_before_edits(snapshot, None, pending, first, false, |_| Ok((text.clone(), variants.clone())))?;
                    let plan = writes.finish(snapshot, pending)?;
                    if plan.reply_edits.is_some() || writes.primary.as_deref() != Some(&text) {
                        first.checkpoint(&text, &plan, variants)?;
                        writes.saved.acknowledge(plan, snapshot);
                        writes.primary = Some(Arc::new(text));
                        listener_committed = true;
                    }
                }
            }
            // Persist the parsed row before a trigger can block. Later waits only publish newly released effects.
            let trigger = stage.output_trigger_started();
            // The pause of a loop stores no more than the reply, which has its place before what others add meanwhile.
            let pausing = stage.pauses_loop();
            if pausing && !first.stored && !empty_choices {
                let (text, variants) = live_row(&stage, stage.output_index().unwrap_or(output_at), None, multiline)?;
                first.checkpoint(&text, &PreparedVariablePlan::default(), variants)?;
            }
            let mut checkpoint = |writes: &mut ListenerWrites, effects: &[ResponseEffect], initial: bool| -> Result<(), Refusal> {
                let moving = writes.saved.moving(stage.pending_effects());
                let plan = writes.plan(snapshot, effects, moving)?;
                if (initial && !empty_choices) || !plan.is_empty() {
                    if empty_choices {
                        // No generated row yet, but Stop must keep writes released before this wait.
                        let commit = commit_listener.as_deref_mut().ok_or_else(invalid_effects)?;
                        commit(&plan, None, true)?;
                    } else {
                        let (text, variants) = live_row(&stage, stage.output_index().unwrap_or(output_at), None, multiline)?;
                        first.checkpoint(&text, &plan, variants)?;
                    }
                    writes.saved.acknowledge(plan, snapshot);
                }
                if initial {
                    if let Some(edits) = writes.saved.moves(snapshot, stage.pending_effects()).map_err(|_| invalid_effects())? {
                        let (text, variants) = live_row(&stage, stage.output_index().unwrap_or(output_at), None, multiline)?;
                        let plan = PreparedVariablePlan { reply_edits: Some(edits), ..Default::default() };
                        first.checkpoint(&text, &plan, variants)?;
                        writes.saved.acknowledge(plan, snapshot);
                    }
                }
                Ok(())
            };
            if trigger && !pausing {
                let pending = stage.pending_effects();
                if !trigger_checkpointed || writes.cursor < pending.len() {
                    let released = &pending[writes.cursor..];
                    checkpoint(&mut writes, released, !trigger_checkpointed)?;
                    if let Some(pass) = stream.as_ref().filter(|_| !trigger_checkpointed) {
                        pass.latest.finish_emotions(emotion_names(pending), pass.terminal_repeat);
                    }
                    writes.cursor = pending.len();
                }
                trigger_checkpointed = true;
            }
            // Other edits of the reply than those of the trigger are stored with the first of its waits.
            let unedited = trigger_checkpointed || !stage.pending_effects().iter()
                .any(|effect| matches!(effect, ResponseEffect::Conversation(Effect::Message(_))));
            let mut globals_changed = false;
            step = match request {
                HostRequest::PluginHook { kind: PluginHookKind::Script(ScriptMode::EditOutput), payload } if plugins.is_some() => {
                    let Some((port, cancel)) = plugins else { unreachable!() };
                    let row = stream.as_ref().map(|_| self.plugin_stream_row(snapshot, message_time, budget)).transpose()?;
                    let (reply, failure) = plugin_output(payload, port, cancel, budget, ScriptProgress {
                        processed_choice: processed_choice.take().as_deref().map(String::as_str),
                        listener_committed: std::mem::take(&mut listener_committed),
                        transient: row.as_ref().zip(stream.as_ref().map(|pass| pass.previous)),
                        ..ScriptProgress::default()
                    }, Some(&mut writes.saved), |_, effect| stage.apply_committed_variable(&effect, budget))?;
                    // A handler can take as long as a model request.
                    reads.listen(&stage, snapshot, &mut writes, true, budget).map_err(stage_error)?;
                    listener_history.moved |= reads.hear(&mut stage, &mut records, budget).map_err(stage_error)?;
                    let next = stage.resume(reply, budget);
                    // The run ends at the reply it could not use, so a failed step names the plugin's cause.
                    if next.is_err() { plugin_failure = failure; }
                    next
                }
                mut request @ HostRequest::Lua { mode: LuaMode::Script(ScriptMode::EditOutput), .. } => {
                    let reply = if let Some(pass) = &mut stream {
                        let mut reply = stream_lua::terminal(self, request, snapshot, &mut records, module_lua.as_slice(),
                            pass.previous, pass.replay.take(), budget, hosts).map_err(stage_error)?;
                        reads.end_stream(&stage, snapshot, &mut writes, &mut reply, budget).map_err(stage_error)?;
                        reply
                    } else {
                        let HostRequest::Lua { view, .. } = &mut request else { unreachable!() };
                        listener_history.prepare(&stage, &mut records, snapshot, view, budget).map_err(stage_error)?;
                        reads.show(view, budget).map_err(stage_error)?;
                        let commit = commit_listener.as_deref_mut().ok_or_else(invalid_effects)?;
                        let mut failure = None;
                        let mut wait = |wait: LuaWait| {
                            let (released, awaited) = match wait {
                                LuaWait::Write(released) => (released, true),
                                LuaWait::Last(released) => (released, false),
                                LuaWait::Read { lore, .. } => return reads.listen(&stage, snapshot, &mut writes, lore, budget),
                            };
                            writes.lua_wait = true;
                            // The batch is still running. Its full journal reaches the stage only on return.
                            let effects: Vec<_> = released.into_iter().map(ResponseEffect::Conversation).collect();
                            let moving = writes.saved.moving(&effects);
                            listener_committed |= writes.publish(snapshot, &effects, moving, awaited, commit, budget, max_bytes).map_err(|error| {
                                failure = Some(error);
                                StageError::Invalid("lua-output-wait".into())
                            })?;
                            Ok(Vec::new())
                        };
                        let response = self.answer_lua(request, snapshot, &mut records, module_lua.as_slice(), budget,
                            self.output_listener_notice.clone(), self.redraw.as_ref(), hosts, Some(OutputWait { run: &mut wait, inlays }));
                        if let Some(error) = failure { return Err(error); }
                        response.map_err(stage_error)?.0
                    };
                    if let Some((Some(port), _)) = hosts { inlays.borrow_mut().extend(port.take_prepared_inlays()); }
                    listener_history.moved |= reads.hear(&mut stage, &mut records, budget).map_err(stage_error)?;
                    listener_passes -= 1;
                    let next = if stream.is_some() { stage.resume_stream_edit(reply, budget) }
                        else { stage.resume_buffered_edit_with_records(reply, budget) };
                    if listener_passes == 0 && next.is_ok() { drop(std::mem::take(&mut records)); }
                    next
                }
                // A trigger the output run calls by name runs as a manual one.
                mut request @ HostRequest::Lua { mode: LuaMode::Trigger(TriggerMode::Output | TriggerMode::Manual), .. } => {
                    drop(std::mem::take(&mut records));
                    if let Some(slot) = trigger_seed.take() {
                        let seed = slot.get().ok_or_else(|| stage_error(StageError::Invalid("lua-output-records".into())))?;
                        output_records.set_seed(seed.clone());
                        reads.seeded(&mut output_records, budget).map_err(stage_error)?;
                    }
                    let HostRequest::Lua { view, .. } = &mut request else { unreachable!() };
                    reads.show(view, budget).map_err(stage_error)?;
                    let mut failure = None;
                    let mut wait = |wait: LuaWait| {
                        let released = match wait {
                            LuaWait::Write(released) | LuaWait::Last(released) => released,
                            LuaWait::Read { edits, lore } => return reads.read(&stage, snapshot, &mut writes, unedited.then_some(&edits), lore, budget),
                        };
                        if !trigger_checkpointed { return Ok(Vec::new()); }
                        writes.lua_wait = true;
                        // The lorebook of the chat stays in the trigger's copy until it ends.
                        let effects: Vec<_> = released.into_iter()
                            .filter(|effect| !matches!(effect, Effect::ChatField { .. }))
                            .map(ResponseEffect::Conversation).collect();
                        checkpoint(&mut writes, &effects, false).map_err(|error| {
                            failure = Some(error);
                            StageError::Invalid("lua-output-wait".into())
                        })?;
                        Ok(Vec::new())
                    };
                    let response = stage.history(budget).and_then(|history|
                        output_records.prepare_output(snapshot, stage.character(), stage.conversation(), view, history.as_ref(), budget)
                    ).and_then(|_| {
                        self.answer_lua(request, snapshot, &mut output_records, &[], budget, self.output_trigger_notice.clone(), self.redraw.as_ref(), hosts,
                            Some(OutputWait { run: &mut wait, inlays }))
                    });
                    if let Some(error) = failure { return Err(error); }
                    if let Ok((HostReply::Lua(reply), _)) = &response { reads.rewritten(&reply.effects, &writes, budget).map_err(stage_error)?; }
                    globals_changed = reads.apply(&mut stage, &mut output_records, true, budget).map_err(stage_error)?;
                    match response {
                        Ok((reply, _)) => stage.resume(reply, budget),
                        Err(error) => Err(error),
                    }
                }
                request @ (HostRequest::Page(_) | HostRequest::Wait { .. }) if trigger => {
                    let image = matches!(request, HostRequest::Page(PageCall::Image { .. }));
                    let notice = matches!(request, HostRequest::Page(PageCall::Normal(_) | PageCall::Error(_)));
                    let next = answer_trigger(request, snapshot, budget, hosts).and_then(|reply| {
                        if image { record_image(inlays, &reply); }
                        if !notice {
                            reads.read(&stage, snapshot, &mut writes, unedited.then_some(&[]), true, budget)?;
                            globals_changed = reads.apply(&mut stage, &mut output_records, trigger_seed.is_none(), budget)?;
                        }
                        stage.resume(reply, budget)
                    });
                    image_failed = image && matches!(next, Err(StageError::Host(_)));
                    next
                }
                request if trigger && trigger_hosts.as_ref().is_some_and(|hosts| hosts.serves(&request)) => {
                    let calls = trigger_hosts.as_mut().expect("the guard found them");
                    hosts.ok_or(StageError::Cancelled).and_then(|(page, cancel)| {
                        let services = super::output_hosts::Services { host: self.lua_host.as_ref(), page, embedding: self.lua_embedding.as_deref(),
                            transport: self.lua_transport, cancel };
                        calls.answer(request, snapshot, &mut stage, &services, |stage, reply| {
                            reads.read(stage, snapshot, &mut writes, unedited.then_some(&[]), true, budget)?;
                            globals_changed = reads.apply(stage, &mut output_records, trigger_seed.is_none(), budget)?;
                            stage.resume(reply, budget)
                        })
                    })
                }
                HostRequest::Http(request) if trigger => {
                    let count = |cancel| super::output_count::answer_trigger(request, self.lua_transport, cancel, #[cfg(test)] self.count_origin.clone());
                    hosts.ok_or(StageError::Cancelled).and_then(|(_, cancel)| count(cancel)).and_then(|reply| stage.resume(reply, budget))
                }
                // RepeatBackSource is handled by the stage itself.
                request => stage.resume(HostReply::Unsupported(prepare::unanswered_name(&request)), budget),
            };
            if globals_changed {
                let [shared, own] = reads.globals.clone();
                let mut next = switched.take().unwrap_or_else(|| issued.clone());
                (next.root["globalChatVariables"], next.history.conversation["GLGlobalVariables"]) = (shared, own);
                switched = Some(next);
            }
        }
        let snapshot = switched.as_ref().unwrap_or(issued);
        // TS speaks each buffered result before the current-chat pass, or just the final snapshot of a stream.
        let speak_buffered = || {
            for index in reported..stage.buffered_results().len() { speak(stage.buffered_utterance(index)); }
        };
        let mut message = None;
        let mut emotion_view = None;
        // What a call of the output trigger threw, which the route shows.
        let thrown = match &step {
            Err(StageError::Host(text)) if stage.output_trigger_started() => Some(text.iter().copied().take(MAX_DIAGNOSTIC_UNITS).collect()),
            _ => None,
        };
        let (output, effects, failure, resend_chat, count) = match step {
            Ok(Step::Done(ResponseOutcome::Applied(applied))) => {
                if !applied.resend_chat {
                    // An explicit emotion only replaces classification. An image requires the original
                    // send's settings too, so enabling it during the main request cannot start a charge.
                    let source = if super::emotion::image_enabled(&snapshot.history.character) {
                        (applied.target == response::OutputTarget::Committed
                            && super::emotion::image_enabled(&self.snapshot.history.character)).then_some(&self.snapshot)
                    } else { (!applied.emotion_changed).then_some(snapshot) };
                    emotion_view = source.and_then(|source| {
                        // Include writes already checkpointed before another listener or a dialog.
                        let renamed = applied.effects.iter().rev().find_map(|effect| match effect {
                            ResponseEffect::Conversation(Effect::CharacterField { field, value }) if field.equals_ascii(b"name") => Some(value),
                            _ => None,
                        });
                        super::emotion::Pending::capture(source, &applied.result, renamed, &self.user_agent, budget)
                    });
                }
                if applied.target != response::OutputTarget::Committed {
                    let mut effects = writes.finish(snapshot, &applied.effects)?;
                    if applied.target == response::OutputTarget::Tail {
                        writes.saved.include_tail(snapshot, applied.output, &mut effects).map_err(|_| invalid_effects())?;
                    }
                    return Ok(StorageText { text: None, effects, failure: None, raw: false, igp: false, resend_chat: applied.resend_chat, message: None,
                        emotions: Vec::new(), emotion_view, count: None, variants: Vec::new() });
                }
                // For a stream, result is the final cumulative suffix before the prefix and output scripts.
                if stream.is_some() { speak(&applied.result); }
                else { speak_buffered(); }
                // Count the semantic result even if a later parser or output trigger edited the stored row.
                let count = super::output_count::request(snapshot, applied.result, budget);
                let (count, failure) = match count {
                    Ok(count) => (count, None),
                    Err(Refusal::Failed(failure)) => (None, Some(failure)),
                    Err(Refusal::Cancelled) => return Err(Refusal::Cancelled),
                };
                #[cfg(test)]
                let count = count.map(|count| count.send_to(self.count_origin.clone()));
                (applied.output, applied.effects, failure, applied.resend_chat, count)
            }
            // A listener or the output trigger removed the reply. What it left is stored, and the send ends as a changed
            // conversation.
            Ok(Step::Done(ResponseOutcome::Stale { result, effects })) => {
                let stored = match stage.before_trigger() {
                    Some(before) => {
                        if stream.is_some() { speak(&result); } else { speak_buffered(); }
                        Some(read_row(&before.message, multiline)?)
                    }
                    None if empty_choices => None,
                    None => {
                        if stream.is_none() { speak_buffered(); }
                        Some(first.progress.borrow().as_ref().map(|reply| (reply.text.clone(), reply.variants.clone())).ok_or_else(missing_output)?)
                    }
                };
                if let Some(stored) = stored.as_ref().filter(|_| !trigger_checkpointed) {
                    writes.save_before_edits(snapshot, stage.before_trigger(), &effects, first, stream.is_none(), |_| Ok(stored.clone()))?;
                }
                let emotions = if stream.is_some() && trigger_checkpointed { Vec::new() } else { emotion_names(&effects) };
                let mut effects = writes.finish(snapshot, &effects)?;
                let Some(edits) = &mut effects.reply_edits else { return Err(missing_output()) };
                edits.reply = None;
                let (text, variants) = stored.map_or((None, Vec::new()), |(text, variants)| (Some(text), variants));
                return Ok(StorageText { text, effects, failure: None, raw: false, igp: false, resend_chat: false, message: None,
                    emotions, emotion_view: None, count: None, variants });
            }
            // A failed stream edit keeps the last preview. A trigger can fail before its first wait.
            Err(error) if stream.is_some() && !stage.output_trigger_started() => return Err(match plugin_failure {
                Some(PluginFailure { cause, message }) => {
                    *shown = message;
                    Refusal::Failed(descriptor("plugin", Some(cause), Some("output")))
                }
                None => stage_error(error),
            }),
            Err(error) => match stage_error(error) {
                Refusal::Cancelled => return Err(Refusal::Cancelled),
                Refusal::Failed(failure) => {
                    speak_buffered();
                    let failure = match plugin_failure {
                        Some(PluginFailure { cause, message: shown }) => {
                            message = shown;
                            descriptor("plugin", Some(cause), Some("output"))
                        }
                        // Page exceptions may include private data. Keep only the failed operation.
                        None if image_failed => descriptor("stage", Some("trigger-image-failed"), Some("output")),
                        None => match tokenizer_failure.and_then(|slot| slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take()) {
                            Some(code) => descriptor("tokenizer", Some(&code), Some("output")),
                            None if thrown.is_some() => {
                                message = thrown;
                                descriptor("sdk", Some("trigger-error"), Some("output"))
                            }
                            None => {
                                message = lost_message(&failure);
                                failure
                            }
                        },
                    };
                    let mut effects = stage.take_effects();
                    let listener = records.failed_records();
                    let declined = !listener.is_empty() && failure.category == "unsupported-output" && !first.stored;
                    effects.extend(listener.into_iter().map(ResponseEffect::Conversation));
                    // A decline before the first listener returns leaves no appended row for the stage to recover.
                    if declined {
                        if let (Some(value), Some((_, cancel))) = (raw_reply, hosts) {
                            let mut output = raw_fallback(snapshot, value, failure, budget, cancel, max_bytes)?;
                            if let Some(text) = &output.text {
                                writes.save_before_edits(snapshot, None, &effects, first, stream.is_none(), |_| Ok((text.clone(), Vec::new())))?;
                            }
                            output.effects = writes.finish(snapshot, &effects)?;
                            return Ok(output);
                        }
                    }
                    // A restricted history window keeps chat edits as a draft until success. Character edits are immediate.
                    effects.extend(output_records.failed_records().into_iter()
                        .filter(|effect| keep_failed_variables || matches!(effect, Effect::CharacterField { .. }))
                        .map(ResponseEffect::Conversation));
                    if empty_choices && (!effects.is_empty() || trigger_checkpointed) {
                        return Ok(StorageText { text: None, effects: writes.finish(snapshot, &effects)?, failure: Some(failure),
                            raw: false, igp: false, resend_chat: false, message, emotions: Vec::new(), emotion_view: None,
                            count: None, variants: Vec::new() });
                    }
                    (stage.output_index().unwrap_or(output_at), effects, Some(failure), false, None)
                }
            },
            Ok(Step::NeedsHost(_)) => unreachable!("response host step was answered"),
        };
        let (text, variants) = live_row(&stage, output, failure.as_ref(), multiline)?;
        let emotions = if stream.is_some() && (trigger_checkpointed || inline_choice.is_some()) { Vec::new() } else { emotion_names(&effects) };
        if !trigger_checkpointed {
            writes.save_before_edits(snapshot, stage.before_trigger(), &effects, first, stream.is_none(),
                |row| row.map_or_else(|| Ok((text.clone(), variants.clone())), |row| read_row(row, multiline)))?;
        }
        let mut effects = writes.finish(snapshot, &effects)?;
        // A remote token count can still wait after the last image has been inserted.
        if inline_choice.is_some() && count.is_some() {
            if stream.is_none() { first.progress.replace(Some(ReplyProgress { text: text.clone(), variants: variants.clone() })); }
            first.checkpoint(&text, &effects, variants.clone())?;
            effects = PreparedVariablePlan::default();
            if let Some(pass) = &stream {
                if !pass.latest.publish_pass(text.clone(), Vec::new(), &inlays.borrow()) { return Err(Refusal::Cancelled); }
            }
        }
        Ok(StorageText { text: Some(text), effects, failure, raw: false, resend_chat, igp: super::igp::enabled(&snapshot.root), message, emotions, emotion_view, count, variants })
    }
}

/// Track only storage acknowledgements. The stage retains every edit for later listeners and the original Continue base.
#[derive(Default)]
struct ListenerWrites {
    saved: preparation_effects::SavedResponse,
    cursor: usize,
    primary: Option<Arc<String>>,
    lua_wait: bool,
}

impl ListenerWrites {
    /// Stores the reply before edits that move messages, which another writer's change to the conversation can still
    /// refuse. `pending` are all the effects of the reply, `before` the reply as the output trigger found it.
    fn save_before_edits(&mut self, snapshot: &PreparationSnapshot, before: Option<&BeforeTrigger>, pending: &[ResponseEffect],
        first: &mut FirstChoice<'_>, buffered: bool, read: impl FnOnce(Option<&Value>) -> Result<(String, Vec<String>), Refusal>) -> Result<(), Refusal> {
        let end = before.map_or(pending.len(), |before| before.effects);
        if self.cursor > end || self.saved.moves(snapshot, pending).map_err(|_| invalid_effects())?.is_none() { return Ok(()); }
        let plan = self.plan(snapshot, &pending[self.cursor..end], true)?;
        let (text, variants) = read(before.map(|before| &before.message))?;
        if buffered { first.progress.replace(Some(ReplyProgress { text: text.clone(), variants: variants.clone() })); }
        first.checkpoint(&text, &plan, variants)?;
        self.saved.acknowledge(plan, snapshot);
        self.cursor = end;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn publish(&mut self, snapshot: &PreparationSnapshot, pending: &[ResponseEffect], moving: bool, awaited: bool, commit: &mut CommitListener<'_>,
        budget: &Budget, max_bytes: usize) -> Result<bool, Refusal> {
        if pending.is_empty() { return Ok(false); }
        let (plan, primary) = self.saved.listener(snapshot, pending, self.primary.is_some(), moving)
            .map_err(|_| invalid_effects())?;
        let changed = primary.map(|data| bounded_text(data, budget, max_bytes, "output")).transpose()?
            .filter(|text| Some(text) != self.primary.as_deref());
        let publish = (!plan.is_empty() || changed.is_some())
            && commit(&plan, changed.as_ref().or(self.primary.as_deref()).map(String::as_str), awaited)?;
        if publish {
            self.saved.acknowledge(plan, snapshot);
            if let Some(text) = changed { self.primary = Some(Arc::new(text)); }
        }
        Ok(publish)
    }

    /// What `effects`, all the effects of the reply, still have to store.
    fn finish(&self, snapshot: &PreparationSnapshot, effects: &[ResponseEffect]) -> Result<PreparedVariablePlan, Refusal> {
        let mut plan = self.plan(snapshot, &effects[self.cursor..], self.saved.moving(effects))?;
        plan.reply_edits = self.saved.moves(snapshot, effects).map_err(|_| invalid_effects())?;
        Ok(plan)
    }

    fn plan(&self, snapshot: &PreparationSnapshot, effects: &[ResponseEffect], moving: bool) -> Result<PreparedVariablePlan, Refusal> {
        let mut plan = self.saved.finish(snapshot, effects, moving).map_err(|_| invalid_effects())?;
        // Lua returns its whole journal for later trigger reads. Omit names whose last write
        // already matches the durable value, including when a later DSL wait drains them.
        if self.lua_wait && plan.malformed_scriptstate.is_none() {
            let mut seen = std::collections::BTreeSet::new();
            for (name, value) in plan.assignments.iter().rev() {
                if !seen.insert(name) { continue; }
                let key = format!("${name}");
                if plan.original[&key].as_ref() == (!plan.removed.contains(name)).then_some(value) {
                    plan.original.remove(&key);
                    plan.removed.remove(name);
                }
            }
            plan.assignments.retain(|(name, _)| plan.original.contains_key(&format!("${name}")));
        }
        Ok(plan)
    }
}

fn invalid_effects() -> Refusal {
    Refusal::Failed(descriptor("invalid", Some("output-effects"), Some("output")))
}

/// Each pass gets a fresh Lua overlay. Rebuild the shared snapshot after a commit or record edit,
/// otherwise carry just the last edit to each row.
#[derive(Default)]
struct ListenerHistory {
    seen: usize,
    /// Another writer changed the variables or a field.
    moved: bool,
    edits: std::collections::BTreeMap<usize, usize>,
}

impl ListenerHistory {
    fn prepare(&mut self, stage: &ResponseStage, records: &mut super::lua_admission::LuaRecords,
        snapshot: &PreparationSnapshot, view: &mut risunest_ir::stage::LuaView, budget: &Budget) -> Result<(), StageError> {
        let pending = stage.pending_effects();
        if pending.is_empty() && !self.moved { return Ok(()); }
        let mut rebase = false;
        let mut fields = Vec::new();
        for (position, effect) in pending.iter().enumerate().skip(self.seen) {
            match effect {
                ResponseEffect::Conversation(edit @ Effect::CharacterField { .. }) => fields.push(edit),
                ResponseEffect::Conversation(edit @ Effect::ChatField { field, .. }) if field.equals_ascii(b"localLore") => fields.push(edit),
                ResponseEffect::AppendMessage(_) | ResponseEffect::SetMessage { .. }
                | ResponseEffect::Conversation(Effect::ChatField { .. }) => rebase = true,
                ResponseEffect::Conversation(Effect::Message(MessageEdit::SetData { index, .. })) => {
                    self.edits.insert(*index as usize, position);
                }
                ResponseEffect::Conversation(Effect::Message(_)) => rebase = true,
                _ => {}
            }
        }
        let history = stage.history(budget)?;
        if rebase || !fields.is_empty() || (history.is_some() && !self.edits.is_empty()) {
            records.rebase_listener(stage.conversation(), &fields, history.as_ref(), budget)?;
            self.edits.clear();
        }
        self.seen = pending.len();
        records.prepare_output(snapshot, stage.character(), stage.conversation(), view, history.as_ref(), budget)?;
        for &position in self.edits.values() {
            let ResponseEffect::Conversation(edit) = &pending[position] else { unreachable!() };
            view.effects.push(edit.copy(budget)?);
        }
        Ok(())
    }
}

/// The candidate texts of the response variants the stage committed on the output row. The store builds the stored
/// candidates from its own row, as `precomputedResponseVariants` builds them from the row TS appended.
fn variant_texts(variants: Option<&Value>, message_id: &str, budget: &Budget, max_bytes: usize) -> Result<Vec<String>, Refusal> {
    let Some(variants) = variants else { return Ok(Vec::new()) };
    fn get<'a>(value: &'a Value, field: &[u8], budget: &Budget) -> Result<Option<&'a Value>, Refusal> {
        value.get(field, budget).map_err(|error| compat(error, "output"))
    }
    // Continue inherits the old group until the stage commits two or more results under the new chatId.
    if !matches!(get(variants, b"groupId", budget)?, Some(Value::Text(id)) if id.as_unicode() == Some(message_id)) {
        return Ok(Vec::new());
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

// Dropping the guard applies a deferred Stop after the open dialog or timer and before the next effect.
fn answer_trigger(request: HostRequest, snapshot: &PreparationSnapshot, budget: &Budget,
    hosts: Option<(Option<&HostPort>, &Cancellation)>) -> Result<HostReply, StageError> {
    use futures::executor::block_on;
    use super::preparation_owner::{trigger_page_call, trigger_wait};
    let (page, cancel) = hosts.ok_or(StageError::Cancelled)?;
    let active = super::owner::OutputLua::begin(cancel);
    let reply = match request {
        HostRequest::Page(call) => {
            if active.stop_requested() { return Err(StageError::Cancelled); }
            let Some(port) = page else { return Err(page_lost()); };
            let call = HostCall::page(call, Some(&snapshot.history.character), budget)?;
            let image = matches!(call, HostCall::Image { .. });
            let send = || block_on(trigger_page_call(port, call, cancel, budget));
            let answer = if image { active.image(send).ok_or(StageError::Cancelled)? } else { send() };
            match answer {
                Err(StageError::Cancelled) if !cancel.is_cancelled() && !active.stop_requested() => return Err(page_lost()),
                answer => answer,
            }
        }
        HostRequest::Wait { milliseconds } => block_on(trigger_wait(milliseconds, cancel, budget)).map_err(StageError::from),
        request => return Err(prepare::unanswered(&request)),
    };
    drop(active);
    budget.check()?;
    reply
}

const PLUGIN_LOST: &str = "Plugin sandbox terminated";
const PAGE_LOST: &str = "page-lost";

/// The page went away while an output script waited for it. The script fails and the paid reply stays.
pub(super) fn page_lost() -> StageError { StageError::Invalid(PAGE_LOST.into()) }

pub(super) fn lost_page(failure: &FailureDescriptor) -> bool { failure.category == "plugin" && failure.detail.as_deref() == Some("lost") }

/// What the route shows for a step that its page never answered.
pub(super) fn lost_message(failure: &FailureDescriptor) -> Option<Vec<u16>> {
    lost_page(failure).then(|| PLUGIN_LOST.encode_utf16().collect())
}

/// The settings now need messages this send did not read.
pub(super) const HISTORY_WITHHELD: &str = "history-withheld";
pub(super) const MAX_DIAGNOSTIC_UNITS: usize = 4096;

// Why an `editoutput` call failed, and the text the route shows for it when that is not a fixed text.
struct PluginFailure {
    cause: &'static str,
    message: Option<Vec<u16>>,
}

/// One `editoutput` chain over `payload` in the WebView. The response worker owns its thread, so it waits here; Stop
/// ends the wait at once and the WebView drops what the handler returns later.
fn plugin_output(payload: Value, port: Option<&HostPort>, cancel: &Cancellation, budget: &Budget,
    mut progress: ScriptProgress<'_>, saved: Option<&mut preparation_effects::SavedResponse>,
    mut committed: impl FnMut(&str, Effect) -> Result<(), StageError>)
    -> Result<(HostReply, Option<PluginFailure>), Refusal> {
    let failed = |message: &str, cause, shown: bool| -> Result<(HostReply, Option<PluginFailure>), Refusal> {
        Ok((HostReply::Failed { message: output_text(message, budget)? },
            Some(PluginFailure { cause, message: shown.then(|| message.encode_utf16().collect()) })))
    };
    let Value::Text(text) = payload else { return Err(Refusal::Failed(descriptor("invalid", Some("plugin-hook-payload"), Some("output")))) };
    let Some(port) = port else { return failed(PLUGIN_LOST, "lost", true) };
    let call = HostCall::Script { mode: output_text("editoutput", budget)?, text };
    let variables = progress.transient.map(|_| ScriptVariables::default());
    progress.variables = variables.clone();
    let answer = futures::executor::block_on(port.call_script(call, cancel, budget, progress));
    budget.check().map_err(|error| compat(error, "output"))?;
    if let Some(variables) = variables {
        let receipt = variables.take();
        for (key, value) in &receipt.changes {
            let Some(name) = key.strip_prefix('$') else { continue };
            let value = match value {
                Some(value) => prepare::stored_scalar(value, budget).map_err(|error| compat(error, "output"))?,
                None => Value::Undefined,
            };
            committed(key, Effect::ChatVariable { name: output_text(name, budget)?, value }).map_err(stage_error)?;
        }
        // Preview writes are already in the fresh terminal snapshot. Only the terminal pass can rewrite stale rows.
        if let Some(saved) = saved { saved.apply_committed_changes(receipt); }
    }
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
        HostAnswer::Limit | HostAnswer::RequestLimit => failed("plugin-limit", "limit", false),
        HostAnswer::Fallback { .. } | HostAnswer::Invalid => failed("plugin-result", "result", false),
    }
}

struct PreviewListener {
    lua: stream_lua::Preview,
    seed: super::cbs::RouteText,
}

struct PreviewPlugins {
    port: Option<Arc<HostPort>>,
    cancel: Cancellation,
    row: StreamRow,
}

pub(super) struct StreamPreview {
    text: super::scripts::SharedText,
    scripts: super::scripts::ResponseScripts,
    budget: Budget,
    index: usize,
    prefix: Option<Arc<Text>>,
    repeat_back: Option<(Option<usize>, HostReply)>,
    listener: Option<Box<PreviewListener>>,
    // The port and Stop of the sampled `editoutput` handlers each processed snapshot calls.
    plugins: Option<PreviewPlugins>,
    // What the route shows for the plugin call a failed snapshot ended at.
    message: Option<Vec<u16>>,
    remove_incomplete_response: bool,
}

impl StreamPreview {
    pub(super) fn take_message(&mut self) -> Option<Vec<u16>> { self.message.take() }

    pub(super) fn prefix(&self) -> Option<&Text> { self.prefix.as_deref() }

    pub(super) fn shared_prefix(&self) -> Option<Arc<Text>> { self.prefix.clone() }

    pub(super) fn into_replay(self, graph: Option<&PreparedVariablePlan>) -> Option<StreamReplay> {
        self.listener.and_then(|listener| listener.lua.into_replay(graph))
    }

    pub(super) fn process(&mut self, value: &Value, max_bytes: usize, previous: Option<&str>, graph: Option<&PreparedVariablePlan>)
        -> Result<(String, Vec<String>), Refusal> {
        let budget = &mut self.budget;
        let has_listener = self.listener.is_some();
        // Each shown text of a long reply runs the scripts again.
        budget.restart_interval().map_err(|error| compat(error, "output"))?;
        let Value::Text(cumulative) = value else { return Err(missing_output()); };
        if let Some(graph) = graph {
            for (name, value) in &graph.assignments {
                let value = prepare::stored_scalar(value, budget).map_err(|error| compat(error, "output"))?;
                let effect = Effect::ChatVariable { name: output_text(name, budget)?, value };
                self.text.apply(&effect, budget).map_err(stage_error)?;
                if let Some(listener) = &mut self.listener {
                    listener.seed.apply(&effect, budget).map_err(stage_error)?;
                    listener.lua.acknowledge([(format!("${name}"), effect)].into());
                }
            }
        }
        let mut step = response::stream_snapshot_run(&mut self.scripts, cumulative, self.index, self.remove_incomplete_response,
            self.prefix.as_deref(), budget)
            .map_err(stage_error)?;
        let previous = previous.or_else(|| self.prefix.as_deref().and_then(Text::as_unicode)).unwrap_or_default();
        let mut edited_source = None;
        let mut moved = false;
        let mut restore = false;
        if let Some(listener) = &mut self.listener {
            let Step::NeedsHost(request @ HostRequest::Lua { mode: LuaMode::Script(ScriptMode::EditOutput), .. }) = step
                else { return Err(stage_error(StageError::Invalid("stream-snapshot-lua".into()))) };
            let (reply, effects) = listener.lua.answer(request, previous, budget).map_err(stage_error)?;
            // Lua writes are visible to this run's CBS and repeat-back rules only.
            for effect in effects {
                self.text.apply(effect, budget).map_err(stage_error)?;
                moved |= matches!(effect, Effect::Message(edit) if !matches!(edit, MessageEdit::SetData { .. }));
                if moved { continue; }
                if let (Some((Some(row), _)), Effect::Message(MessageEdit::SetData { index, data: Value::Text(data) })) =
                    (&self.repeat_back, effect) {
                    if *index == *row as f64 { edited_source = Some(data); }
                }
            }
            restore = !effects.is_empty();
            step = self.scripts.resume(reply, budget).map_err(stage_error)?;
        }
        let mut committed = std::collections::BTreeMap::new();
        let processed = loop {
            step = match (step, &self.plugins) {
                (Step::NeedsHost(HostRequest::PluginHook { kind: PluginHookKind::Script(ScriptMode::EditOutput), payload }),
                    Some(plugins)) => {
                    let (reply, failure) = plugin_output(payload, plugins.port.as_deref(), &plugins.cancel, budget, ScriptProgress {
                        transient: Some((&plugins.row, previous)),
                        ..ScriptProgress::default()
                    }, None, |key, effect| {
                        self.text.apply(&effect, budget)?;
                        if has_listener { committed.insert(key.to_owned(), effect); }
                        Ok(())
                    })?;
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
                    let reply = match (edited_source, &self.repeat_back) {
                        (Some(source), _) | (_, Some((_, HostReply::Value(Value::Text(source))))) =>
                            HostReply::Value(Value::Text(source.copy(budget).map_err(|error| compat(error, "output"))?)),
                        (_, Some((_, HostReply::Failed { message }))) =>
                            HostReply::Failed { message: message.copy(budget).map_err(|error| compat(error, "output"))? },
                        _ => return Err(stage_error(StageError::Invalid("stream-snapshot-source".into()))),
                    };
                    self.scripts.resume(reply, budget).map_err(stage_error)?
                }
                (step, _) => break response::stream_snapshot_text(step).map_err(stage_error)?,
            };
        };
        let display = bounded_text(&processed, budget, max_bytes, "output")?;
        if let Some(listener) = &mut self.listener {
            for effect in committed.values() { listener.seed.apply(effect, budget).map_err(stage_error)?; }
            listener.lua.acknowledge(committed);
            if restore { self.text.reset(Box::new(listener.seed.clone())); }
        }
        let slot = Effect::Message(MessageEdit::SetData { index: self.index as f64, data: Value::Text(output_text(&display, budget)?) });
        self.text.apply(&slot, budget).map_err(stage_error)?;
        Ok((display, self.scripts.emotion_names()))
    }
}

fn failed(error: StageError) -> Result<FailureDescriptor, Refusal> {
    match stage_error(error) {
        Refusal::Failed(failure) => Ok(failure),
        cancelled => Err(cancelled),
    }
}

pub(super) enum Previewed {
    Ready(StreamPreview),
    /// The text a continued row starts with.
    Withheld(Option<Arc<Text>>),
}

pub(super) fn withheld_text(prefix: Option<&Text>, value: &Value, limits: Limits, cancel: &Cancellation, max_bytes: usize) -> Result<String, Refusal> {
    let budget = Budget::new(limits, cancel.flag()).map_err(|error| compat(error, "output"))?;
    let Value::Text(received) = value else { return Err(missing_output()) };
    let combined;
    let received = match prefix {
        Some(prefix) => {
            let mut text = prefix.copy(&budget).map_err(|error| compat(error, "output"))?;
            text.append(received).map_err(|error| compat(error, "output"))?;
            combined = text;
            &combined
        }
        None => received,
    };
    let text = received.trim(&budget).map_err(|error| compat(error, "output"))?;
    bounded_text(&text, &budget, max_bytes, "output")
}

/// All that a stream received, as a reply without output scripts would store it.
pub(super) fn received_text(snapshot: &PreparationSnapshot, value: &Value, limits: Limits, cancel: &Cancellation, max_bytes: usize) -> Result<String, Refusal> {
    let prefix = if snapshot.mode.is_continue() {
        let budget = Budget::new(limits, cancel.flag()).map_err(|error| compat(error, "output"))?;
        Some(continue_base(snapshot, &budget, "output")?)
    } else { None };
    withheld_text(prefix.as_ref(), value, limits, cancel, max_bytes)
}

fn continue_base(snapshot: &PreparationSnapshot, budget: &Budget, stage: &str) -> Result<Text, Refusal> {
    let row = snapshot.history.messages.last().ok_or_else(missing_output)?;
    let base = prepare::stored_scalar(&row["data"], budget).and_then(|value| value.stored_text(budget))
        .map_err(|error| compat(error, stage))?;
    match base {
        Some(base) => Ok(base),
        None => Text::from_str("", budget).map_err(|error| compat(error, stage)),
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
        let mut text = continue_base(snapshot, &budget, "fallback")?;
        text.append(input).map_err(|error| compat(error, "fallback"))?;
        combined = text;
        &combined
    } else { input };
    let text = input.trim(&budget).map_err(|error| compat(error, "fallback"))?;
    let text = bounded_text(&text, &budget, max_bytes, "fallback")?;
    let message = lost_message(&failure);
    Ok(StorageText { text: Some(text), effects: PreparedVariablePlan::default(), failure: Some(failure), raw: true, igp: false, resend_chat: false, message,
        emotions: Vec::new(), emotion_view: None, count: None, variants: Vec::new() })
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
        StageError::Invalid(name) if name == PAGE_LOST => Refusal::Failed(descriptor("plugin", Some("lost"), Some("output"))),
        StageError::Invalid(name) | StageError::History(name) => Refusal::Failed(descriptor("invalid", Some(&name), Some("output"))),
        _ => Refusal::Failed(descriptor("stage", None, Some("output"))),
    }
}
