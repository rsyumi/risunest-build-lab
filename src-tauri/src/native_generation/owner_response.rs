use super::{cbs::Draws, inputs::PreparationSnapshot, modules::Evaluation, ollama_decode::Cancellation, preparation_effects::{self, PreparedVariablePlan}, prepare};
use risunest_ir::{chat::MessageRole, clock::Fixed, Budget, Error as CompatError, Limits, Text, Value};
use risunest_ir::stage::{Effect, HostReply, MessageEdit, StageError, Step, TextProcessor};
use risunest_prompt::response::{self, PassPolicy, Reply, ResponseInput, ResponseOutcome, ResponseSettings, ResponseStage, ResponseStages};
use crate::persistent_store::generation::FailureDescriptor;

// Text admitted for storage. A failure means ordinary append wrote this fallback and then rethrew.
pub(super) struct StorageText {
    pub text: String,
    pub effects: PreparedVariablePlan,
    pub failure: Option<FailureDescriptor>,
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
    #[cfg(test)]
    entropy: Option<super::cbs::Entropy>,
}

impl Response {
    pub(super) fn new(snapshot: PreparationSnapshot, message_id: String) -> Self {
        Self { snapshot, message_id,
            #[cfg(test)] entropy: None }
    }

    fn refresh_host(&self, current: &mut PreparationSnapshot) -> Result<(), Refusal> {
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

    pub(super) fn apply(&self, mut snapshot: PreparationSnapshot, message_time: u64, value: &Value,
        budget: &Budget, cancel: &Cancellation, max_bytes: usize) -> Result<StorageText, Refusal> {
        self.refresh_host(&mut snapshot)?;
        let fallback = |failure| raw_fallback(value, failure, budget, cancel, max_bytes);
        let Value::Text(reply) = value else {
            // processOutput trims first, so non-text fails there after TS saves its coerced, trimmed text.
            return fallback(descriptor("type", Some("trim"), Some("output")));
        };
        let evaluation = match prepare::admit_response(&snapshot) {
            Ok(evaluation) => evaluation,
            Err(StageError::Unsupported(name)) => return fallback(descriptor("unsupported-output", Some(&name), Some("output"))),
            Err(error) => return Err(stage_error(error)),
        };
        match self.run(&snapshot, evaluation, message_time, reply, None, budget, max_bytes) {
            Err(Refusal::Failed(failure)) if failure.category == "limit" => fallback(failure),
            result => result,
        }
    }

    pub(super) fn apply_after_request_fallback(&self, mut snapshot: PreparationSnapshot, text: Text,
        budget: &Budget, cancel: &Cancellation, max_bytes: usize) -> Result<StorageText, Refusal> {
        self.refresh_host(&mut snapshot)?;
        let failure = descriptor("plugin", Some("result"), Some("replacer-after"));
        raw_fallback(&Value::Text(text), failure, budget, cancel, max_bytes)
    }

    fn draws(&self) -> Draws<'_> {
        #[cfg(test)]
        if let Some(entropy) = &self.entropy { return Draws::Replay(entropy); }
        Draws::Fresh
    }

    pub(super) fn preview(&self, mut snapshot: PreparationSnapshot, limits: Limits, cancel: &Cancellation)
        -> Result<StreamPreview, Refusal> {
        self.refresh_host(&mut snapshot)?;
        let budget = Budget::new(limits, cancel.flag()).map_err(|error| compat(error, "output"))?;
        let evaluation = prepare::admit_response(&snapshot).map_err(stage_error)?;
        let (mut text, scripts) = prepare::output_scripts(&snapshot, &evaluation, &budget, &self.draws())
            .map_err(stage_error)?.for_stream_preview();
        let slot = Effect::Message(MessageEdit::Append { role: MessageRole::Char, data: Value::Text(output_text("", &budget)?),
            chat_id: output_text(&self.message_id, &budget)? });
        text.apply(&slot, &budget).map_err(stage_error)?;
        Ok(StreamPreview { text, scripts, budget, index: snapshot.history.total() })
    }

    pub(super) fn apply_stream(&self, mut snapshot: PreparationSnapshot, message_time: u64, value: &Value, previous: &str,
        budget: &Budget, max_bytes: usize) -> Result<StorageText, Refusal> {
        self.refresh_host(&mut snapshot)?;
        let Value::Text(reply) = value else { return Err(missing_output()); };
        let evaluation = prepare::admit_response(&snapshot).map_err(stage_error)?;
        self.run(&snapshot, evaluation, message_time, reply, Some(previous), budget, max_bytes)
    }

    fn run(&self, snapshot: &PreparationSnapshot, evaluation: Evaluation, message_time: u64, reply: &Text, previous: Option<&str>,
        budget: &Budget, max_bytes: usize) -> Result<StorageText, Refusal> {
        let draws = self.draws();
        let (text, scripts) = prepare::output_scripts(snapshot, &evaluation, budget, &draws)
            .map_err(stage_error)?.for_response();
        let mut character = evaluation.input.character;
        // Admission checked the real triggers. A Lua start-only handler that passed its screen runs nothing on output.
        character.define(output_text("triggerscript", budget)?, Value::Undefined, budget)
            .map_err(|error| compat(error, "output"))?;
        let mut conversation = evaluation.input.conversation;
        // Only the ordinary output commit is admitted. Reroll tracking waits for native reroll placement.
        conversation.define(output_text("rerollRecovery", budget)?, Value::Undefined, budget)
            .map_err(|error| compat(error, "output"))?;
        let cumulative = reply.copy(budget).map_err(|error| compat(error, "output"))?;
        let reply = match previous {
            Some(previous) => Reply::Streamed { cumulative, previous: output_text(previous, budget)? },
            None => Reply::Success(cumulative),
        };
        let mut stage = ResponseStage::new(ResponseInput {
            character,
            conversation,
            history_start: snapshot.history.offset(),
            module_triggers: Vec::new(),
            reply,
            continue_generation: false,
            generation_id: output_text(&self.message_id, budget)?,
            saying: output_text(snapshot.history.character["chaId"].as_str().unwrap_or_default(), budget)?,
            generation_info: Value::Undefined,
            prompt_info: Value::Undefined,
            settings: ResponseSettings::default(),
        }, ResponseStages {
            pass: PassPolicy::Defer,
            text: Box::new(text),
            scripts: Box::new(scripts),
            triggers: None,
            clock: Box::new(Fixed(message_time as f64)),
        });
        let mut step = stage.start(budget);
        while let Ok(Step::NeedsHost(request)) = step {
            // RepeatBackSource is handled by the stage. All other callbacks remain screened at admission.
            step = stage.resume(HostReply::Unsupported(prepare::host_refusal(&request).into()), budget);
        }
        let appended_at = snapshot.history.messages.len();
        let (output, effects, failure) = match step {
            Ok(Step::Done(ResponseOutcome::Applied(applied))) => (applied.output, applied.effects, None),
            Ok(Step::Done(ResponseOutcome::Stale { .. })) => return Err(missing_output()),
            Err(error) if previous.is_some() => return Err(stage_error(error)),
            Err(error) => match stage_error(error) {
                Refusal::Cancelled => return Err(Refusal::Cancelled),
                Refusal::Failed(failure) => (appended_at, stage.take_effects(), Some(failure)),
            },
            Ok(Step::NeedsHost(_)) => unreachable!("response host step was answered"),
        };
        let row = stage.conversation().get(b"message", budget).map_err(|error| compat(error, "output"))?
            .and_then(Value::array).and_then(|rows| rows.get(output));
        let Some(row) = row.filter(|_| output == appended_at) else {
            return Err(failure.map_or_else(missing_output, Refusal::Failed));
        };
        let get = |field: &[u8]| row.get(field, budget).map_err(|error| compat(error, "output"));
        if !matches!(get(b"chatId")?, Some(Value::Text(id)) if id.as_unicode() == Some(self.message_id.as_str())) {
            return Err(missing_output());
        }
        let Some(Value::Text(data)) = get(b"data")? else { return Err(missing_output()); };
        let text = bounded_text(data, budget, max_bytes, "output")?;
        let effects = preparation_effects::buffered_response_variables(snapshot, effects)
            .map_err(|_| Refusal::Failed(descriptor("invalid", Some("output-effects"), Some("output"))))?;
        Ok(StorageText { text, effects, failure })
    }
}

pub(super) struct StreamPreview {
    text: super::scripts::SharedText,
    scripts: super::scripts::ResponseScripts,
    budget: Budget,
    index: usize,
}

impl StreamPreview {
    pub(super) fn process(&mut self, value: &Value, max_bytes: usize) -> Result<String, Refusal> {
        let budget = &mut self.budget;
        budget.restart_work_interval().map_err(|error| compat(error, "output"))?;
        let Value::Text(cumulative) = value else { return Err(missing_output()); };
        let processed = response::stream_snapshot(&mut self.scripts, cumulative, self.index, false, budget).map_err(stage_error)?;
        let display = bounded_text(&processed, budget, max_bytes, "output")?;
        let slot = Effect::Message(MessageEdit::SetData { index: self.index as f64, data: Value::Text(output_text(&display, budget)?) });
        self.text.apply(&slot, budget).map_err(stage_error)?;
        Ok(display)
    }
}

fn raw_fallback(value: &Value, failure: FailureDescriptor, stage_budget: &Budget, cancel: &Cancellation,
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
    let text = input.trim(&budget).map_err(|error| compat(error, "fallback"))?;
    let text = bounded_text(&text, &budget, max_bytes, "fallback")?;
    Ok(StorageText { text, effects: PreparedVariablePlan::default(), failure: Some(failure) })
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

fn stage_error(error: StageError) -> Refusal {
    match error {
        StageError::Cancelled => Refusal::Cancelled,
        StageError::Unsupported(name) => Refusal::Failed(descriptor("unsupported-output", Some(&name), Some("output"))),
        StageError::Limit(name) => Refusal::Failed(descriptor("limit", Some(&name), Some("output"))),
        StageError::Invalid(name) => Refusal::Failed(descriptor("invalid", Some(&name), Some("output"))),
        _ => Refusal::Failed(descriptor("stage", None, Some("output"))),
    }
}
