//! What a send is refused for before it starts.

use super::*;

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
pub(super) fn active_triggers(value: &Value, block_output: bool) -> bool {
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

pub(in crate::native_generation) fn plugin_participation(db: &Value, host: Option<&HostCapture>, uses_body_interceptors: bool, live_display: bool) -> Result<(), PreparationError> {
    match host.and_then(|host| host.plugins.as_ref()) {
        Some(report) if !report.settled => Err(unsupported("plugins.starting")),
        Some(report) if live_display && report.edit_display != 0 => Err(unsupported("plugins.editDisplay")),
        Some(report) if uses_body_interceptors && report.body_intercepters != 0 => Err(unsupported("plugins")),
        // The page always samples its plugins. Without a report their hooks would be skipped silently.
        None if array(&db["plugins"]).iter().any(|plugin| truth(&plugin["enabled"]) && plugin["version"] == "3.0") =>
            Err(PreparationError::Invalid("plugins".into())),
        _ => Ok(()),
    }
}

pub(super) fn inline_image(chara: &Value) -> bool {
    chara["viewScreen"] == "imggen" && truth(&chara["inlayViewScreen"])
}

pub(super) fn admit_view_screen(snapshot: &PreparationSnapshot) -> Result<(), PreparationError> {
    let chara = &snapshot.history.character;
    if inline_image(chara) {
        if !page_calls(snapshot) { return Err(unsupported("inlayViewScreen")); }
    } else if super::emotion::image_enabled(chara) && !snapshot.host.as_ref().is_some_and(|host| host.image_view) {
        return Err(unsupported("viewScreen"));
    }
    Ok(())
}

pub(in crate::native_generation) fn auto_continue_settings(db: &Value) -> (f64, bool) {
    (db["autoContinueMinTokens"].as_f64().unwrap_or(0.0), truth(&db["autoContinueChat"]))
}

pub(super) fn admit_response_prompts(snapshot: &PreparationSnapshot, issued: Option<&PreparationSnapshot>) -> Result<(), PreparationError> {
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

pub(super) fn needs_live_display(snapshot: &PreparationSnapshot, streaming: bool) -> bool {
    streaming && !snapshot.streaming_display_deferred()
        && !snapshot.host.as_ref().is_some_and(|host| host.display_recovery)
}

#[derive(Clone, Copy)]
pub(super) enum AdmissionStage { Reservation, Preview, Owned }

// Returns the `editprocess` scripts, delivery mode and banned scripts.
pub(super) fn admit<'a>(snapshot: &'a PreparationSnapshot, db: &'a Value, targets: &[SendTarget<'_>], stage: AdmissionStage)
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

pub(super) fn additional_model(snapshot: &PreparationSnapshot, db: &Value) -> Result<Option<super::trigger_similarity::Model>, StageError> {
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

pub(super) fn admit_continue_base(snapshot: &PreparationSnapshot, input: &PromptInput, row: &Value, budget: &Budget)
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

pub(super) fn qualify_continue_edits(snapshot: &PreparationSnapshot, plan: &PreparedVariablePlan) -> Result<(), PreparationError> {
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

// A machine refusal found after its first host request ends the run as a failed outcome; both forms refuse here.
pub(super) fn refused(outcome: PromptOutcome) -> Result<PromptOutcome, PreparationError> {
    match outcome {
        PromptOutcome::Failed { reason: PromptFailure::Unsupported(name), .. } => Err(PreparationError::Unsupported(name.into_owned())),
        PromptOutcome::Failed { reason: PromptFailure::Memory(error), .. } => Err(PreparationError::Memory(saved_text(&error))),
        outcome => Ok(outcome),
    }
}

// The admission that reserves a send reads the stored records and the host capture, and runs nothing: what only a run
// reaches (CBS of host state, Lua, a memory or tokenizer outcome, a stop) belongs to the owned send.
pub(crate) fn admit_ollama(snapshot: &PreparationSnapshot) -> Result<Admission, PreparationError> {
    let admission = admit_route(snapshot, AdmissionStage::Reservation)?;
    super::service::admit_schema(snapshot, false)?;
    Ok(admission)
}

pub(super) fn admit_route(snapshot: &PreparationSnapshot, stage: AdmissionStage) -> Result<Admission, PreparationError> {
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
pub(super) fn record_units(snapshot: &PreparationSnapshot, fields: impl Iterator<Item = &'static str>) -> Result<Vec<RecordUnit>, PreparationError> {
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
