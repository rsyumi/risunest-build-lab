//! Request triggers see the formatted messages of an attempt after its before-request replacers, for the request of a
//! send and for each request that a send, a script or the page makes besides it.

use super::{cbs, inputs::{array, PreparationSnapshot}, modules::Evaluation, ollama_decode::Cancellation, prepare, rng::RunEntropy, triggers};
use crate::native_script::ConversationSnapshot;
use risunest_ir::stage::{Effect, StageError, Step, TriggerCbsVariables, TriggerMode, TriggerRequest, TriggerRunner};
use risunest_ir::{json::reparsed, rng::OsEntropy, Budget, Limits, OwnedVec, Text, Value};
use risunest_prompt::machine::PromptInput;
use risunest_records::modules::SelectedModules;
use risunest_regex::runner::OutputLimits;
use risunest_triggers::{input::RandomIds, runner::TriggerRun};
use std::borrow::Cow;
use std::sync::Arc;

pub(super) fn active(snapshot: &PreparationSnapshot, evaluation: &Evaluation) -> bool {
    evaluation.module_request || triggers::has_card_request(&snapshot.history.character)
}

/// Whether the stored records hold a trigger that a request can run. Which modules are selected is not read here. No
/// trigger runs without an open character.
pub(super) fn may_apply(snapshot: &PreparationSnapshot) -> bool {
    let character = &snapshot.history.character;
    let runs = |module: &serde_json::Value| triggers::runs_effects(&module["trigger"], "request");
    character.as_object().is_some_and(|record| !record.is_empty())
        && (triggers::has_card_request(character) || array(&snapshot.root["modules"]).iter().any(runs)
            || array(&snapshot.root["personas"]).iter().any(|persona| runs(&persona["embeddedModule"])))
}

/// The conversation of a request where it is not the stored one of its snapshot.
#[derive(Debug, Default)]
pub(crate) struct RequestView {
    pub(crate) records: Option<ViewRecords>,
    /// What the run that asks for the request has stored since.
    pub(crate) writes: Vec<Effect>,
    /// A trigger of a send asks, which hides the trigger the user ran last.
    pub(crate) in_trigger: bool,
}

#[derive(Debug)]
pub(crate) enum ViewRecords {
    /// The preview's captured messages with the selected character and conversation.
    History(risunest_ir::history::HistoryRef),
    /// The records a script started with, and the chat variables where another stage has written some since.
    Script { records: Arc<ConversationSnapshot>, variables: Option<Value> },
    /// The records of a reply that is still being processed.
    Reply { character: Value, conversation: Value, history_source: Option<risunest_ir::history::HistoryRef> },
}

/// The writes TypeScript stores before the request of a script or a trigger. Its message edits follow at the end.
pub(crate) fn stored_at_once(effect: &Effect) -> bool {
    matches!(effect, Effect::ChatVariable { .. } | Effect::CharacterField { .. } | Effect::CharacterValue { .. } | Effect::PersonaPrompt { .. })
}

impl ViewRecords {
    pub(super) fn copy(&self, budget: &Budget) -> Result<Self, StageError> {
        let value = |value: &Value| risunest_records::root::copy(value, budget);
        Ok(match self {
            Self::History(source) => Self::History(source.clone()),
            Self::Script { records, variables } => Self::Script { records: Arc::clone(records), variables: variables.as_ref().map(value).transpose()? },
            Self::Reply { character, conversation, history_source } => Self::Reply {
                character: value(character)?, conversation: value(conversation)?, history_source: history_source.clone(),
            },
        })
    }

    pub(super) fn replace(self, input: &mut PromptInput, budget: &Budget) -> Result<(), StageError> {
        let key = |name: &str| Text::from_str(name, budget);
        let mut own = std::mem::replace(&mut input.character, Value::Undefined);
        let mut character = match self {
            Self::History(source) => {
                input.history_start = (source.floor() != 0).then_some(source.floor());
                input.history = Some(source);
                input.character = own;
                return Ok(());
            }
            Self::Script { records, variables } => {
                input.conversation = prepare::ir_value(&records.conversation, 0, budget)?;
                let mut messages = OwnedVec::new(budget)?;
                for row in &records.messages { messages.push(prepare::ir_value(row, 2, budget)?)?; }
                input.conversation.define(key("message")?, Value::Array(messages), budget)?;
                if let Some(variables) = variables { input.conversation.define(key("scriptstate")?, variables, budget)?; }
                input.history_start = Some(records.lua_history.as_ref().map_or(records.history_start, |source| source.floor())).filter(|start| *start != 0);
                input.history = records.lua_history.clone();
                prepare::ir_value(&records.character, 0, budget)?
            }
            Self::Reply { character, conversation, history_source } => {
                if let Some(source) = &history_source { input.history_start = (source.floor() != 0).then_some(source.floor()); }
                input.history = history_source;
                input.conversation = conversation;
                character
            }
        };
        // The stage of a reply keeps only the triggers that it runs.
        if let Some(triggers) = own.take(b"triggerscript", budget)? { character.define(key("triggerscript")?, triggers, budget)?; }
        input.character = character;
        Ok(())
    }
}

/// The selected request triggers with the records they read, for the attempts of one request.
pub(super) struct Rules {
    input: PromptInput,
    modules: SelectedModules,
    host: Option<cbs::HostCapture>,
    previous_trigger_id: Option<String>,
    writes: Vec<Effect>,
    limits: Option<Arc<OutputLimits>>,
}

impl Rules {
    /// `None` where no selected trigger runs. TypeScript sends the messages unedited when a trigger throws, as it does
    /// over records that it cannot read.
    pub(super) fn capture(snapshot: &PreparationSnapshot, view: RequestView, budget: &Budget) -> Result<Option<Box<Self>>, StageError> {
        if !may_apply(snapshot) { return Ok(None); }
        let RequestView { records, writes, in_trigger } = view;
        let selected = || -> Result<Option<Evaluation>, StageError> {
            let mut input = prepare::prompt_input(snapshot, budget)?;
            if let Some(records) = records { records.replace(&mut input, budget)?; }
            let evaluation = Evaluation::capture(input, budget)?;
            Ok(active(snapshot, &evaluation).then_some(evaluation))
        };
        let Evaluation { input, modules, .. } = match selected() {
            Ok(Some(evaluation)) => evaluation,
            Ok(None) => return Ok(None),
            Err(StageError::Invalid(name)) if !name.starts_with("history-") => return Ok(None),
            Err(error) => return Err(error),
        };
        let previous_trigger_id = snapshot.host.as_ref().filter(|_| !in_trigger).and_then(|host| host.cbs.as_ref())
            .and_then(|cbs| cbs.trigger_id.clone());
        Ok(Some(Box::new(Self { input, modules, host: snapshot.host.clone(), previous_trigger_id, writes, limits: None })))
    }

    pub(super) fn with_limits(mut self: Box<Self>, limits: Option<Arc<OutputLimits>>) -> Box<Self> {
        self.limits = limits;
        self
    }

    /// Edits the messages of one attempt. The array changes only when the whole run succeeds, and the temporary
    /// variables live only in this run.
    pub(super) fn apply(&self, raw: &mut Value, runtime: RunEntropy, budget: &Budget) -> Result<(), StageError> {
        match self.run(raw, runtime, budget) {
            Ok(Some(edited)) => *raw = edited,
            Ok(None) => {}
            Err(StageError::Invalid(name)) if !name.starts_with("history-") => {}
            Err(error) => return Err(error),
        }
        budget.check()?;
        Ok(())
    }

    fn run(&self, raw: &Value, runtime: RunEntropy, budget: &Budget) -> Result<Option<Value>, StageError> {
        let mut trigger = triggers::input(&self.input, &self.modules, budget)?;
        trigger.previous_trigger_id = self.previous_trigger_id.as_deref().map(|id| Text::from_str(id, budget)).transpose()?;
        let text = cbs::scoped_processor(&self.input, budget, runtime.rng.clone(), runtime.clock, self.host.as_ref())?;
        let mut run = TriggerRun::new(trigger, text, triggers::NoOutputTokens, triggers::Patterns::new(self.limits.clone()), runtime.rng, RandomIds(OsEntropy));
        for write in &self.writes { run.apply(write, budget)?; }
        // The size of a request is checked where it is sent, so no text of all the messages is made here: their files stay
        // held once and count against no limit of this run.
        let request = TriggerRequest { mode: TriggerMode::Request, display: reparsed(raw, budget)?, manual_name: None, display_mode: true,
            temp_vars: None, trigger_id: None, cbs_variables: TriggerCbsVariables::Conversation };
        let Step::Done(output) = run.run(request, budget).map_err(triggers::route_error)? else {
            return Err(StageError::Invalid(Cow::Borrowed("request-trigger-step")));
        };
        Ok(output.display.filter(|value| matches!(value, Value::Array(_))))
    }
}

/// The budget of a worker that runs the triggers of `request`, which takes every text that the request may hold.
pub(super) fn worker_budget(request: &Budget, cancel: &Cancellation) -> Result<Budget, risunest_ir::Error> {
    Budget::new(Limits { max_text_units: request.limits().max_text_units, ..prepare::PREPARATION_LIMITS }, cancel.flag())
}

// Regex compilation and recursive CBS evaluation need the same stack as the Send owner's response worker.
pub(super) async fn apply_owned(rules: Box<Rules>, mut raw: Value, request: &Budget, cancel: &Cancellation) -> Result<(Box<Rules>, Value), StageError> {
    let budget = worker_budget(request, cancel)?;
    let worker_error = || StageError::Invalid(Cow::Borrowed("request-trigger-worker"));
    let (sender, result) = tokio::sync::oneshot::channel();
    std::thread::Builder::new().name("risunest-request-triggers".into()).stack_size(8 * 1024 * 1024).spawn(move || {
        let work = || {
            budget.check()?;
            rules.apply(&mut raw, RunEntropy::new(&cbs::Draws::Fresh), &budget)?;
            Ok((rules, raw))
        };
        let _ = sender.send(work());
    }).map_err(|_| worker_error())?;
    result.await.map_err(|_| worker_error())?
}
