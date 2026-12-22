//! What a send is refused for because of its response stage.

use super::*;

// A selected Lua module runs the edit batch even without a registered callback.
pub(in crate::native_generation) fn has_output_listener(snapshot: &PreparationSnapshot, evaluation: &Evaluation) -> bool {
    !evaluation.module_lua.as_slice().is_empty() || super::lua_admission::has_output_listener(&snapshot.history.character)
}

fn admit_module_output(snapshot: &PreparationSnapshot, evaluation: &Evaluation, streaming: bool)
    -> Result<(), PreparationError> {
    super::lua_admission::screen_selected_modules(&snapshot.history, evaluation.module_lua.as_slice(),
        snapshot.mode.is_ordinary(), needs_live_display(snapshot, streaming))
}

pub(super) fn admit_module_start(snapshot: &PreparationSnapshot, db: &Value, evaluation: &Evaluation, streaming: bool)
    -> Result<(), PreparationError> {
    if evaluation.module_start && !snapshot.mode.is_ordinary() { return Err(unsupported("modules")); }
    if super::igp::enabled(db) && super::request_triggers::active(snapshot, evaluation) { return Err(unsupported("triggers")); }
    admit_module_output(snapshot, evaluation, streaming)?;
    super::lua_admission::screen_module_manual_targets(&snapshot.history, evaluation.module_lua.as_slice(),
        evaluation.module_manual_targets.as_slice())
}

pub(super) enum OutputScope { Preflight, EditOnly, Response }

/// Returns the current selection and whether its declarative output triggers need the page.
pub(crate) fn admit_response(snapshot: &PreparationSnapshot, issued: &PreparationSnapshot) -> Result<(Evaluation, bool), StageError> {
    admit_response_for(snapshot, issued, OutputScope::Response)
}

// A display preview runs edit scripts. Only a listener sampled at dispatch can join this pass.
pub(in crate::native_generation) fn admit_stream_preview(snapshot: &PreparationSnapshot, issued: &PreparationSnapshot, lua_edit_output: bool,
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

pub(super) fn admit_lua_hosts(snapshot: &PreparationSnapshot, db: &Value, lua: &super::lua_admission::Interactions, page: bool)
    -> Result<bool, StageError> {
    if let Some(name) = lua.page.filter(|_| !page) {
        return Err(StageError::Unsupported(format!("lua-host:{name}").into()));
    }
    Ok(lua.similarity && super::trigger_similarity::model(snapshot, db)? == super::trigger_similarity::Model::Local)
}

// A script adopted after the request may require a port the original send did not retain.
pub(crate) fn admit_output_hosts(snapshot: &PreparationSnapshot, evaluation: &Evaluation, trigger_page: bool,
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

pub(in crate::native_generation) fn output_scripts(snapshot: &PreparationSnapshot, evaluation: &Evaluation, budget: &Budget, draws: &Draws)
    -> Result<RouteScripts, StageError> {
    let text = super::cbs::processor(&evaluation.input, budget, draws, snapshot.host.as_ref())?;
    output_scripts_with_text(snapshot, evaluation, budget, text)
}

pub(in crate::native_generation) fn output_scripts_with_runtime(snapshot: &PreparationSnapshot, evaluation: &Evaluation, budget: &Budget, runtime: &super::rng::RunEntropy)
    -> Result<RouteScripts, StageError> {
    let text = super::cbs::processor_with_runtime(&evaluation.input, budget, runtime.rng.clone(), runtime.clock.clone(), snapshot.host.as_ref())?;
    output_scripts_with_text(snapshot, evaluation, budget, text)
}

pub(in crate::native_generation) fn output_scripts_with_text(snapshot: &PreparationSnapshot, evaluation: &Evaluation, budget: &Budget, text: Box<dyn TextProcessor + Send>)
    -> Result<RouteScripts, StageError> {
    let db = effective_settings(snapshot).map_err(output_script_error)?;
    let scripts = edit_output_scripts(snapshot, &db).map_err(output_script_error)?;
    let text = SharedText::new(text);
    let scripts = super::scripts::with_modules(snapshot, &scripts, &evaluation.modules, "editoutput", budget)?;
    RouteScripts::new(&scripts, &evaluation.input.character, text, budget)
}

// The selected output scripts can require a page, a local token counter and stored record guards.
pub(super) fn admit_output_scripts(snapshot: &PreparationSnapshot, db: &Value, evaluation: &mut Evaluation, budget: &Budget, scope: OutputScope)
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
