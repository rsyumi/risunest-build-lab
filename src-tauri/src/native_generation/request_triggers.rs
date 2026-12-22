//! Request triggers see the formatted messages after the attempt's before-request replacers.

use super::{cbs, inputs::PreparationSnapshot, modules::Evaluation, ollama_decode::Cancellation, prepare, rng::RunEntropy, triggers};
use risunest_cbs_experimental::cbs::processor::Snapshot;
use risunest_ir::stage::{StageError, Step, TriggerCbsVariables, TriggerMode, TriggerRequest, TriggerRunner};
use risunest_ir::{json::stringify, parse_json_text, rng::OsEntropy, Budget, Text, Value};
use risunest_prompt::machine::PromptInput;
use risunest_regex::engine::JsPatternEngine;
use risunest_triggers::input::{RandomIds, TriggerInput};
use risunest_triggers::runner::{self, TriggerRun};
use std::borrow::Cow;

pub(super) fn active(snapshot: &PreparationSnapshot, evaluation: &Evaluation) -> bool {
    evaluation.module_request || triggers::has_card_request(&snapshot.history.character)
}

fn request(display: Option<Text>) -> TriggerRequest {
    TriggerRequest { mode: TriggerMode::Request, display, manual_name: None, display_mode: true, temp_vars: None,
        trigger_id: None, cbs_variables: TriggerCbsVariables::Conversation }
}

fn admit_sources(snapshot: &PreparationSnapshot, input: &PromptInput, trigger: &TriggerInput, budget: &Budget)
    -> Result<Snapshot, StageError> {
    cbs::admit_trigger_sources(input, snapshot.host.as_ref(), &trigger.lists, "request", budget).map_err(triggers::route_error)
}

pub(super) fn admit(snapshot: &PreparationSnapshot, input: &PromptInput, trigger: &TriggerInput, budget: &Budget)
    -> Result<(), StageError> {
    runner::admit_request(trigger, &request(None), &mut JsPatternEngine::default(), budget).map_err(triggers::route_error)?;
    admit_sources(snapshot, input, trigger, budget).map(|_| ())
}

fn selected(snapshot: &PreparationSnapshot, budget: &Budget) -> Result<Option<(Evaluation, TriggerInput)>, StageError> {
    let evaluation = Evaluation::capture(prepare::prompt_input(snapshot, budget)?, budget)?;
    if !active(snapshot, &evaluation) { return Ok(None); }
    let trigger = triggers::input(&evaluation.input, &evaluation.modules, budget)?;
    Ok(Some((evaluation, trigger)))
}

// Regex compilation and recursive CBS evaluation need the same stack as the Send owner's response worker.
fn worker() -> std::thread::Builder {
    std::thread::Builder::new().name("risunest-request-triggers".into()).stack_size(8 * 1024 * 1024)
}

fn worker_error() -> StageError { StageError::Invalid(Cow::Borrowed("request-trigger-worker")) }

pub(super) fn admit_selected(snapshot: &PreparationSnapshot, budget: &Budget) -> Result<(), StageError> {
    std::thread::scope(|scope| {
        worker().spawn_scoped(scope, || {
            let Some((evaluation, trigger)) = selected(snapshot, budget)? else { return Ok(()) };
            admit(snapshot, &evaluation.input, &trigger, budget)
        }).map_err(|_| worker_error())?.join().map_err(|_| worker_error())?
    })
}

pub(super) async fn apply_owned(snapshot: Box<PreparationSnapshot>, mut raw: Value, cancel: Cancellation)
    -> Result<(Box<PreparationSnapshot>, Value), StageError> {
    let (sender, result) = tokio::sync::oneshot::channel();
    worker().spawn(move || {
        let work = || {
            let budget = Budget::new(prepare::PREPARATION_LIMITS, cancel.flag())?;
            budget.check()?;
            apply(&snapshot, &mut raw, RunEntropy::new(&cbs::Draws::Fresh), &budget)?;
            Ok((snapshot, raw))
        };
        let _ = sender.send(work());
    }).map_err(|_| worker_error())?;
    result.await.map_err(|_| worker_error())?
}

pub(super) fn apply(snapshot: &PreparationSnapshot, raw: &mut Value, runtime: RunEntropy, budget: &Budget)
    -> Result<(), StageError> {
    // Read the recorded history window and variables after preparation and the attempt's plugin edits.
    let Some((evaluation, mut trigger)) = selected(snapshot, budget)? else { return Ok(()) };
    trigger.previous_trigger_id = snapshot.host.as_ref().and_then(|host| host.cbs.as_ref())
        .and_then(|cbs| cbs.trigger_id.as_deref()).map(|id| Text::from_str(id, budget)).transpose()?;
    let admitted = admit_sources(snapshot, &evaluation.input, &trigger, budget)?;
    let text = cbs::ScopedText::from_snapshot(admitted, runtime.rng.clone(), runtime.clock);
    drop(evaluation);

    // Keep the complete replacer array until the invocation succeeds. Temporary variables live only in this run.
    let mut run = TriggerRun::new(trigger, text, triggers::NoOutputTokens, JsPatternEngine::default(), runtime.rng, RandomIds(OsEntropy));
    let result = run.run(request(stringify(raw, budget)?), budget);
    drop(run);
    budget.check()?;
    let display = match result {
        Ok(Step::Done(output)) => output.display,
        Ok(_) => return Err(StageError::Unsupported(Cow::Borrowed("triggers"))),
        Err(StageError::Invalid(_)) => return Ok(()),
        Err(error) => return Err(triggers::route_error(error)),
    };
    if let Some(display) = display {
        match parse_json_text(&display, budget).map_err(StageError::from) {
            Ok(value @ Value::Array(_)) => *raw = value,
            Ok(_) | Err(StageError::Invalid(_)) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}
