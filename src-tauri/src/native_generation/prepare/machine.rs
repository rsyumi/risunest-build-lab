//! The prompt machine and the stages that serve it.

use super::*;
use super::super::{owner_response::MAX_DIAGNOSTIC_UNITS, redraw::{self, Redraws}, request_triggers::RequestView};

/// The name of a request that the owner of a run never answers.
pub(in crate::native_generation) fn unanswered_name(request: &HostRequest) -> Cow<'static, str> {
    Cow::Borrowed(match request {
        HostRequest::Lua { .. } => "lua-request",
        _ => "host-request",
    })
}

/// The failure of a run that asks for something its owner never answers.
pub(in crate::native_generation) fn unanswered(request: &HostRequest) -> StageError { StageError::Invalid(unanswered_name(request)) }

pub(super) fn preparation_error(error: StageError, failure: &TokenizerFailure) -> PreparationError {
    if let Some(code) = failure.lock().unwrap_or_else(PoisonError::into_inner).take() { return PreparationError::Tokenizer(code); }
    match error {
        StageError::Unsupported(name) => PreparationError::Unsupported(name.into_owned()),
        StageError::Invalid(name) | StageError::History(name) => PreparationError::Invalid(name.into_owned()),
        StageError::Limit(name) => PreparationError::Invalid(format!("limit:{name}")),
        StageError::Cancelled => PreparationError::Invalid("cancelled".into()),
        _ => PreparationError::Invalid("stage".into()),
    }
}

pub(super) fn evaluation(snapshot: &PreparationSnapshot) -> Result<(Budget, Evaluation), PreparationError> {
    let capture = || -> Result<(Budget, Evaluation), StageError> {
        let budget = Budget::new(PREPARATION_LIMITS, Arc::new(AtomicBool::new(false)))?;
        let evaluation = evaluation_with_budget(snapshot, &budget)?;
        Ok((budget, evaluation))
    };
    capture().map_err(|error| preparation_error(error, &TokenizerFailure::default()))
}

pub(super) fn evaluation_with_budget(snapshot: &PreparationSnapshot, budget: &Budget) -> Result<Evaluation, StageError> { let _span = risunest_ir::span!("prep.evaluation");
    Evaluation::capture(prompt_input(snapshot, budget)?, budget)
}

pub(super) struct Machine {
    pub(super) outcome: Result<PromptOutcome, PreparationError>,
    pub(super) effects: Vec<Effect>,
    pub(super) made: Vec<(usize, u64)>,
    pub(super) text: Option<SharedText>,
    pub(super) bias_counter: Option<GenerationCounter>,
    pub(super) schema: Option<RequestSchema>,
}

#[derive(Default)]
struct MachineTrace {
    failure: TokenizerFailure,
    bias_counter: Option<GenerationCounter>,
    lua_init_failed: bool,
    inlay_failed: bool,
    /// The reason for resuming with Cancelled so the machine returns its pending effects.
    host_stop: Option<PreparationError>,
    trigger_llm_failed: bool,
    memory_cut: super::rng::DependencyCut,
    /// Why the plugin call this core yielded last failed, and whether its message is shown.
    plugin_failure: Option<(&'static str, bool)>,
    /// Set while a counter waits on the Google count API.
    count_http: Arc<AtomicBool>,
    /// The run's CBS processor, which the request's own CBS reads after the machine finishes.
    text: Option<SharedText>,
    schema: Option<RequestSchema>,
    /// How many effects the machine had made at a host request, and when it asked.
    made: Vec<(usize, u64)>,
    /// The display refreshes of trigger effects the owner has not passed on.
    redraws: Arc<Mutex<Redraws>>,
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

    // An init error of trigger Lua or a throw of its model: TS throws out of `runTrigger`, and the send fails with what it stored.
    fn trigger_error(&self, message: &[u16]) -> Option<PreparationError> {
        let cause = if self.trigger_llm_failed { PreparationError::TRIGGER_LLM }
            else if self.lua_init_failed { PreparationError::TRIGGER_ERROR }
            else { return None };
        Some(PreparationError::Trigger { cause: cause.into(), message: String::from_utf16_lossy(&message[..message.len().min(MAX_DIAGNOSTIC_UNITS)]) })
    }

    fn error(&self, error: StageError) -> PreparationError {
        if let Some(error) = self.plugin_error(&error) { return error; }
        if let (StageError::Cancelled, Some(reason)) = (&error, &self.host_stop) { return reason.clone(); }
        if let StageError::Host(message) = &error {
            if self.inlay_failed { return PreparationError::Inlay(String::from_utf16_lossy(message)); }
            if let Some(error) = self.trigger_error(message) { return error; }
        }
        match error {
            StageError::Host(message) if self.memory_cut.started() => PreparationError::Memory(String::from_utf16_lossy(&message)),
            error => match memory_failure(&error) { Some(failure) => failure, None => preparation_error(error, &self.failure) },
        }
    }
}

pub(in crate::native_generation) struct MachineCore {
    pub(in crate::native_generation) image_input: bool,
    machine: PromptMachine,
    trace: MachineTrace,
    pub(in crate::native_generation) module_lua: Arc<OwnedVec<(Text, bool)>>,
    lua_seed: Option<LuaSeed>,
}

pub(in crate::native_generation) struct RawMachineCompletion {
    pub(in crate::native_generation) outcome: Result<PromptOutcome, StageError>,
    pub(in crate::native_generation) effects: Vec<Effect>,
    trace: MachineTrace,
}

pub(in crate::native_generation) enum CoreYield {
    NeedsHost { core: MachineCore, request: HostRequest },
    Done(RawMachineCompletion),
}

impl CoreYield {
    pub(in crate::native_generation) fn take_redraws(&self) -> Vec<Option<Value>> {
        let trace = match self { Self::NeedsHost { core, .. } => &core.trace, Self::Done(done) => &done.trace };
        std::mem::take(&mut *trace.redraws.lock().unwrap_or_else(PoisonError::into_inner)).rows
    }
}

impl MachineCore {
    pub(in crate::native_generation) fn waiting_on_summary(&self) -> bool {
        self.trace.memory_cut.pending(Dependency::Summary) || self.waiting_on_hypa_v3_summary()
    }
    // The prompt machine has applied Start variable writes before yielding its model request.
    pub(in crate::native_generation) fn auxiliary_schema(&mut self) -> Option<&mut RequestSchema> {
        self.trace.schema.as_mut()
    }
    pub(in crate::native_generation) fn waiting_on_hypa_v3_summary(&self) -> bool { self.trace.memory_cut.pending(Dependency::HypaV3Summary) }
    pub(in crate::native_generation) fn queued_hypa_v3(&self) -> Option<usize> { self.trace.memory_cut.queued_hypa_v3() }
    pub(in crate::native_generation) fn waiting_on_hypa_v3_embedding(&self) -> bool { self.trace.memory_cut.pending(Dependency::HypaV3Embedding) }
    pub(in crate::native_generation) fn waiting_on_local_embedding(&self) -> bool {
        self.trace.memory_cut.pending(Dependency::LocalEmbedding) || self.waiting_on_hypa_v3_embedding()
            || self.waiting_on_trigger_search()
    }
    pub(in crate::native_generation) fn waiting_on_memory_http(&self) -> bool {
        self.trace.memory_cut.pending(Dependency::Summary) || self.trace.memory_cut.pending(Dependency::Embedding)
            || self.waiting_on_hypa_v3_embedding() || self.waiting_on_trigger_search()
    }
    pub(in crate::native_generation) fn waiting_on_trigger_search(&self) -> bool { self.trace.memory_cut.pending(Dependency::TriggerSearch) }
    pub(in crate::native_generation) fn waiting_on_count(&self) -> bool { self.trace.count_http.load(Ordering::Acquire) }

    const TRIGGER_LLM_FAILED: &'static str = "Trigger model request failed";
    pub(in crate::native_generation) fn trigger_llm_limit(&mut self) {
        self.trace.host_stop = Some(PreparationError::Trigger { cause: PreparationError::TRIGGER_LLM.into(), message: Self::TRIGGER_LLM_FAILED.into() });
    }
    /// A throw ends the trigger, and the send shows its text.
    pub(in crate::native_generation) fn served_trigger_llm(&mut self, reply: &HostReply) {
        self.trace.trigger_llm_failed |= matches!(reply, HostReply::Failed { .. });
    }
    /// The conversation the pending model request reads. A summary follows the start trigger, whose message edits are
    /// stored by then, while the trigger's own request precedes them.
    pub(in crate::native_generation) fn request_view(&mut self) -> RequestView {
        let in_trigger = !self.waiting_on_summary();
        let mut writes = self.machine.take_changes();
        if in_trigger { writes.retain(super::request_triggers::stored_at_once); }
        RequestView { records: None, writes, in_trigger }
    }
    /// How the start trigger waits for the request this core yielded last, or none for a request of another stage.
    pub(in crate::native_generation) fn trigger_wait(&mut self) -> Option<TriggerWait> { self.machine.take_trigger_wait() }
    /// Tells the start trigger what [`PromptMachine::observe`] takes, before its request is resumed.
    pub(in crate::native_generation) fn observe(&mut self, stored: bool, changed: Vec<Effect>, budget: &Budget) -> Result<(), StageError> {
        // The counted effects are gone with the stored variables, and the remaining ones have no time.
        if stored { self.trace.made.clear(); }
        let read = super::super::wait_reads::beside_trigger(&changed);
        if let Some(seed) = self.lua_seed.as_mut().filter(|_| !read.is_empty()) { seed.apply(&read, budget)?; }
        self.machine.observe(stored, changed);
        Ok(())
    }
    pub(in crate::native_generation) fn seed_lua(&mut self, records: &mut super::lua_admission::LuaRecords) {
        if let Some(seed) = self.lua_seed.take() { records.set_seed(seed); }
    }
    /// Records that the owned run's Lua thread answered the request this core yielded last.
    pub(in crate::native_generation) fn served_lua(&mut self, reply: &HostReply) {
        if matches!(reply, HostReply::Failed { .. }) { self.trace.lua_init_failed = true; }
    }
    /// Records why the plugin call this core yielded last failed; `shown` keeps the reply's message for the route.
    pub(in crate::native_generation) fn plugin_failed(&mut self, cause: &'static str, shown: bool) {
        self.trace.plugin_failure = Some((cause, shown));
    }
    pub(in crate::native_generation) fn inlay_stopped(&mut self) {
        self.trace.host_stop = Some(PreparationError::Invalid("inlay-stopped".into()));
    }
    pub(in crate::native_generation) fn inlay_limit(&mut self, label: Cow<'static, str>) {
        self.trace.host_stop = Some(PreparationError::Invalid(format!("limit:{label}")));
    }
    pub(in crate::native_generation) fn start(mut self, budget: &Budget) -> CoreYield { let _span = risunest_ir::span!("machine.start");
        let step = self.machine.start(budget);
        self.accept(step)
    }
    pub(in crate::native_generation) fn resume(mut self, reply: HostReply, budget: &Budget) -> CoreYield { let _span = risunest_ir::span!("machine.resume");
        self.trace.inlay_failed = matches!(reply, HostReply::Inlay(risunest_ir::stage::InlayAnswer::Failed { .. }));
        let step = self.machine.resume(reply, budget);
        self.accept(step)
    }
    fn accept(mut self, step: Result<Step<PromptOutcome>, StageError>) -> CoreYield {
        match step {
            Ok(Step::NeedsHost(request)) => {
                let made = self.machine.changes_made();
                if made > self.trace.made.last().map_or(0, |(count, _)| *count) { self.trace.made.push((made, crate::native_generation::preparation_effects::now_ms())); }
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
    pub(in crate::native_generation) fn diagnostic(&self) -> Option<PreparationError> {
        if let Some(error) = self.outcome.as_ref().err().and_then(|error| self.trace.plugin_error(error)) { return Some(error); }
        if self.outcome.is_err() {
            if let Some(error) = self.trace.failure.lock().unwrap_or_else(PoisonError::into_inner).as_ref() {
                return Some(PreparationError::Tokenizer(error.clone()));
            }
        }
        match &self.outcome {
            Err(StageError::Cancelled) if self.trace.host_stop.is_some() => self.trace.host_stop.clone(),
            Err(StageError::Host(message)) if self.trace.inlay_failed => Some(PreparationError::Inlay(String::from_utf16_lossy(message))),
            Err(StageError::Host(message)) if self.trace.trigger_llm_failed || self.trace.lua_init_failed => self.trace.trigger_error(message),
            Err(error) => Some(match error {
                StageError::Unsupported(name) => PreparationError::Unsupported(name.to_string()),
                StageError::Host(message) if self.trace.memory_cut.started() => PreparationError::Memory(String::from_utf16_lossy(message)),
                StageError::Invalid(name) => memory_failure(error).unwrap_or_else(|| PreparationError::Invalid(name.to_string())),
                StageError::History(name) => PreparationError::Invalid(name.to_string()),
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
        Machine { outcome: outcome.map_err(|error| trace.error(error)), effects, made: trace.made, text, bias_counter: trace.bias_counter,
            schema: trace.schema }
    }
    pub(in crate::native_generation) fn finish(self, snapshot: &PreparationSnapshot, names: Names, budget: &Budget, preview_body: bool) -> PreparationAttempt { let _span = risunest_ir::span!("machine.finish");
        let stoppable_embedding_failure = self.trace.memory_cut.pending(Dependency::StoppableEmbeddingFailure)
            || matches!(&self.outcome, Err(StageError::Invalid(name)) if name == LEGACY_QUERY_MEMO);
        let machine = self.report();
        let mut variables = PreparedVariablePlan::default();
        let dynamic_assets = names.dynamic_assets;
        let mut preview_history = None;
        let view = (preview_body && names.request_triggers).then_some(&mut preview_history);
        let result = finish_preparation(snapshot, machine, names, &mut variables, budget, view);
        PreparationAttempt { result, variables, preview_history, #[cfg(test)] process_emotions: Vec::new(), stoppable_embedding_failure, dynamic_assets }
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
        let source = profile::ProviderSource::new(settings, &["enableCustomFlags", "customFlags", "customModels"], budget)?.with_models(host);
        risunest_providers::catalog::model_flags(&model, &source)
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
    // `getModelInfo` gives a model no list holds no flags, and the custom flags do not replace those.
    assert_eq!(read(json!({}), flags("pluginmodel:::missing", true, json!([0]))), Ok((3, true, false, true)));
}

#[cfg(test)]
#[test]
fn output_get_tokens_counts_with_the_refreshed_tokenizer() {
    use super::{ollama_decode::Cancellation, owner_response::Response};
    use crate::native_tokenizer::tests::with_generation_assets;
    use crate::persistent_store::generation::preparation_tests::{database, stored};

    super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let card = database(&json!({"root":{"googleClaudeTokenizing":false},"preset":{"aiModel":"custom",
        "currentPluginProvider":"first","seperateModelsForAxModels":true,"seperateModels":{"model":"ollama-hosted"}}}));
    let (_directory, mut store, mut intent) = stored(&card);
    let mut host = HostCapture::new(vec![(0, 0)], 8_640_000_000_000_000);
    host.plugins = Some(super::cbs::PluginCapture { settled: true, provider: Some(super::cbs::PluginProvider {
        name: "first".into(), registered: true, tokenizer: Some("custom".into()), model: None,
    }), ..Default::default() });
    intent.host = Some(host);
    let response = Response::new(store.generation_preparation_snapshot(&intent).unwrap(), "reply".into());
    let count = "return s .. getTokens(id, 'one two three'):await()";
    for (model, provider, body, expected) in [
        ("gemini-2.0-flash", "first", "return s .. ' edited'", "Reply edited"),
        // Its model file is missing, so the count throws inside the listener.
        ("gemini-2.0-flash", "first", count, "Reply"),
        ("custom", "first", count, "Reply1"),
        ("custom", "", count, "Reply3"),
        ("custom", "second", count, "Reply3"),
    ] {
        let mut current = store.generation_preparation_snapshot(&intent).unwrap();
        current.preset["aiModel"] = json!(model);
        current.preset["currentPluginProvider"] = json!(provider);
        let code = format!("listenEdit('editOutput', function(id, s) {body} end)");
        current.history.character["triggerscript"] = json!([{"type":"manual","comment":"","conditions":[],"effect":[{"type":"triggerlua","code":code}]}]);
        let cancel = Cancellation::new();
        let budget = Budget::new(PREPARATION_LIMITS, cancel.flag()).unwrap();
        let reply = Ir::Text(Text::from_str("Reply", &budget).unwrap());
        let Ok(result) = with_generation_assets(|_| None, || response.apply(current, 0, &reply, &budget, &cancel, 1024, None, &Default::default(), &Default::default(),
            |_, _| unreachable!("no later listener or plugin"), |_, _, _| unreachable!("no output trigger")))
            else { panic!("no response for {body}") };
        assert_eq!(result.failure, None, "{model}/{provider}: {body}");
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
    let mut tokens = Tokens { accounting, counter: profile::route_counter(&json!("gemini-2.0-flash"), &Value::Null, &budget).unwrap(),
        failure: TokenizerFailure::default(), google: Some(GoogleCount { cloud: Arc::new(cloud), pending: None, waiting: Arc::default() }) };
    let entry = |kind, side: Option<f64>| Multimodal { kind, data: MultimodalData::Inline(text("data:image/png;base64,AAAA")),
        width: side, height: side, extra: Vec::new() };
    let mut message = PromptMessage::new(risunest_ir::chat::Role::User, text("Synthetic pictured question."));
    message.multimodals = Some(vec![entry(MultimodalKind::Image, Some(2048.0)), entry(MultimodalKind::Audio, None)]);
    // The square image clamps to 768: 3 + 2 * 2 * 2 + 85. The audio entry has no dimensions: 3 + 0 + 85.
    let expected = 3 + 7 + (3 + 8 + 85) + (3 + 85);
    let done = |step: Result<Step<u32>, StageError>| match step { Ok(Step::Done(total)) => Some(total), _ => None };
    assert!(matches!(tokens.count(TokenInput::Message(&message), &budget), Ok(Step::NeedsHost(HostRequest::Http(_)))));
    assert_eq!(done(tokens.resume(HostReply::Http { status: 200, body: br#"{"totalTokens":7}"#.to_vec() }, &budget)), Some(expected));
    // The kept answer counts the same message again without a request.
    assert_eq!(done(tokens.count(TokenInput::Message(&message), &budget)), Some(expected));
}

pub(in crate::native_generation) fn provider_error(error: PreparationError) -> StageError {
    match error {
        PreparationError::Unsupported(name) => StageError::Unsupported(Cow::Owned(name)),
        PreparationError::Tokenizer(name) => StageError::Invalid(Cow::Owned(name)),
        _ => invalid("provider-profile"),
    }
}

pub(super) fn build_machine(snapshot: &PreparationSnapshot, db: &Value, scripts: &[&Value], evaluation: Evaluation, budget: &Budget,
    draws: &Draws, memory: Option<Box<dyn MemoryStage + Send>>, paid: Option<Arc<PaidMemory>>, cache: Option<(&Operation, NativeCache)>, emotions: ProcessEmotions)
    -> Result<MachineCore, RawMachineCompletion> { let _span = risunest_ir::span!("prep.build_machine");
    let mut trace = MachineTrace::default();
    let has_module_lua = !evaluation.lua().is_empty();
    let Evaluation { input, modules, module_lua, .. } = evaluation;
    let build = || -> Result<(PromptMachine, bool, Option<LuaSeed>), StageError> {
        let counter = profile::snapshot_counter(snapshot, budget).map_err(provider_error)?;
        let _part = risunest_ir::span!("machine.settings");
        let google = profile::google_count(snapshot, db, budget).map_err(provider_error)?.map(Arc::new);
        let reuse_counts = google.is_none() && matches!(&counter, GenerationCounter::Tiktoken(_) | GenerationCounter::PluginMissing);
        let preset = input.preset.as_ref().map(Preset::new).transpose()?;
        let settings = Settings::derive(Root::new(&input.root)?, preset, budget)?;
        let accounting = chat_accounting(&settings, snapshot.host.as_ref(), budget)?;
        drop(_part);
        let capture = super::lore::capture(&input, &modules, budget)?;
        let trigger = super::triggers::input(&input, &modules, budget)?;
        let runtime = super::rng::RunEntropy::new(draws);
        trace.memory_cut = runtime.cut.clone();
        let text = SharedText::new(super::cbs::processor_with_runtime(&input, budget, runtime.rng.clone(), runtime.clock.clone(),
            snapshot.host.as_ref())?);
        trace.text = Some(text.clone());
        trace.schema = { let _span = risunest_ir::span!("machine.schema"); RequestSchema::capture(&settings, &text, budget)? };
        drop(settings);
        let lua_seed = if has_module_lua || super::lua_admission::has_lua(&snapshot.history.character) {
            Some(LuaSeed::capture(&input, &modules, runtime.rng.clone(), runtime.clock.clone(), snapshot.host.as_ref(), budget)?)
        } else { None };
        // The trigger evaluates CBS against its own variables, drawing from the same `Math.random()`.
        let scoped = super::cbs::scoped_processor(&input, budget, runtime.rng.clone(), runtime.clock, snapshot.host.as_ref())?;
        let entries = super::scripts::with_modules(snapshot, scripts, &modules, "editprocess", budget)?;
        let plain_scripts = entries.is_empty() && !snapshot.host.as_ref().is_some_and(|host| host.has_edit_process());
        let mut scripts = { let _span = risunest_ir::span!("machine.scripts-new"); RouteScripts::new(&entries, &input.character, text.clone(), budget)?.with_process_hooks(snapshot.host.as_ref()) };
        let limits = emotions.limits.clone();
        if !entries.is_empty() { scripts.set_process_emotions(emotions); }
        let tokens = || Tokens { accounting, counter: counter.clone(), failure: trace.failure.clone(),
            google: google.clone().map(|cloud| GoogleCount { cloud, pending: None, waiting: trace.count_http.clone() }) };
        let lore = super::lore::stage(capture, text.clone(), tokens(), runtime.rng.clone(), limits.clone());
        let additional: Option<Box<dyn SimilaritySearch + Send>> = if snapshot.has_additional_text() {
            Some(Box::new(super::trigger_similarity::Search::capture(db, runtime.cut.clone(), cache.clone(), budget)?))
        } else { None };
        let search = super::trigger_similarity::stage(db, &trigger, runtime.cut.clone(), cache.clone(), budget)?;
        let redraws = trace.redraws.clone();
        let refresh = redraw::from_triggers(Arc::new(move |row| redraws.lock().unwrap_or_else(PoisonError::into_inner).push(row)));
        let triggers = super::triggers::stage(trigger, scoped, tokens(), runtime.rng.clone(), search, page_calls(snapshot), refresh, Some(limits));
        let prompt_tokens = tokens();
        let paged = super::memory::pages(snapshot, db) && (memory.is_none() || !super::memory::active(snapshot, db));
        let memory = match memory {
            Some(stage) => stage,
            None => super::memory::stage(snapshot, db, tokens(), text.clone(), (runtime.cut, runtime.rng), paid, cache, budget)?,
        };
        // An override changes the request format, but bias still uses the prompt tokenizer.
        trace.bias_counter = Some(counter);
        let stages = PromptStages { text: Box::new(text), scripts: Box::new(scripts), lore, triggers,
            additional, memory, tokens: Box::new(prompt_tokens) };
        let mut machine = PromptMachine::with_captured_modules(input, stages, PromptPolicy::Owned, modules);
        if paged {
            if let Some(root) = &snapshot.scratch_root {
                machine = machine.with_prepared_history(root.writer(budget)?, reuse_counts, plain_scripts);
            }
        }
        Ok((machine, accounting.inlay_images, lua_seed))
    };
    match build() {
        Ok((machine, image_input, lua_seed)) => Ok(MachineCore { machine, image_input, trace, module_lua: Arc::new(module_lua), lua_seed }),
        Err(error) => Err(RawMachineCompletion { outcome: Err(error), effects: Vec::new(), trace }),
    }
}

#[cfg(test)]
pub(in crate::native_generation) fn lower_machine(snapshot: &PreparationSnapshot, budget: &Budget, memory: Box<dyn MemoryStage + Send>)
    -> Result<MachineCore, StageError> {
    let evaluation = evaluation_with_budget(snapshot, budget)?;
    let db = effective_settings(snapshot).map_err(|_| StageError::Invalid("lower-settings".into()))?;
    let scripts = edit_process_scripts(snapshot, &db).map_err(|_| StageError::Invalid("lower-scripts".into()))?;
    build_machine(snapshot, &db, &scripts, evaluation, budget, &Draws::Fresh, Some(memory), None, None, ProcessEmotions::default())
        .map_err(|raw| raw.outcome.err().unwrap())
}

// The owned run on the calling thread, for the tests: Lua through the test chain's Lua thread, as the owner's dispatch
// answers it.
#[cfg(test)]
pub(super) fn serve_to_completion(mut progress: CoreYield, snapshot: &PreparationSnapshot, budget: &Budget) -> RawMachineCompletion {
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
            CoreYield::NeedsHost { core, request } => core.resume(HostReply::Unsupported(Cow::Owned(format!("unanswered {request:?}"))), budget),
        };
    }
}

pub(super) fn take_outcome_effects(outcome: &mut PromptOutcome) -> Vec<Effect> {
    match outcome {
        PromptOutcome::Ready(output) => std::mem::take(&mut output.effects),
        PromptOutcome::Failed { effects, .. } => std::mem::take(effects),
    }
}
