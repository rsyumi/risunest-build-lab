//! The targets and provider requests of an auxiliary request.

use super::*;

pub(super) const DEFAULT_HTTP_ERROR_PREFIX: &str = "Error: error in request:";

/// `targ.aiModel` of a `requestChatData` call in `mode` that names no static model.
pub(in crate::native_generation) fn model_id<'a>(mode: &str, snapshot: &'a PreparationSnapshot, db: &'a Value) -> &'a Value {
    if let Some(id) = super::inputs::separate_model(mode, &db["seperateModelsForAxModels"], &db["seperateModels"]) { return id; }
    if mode == "model" { return &db["aiModel"]; }
    // setPreset keeps the root's subModel when the selected preset omits it, and loading the database gives a nullish
    // root subModel the default.
    static DEFAULT_SUB_MODEL: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| Value::from("gemini-3-flash-preview"));
    [snapshot.preset.get("subModel"), snapshot.root.get("subModel")].into_iter().flatten()
        .find(|model| !model.is_null()).unwrap_or(&*DEFAULT_SUB_MODEL)
}

pub(super) fn model_refusal(mode: &str) -> PreparationError {
    if mode == "memory" { unsupported("memory-model") } else { unsupported("model") }
}

pub(super) fn budget_refusal<E>(_: E) -> PreparationError { unsupported("requestBudget") }

/// The plan of a `requestChatData` call in `mode`, or the refusal of a request the native transports do not send as TS
/// would. `db` is the effective settings of the reserved records.
pub(in crate::native_generation) fn resolve(mode: &'static str, overrides: Overrides, snapshot: &PreparationSnapshot, db: &Value,
    host: Option<&HostCapture>, user_agent: &str) -> Result<AuxPlan, PreparationError> {
    if overrides.streaming(db) { return Err(unsupported("useStreaming")); }
    resolve_targets(mode, &overrides, snapshot, db, host, user_agent, Caller::Auxiliary)
}

/// Declarative Start triggers can also consume a stream, collected into one final text.
pub(in crate::native_generation) fn resolve_script(mode: &'static str, overrides: Overrides, snapshot: &PreparationSnapshot, db: &Value,
    host: Option<&HostCapture>, user_agent: &str) -> Result<AuxPlan, PreparationError> {
    resolve_targets(mode, &overrides, snapshot, db, host, user_agent, Caller::Script)
}

// A memory stage needs complete history to render a summary against the live prompt.
pub(in crate::native_generation) fn resolve_summary(snapshot: &PreparationSnapshot, db: &Value, user_agent: &str) -> Result<AuxPlan, PreparationError> {
    let full = snapshot.history.window.is_none() && snapshot.hypa_v3_window.is_none();
    summary_plan(snapshot, db, user_agent, full)
}

// Reopening a proposed suffix must still consider the full-history plan.
pub(in crate::native_generation) fn summary_uses_schema_cbs(snapshot: &PreparationSnapshot, db: &Value) -> bool {
    summary_plan(snapshot, db, "", true).is_ok_and(|plan| plan.targets.iter().any(|target| target.deferred_schema))
}

fn summary_plan(snapshot: &PreparationSnapshot, db: &Value, user_agent: &str, full: bool) -> Result<AuxPlan, PreparationError> {
    let overrides = Overrides { no_multi_gen: true, ..Default::default() };
    resolve_targets("memory", &overrides, snapshot, db, snapshot.host.as_ref(), user_agent, Caller::Summary { full })
}

pub(super) enum Caller { Standalone, Auxiliary, Script, Summary { full: bool } }

pub(super) fn resolve_targets(mode: &'static str, overrides: &Overrides, snapshot: &PreparationSnapshot, db: &Value,
    host: Option<&HostCapture>, user_agent: &str, caller: Caller) -> Result<AuxPlan, PreparationError> {
    if overrides.has_schema != overrides.schema.is_some()
        || (overrides.has_schema && (!matches!(caller, Caller::Standalone) || mode != "translate")) {
        return Err(unsupported("jsonSchema"));
    }
    if overrides.has_tools { return Err(unsupported("tools")); }
    let banned = BannedScripts::compile(db)?;
    let schema_cbs = match caller {
        Caller::Standalone => true,
        Caller::Script => snapshot.history.window.is_none() && snapshot.hypa_v3_window.is_none(),
        Caller::Summary { full } => full,
        Caller::Auxiliary => false,
    };
    let providers = host.and_then(|host| host.plugins.as_ref()).filter(|report| report.settled)
        .map(|report| if matches!(caller, Caller::Script) { report.script_providers.as_slice() } else { report.aux_providers.as_slice() })
        .unwrap_or_default();
    // The empty sentinel appended by requestChatData selects the mode model only at index zero.
    let fallback = array(&db["fallbackModels"][mode]);
    let single = overrides.static_model.as_deref().filter(|id| !id.is_empty());
    let mut targets = Vec::new();
    for explicit in profile::ordered_targets(fallback, single) {
        let id = explicit.or_else(|| model_id(mode, snapshot, db).as_str()).ok_or_else(|| model_refusal(mode))?;
        let mut defer = SchemaDeferral::default();
        let mut target = resolve_attempt(mode, id, overrides, snapshot, db, providers, user_agent, schema_cbs.then_some(&mut defer))?;
        target.deferred_schema = defer.used;
        // Only runLLMModel returns the provider's buffered choices directly to the caller.
        if target.attempt.openai().and_then(|config| config.multi_gen_count()).is_some() { return Err(unsupported("multiGen")); }
        target.explicit = explicit.map(str::to_owned);
        targets.push(target);
    }
    let http_error_prefix = host.and_then(HostCapture::http_error_prefix).unwrap_or(DEFAULT_HTTP_ERROR_PREFIX).into();
    let blank_fallback = single.is_none() && !fallback.is_empty() && truth(&db["fallbackWhenBlankResponse"]);
    let after_request = host.is_some_and(|host| host.has_after_request(false)) && targets.iter().any(|target| target.attempt.can_replace_after());
    let body_intercepters = host.is_some_and(HostCapture::has_body_intercepters) && targets.iter().any(|target| target.attempt.intercepts_body());
    Ok(AuxPlan { guard: None, progress: None, risu_access: overrides.risu_access, mode, direct: false, http_error_prefix, targets, blank_fallback, banned,
        before_request: host.is_some_and(HostCapture::has_before_request), after_request, body_intercepters })
}

pub(super) fn resolve_attempt(mode: &'static str, id: &str, overrides: &Overrides, snapshot: &PreparationSnapshot, db: &Value,
    providers: &[PluginProvider], user_agent: &str, defer_schema: Option<&mut SchemaDeferral>) -> Result<Target, PreparationError> {
    if catalog::is_gemini_image_model(id) { return Err(model_refusal(mode)); }
    if overrides.block_plugins && id.starts_with("pluginmodel:::") {
        let retries = snapshot.root["requestRetrys"].as_f64().unwrap_or(2.0) as u32;
        return Ok(Target::new(Attempt::BlockedPlugin(retries), false));
    }
    let profile = if id == "custom" || id.starts_with("pluginmodel:::") {
        Profile::Plugin
    } else {
        Profile::select_model(Some(id), &snapshot.preset, &snapshot.root).map_err(|error| match error {
            PreparationError::Unsupported(name) if name == "model" => model_refusal(mode),
            error => error,
        })?
    };
    let transport = profile.transport(&snapshot.root);
    if overrides.schema.is_some() && !matches!(transport,
        Profile::OpenAiCompatible | Profile::Gemini | Profile::Anthropic | Profile::Mistral) {
        return Err(unsupported("jsonSchema"));
    }
    let streaming = transport.check_streaming(SendMode::Ordinary, &snapshot.root, overrides.streaming(db))?;
    if profile != Profile::Ollama { screen(transport, id, snapshot, db)?; }
    let format = if transport.is_ollama() {
        let budget = Budget::new(PREPARATION_LIMITS, Arc::new(AtomicBool::new(false))).map_err(budget_refusal)?;
        ollama_transport::message_format(snapshot, transport == Profile::OllamaCloud, &budget)?
    } else { None };
    let ollama = match transport {
        Profile::Ollama => {
            let config = memory::ollama_config(db, user_agent).map_err(|_| model_refusal(mode))?;
            OllamaTarget { host: config.host.into(), model: config.model.into(), streaming, think: config.think,
                user_agent: user_agent.into(), cloud: None, additional: ollama_transport::additional(db)?, format }
        }
        Profile::OllamaCloud => {
            let config = super::service::capture_ollama(&snapshot.root, streaming, profile)?;
            OllamaTarget { host: config.host, model: config.model, streaming, think: config.think,
                user_agent: user_agent.into(), cloud: config.cloud, additional: config.additional, format }
        }
        _ => return compatible(transport, id, mode, overrides, snapshot, providers, streaming, defer_schema),
    };
    // Ollama applies its full MessageFormat here in the dispatcher, before either transport.
    Ok(Target::new(Attempt::Ollama(ollama), false))
}

fn request_schema(source: &dyn catalog::Source, explicit: Option<&str>, send_schema: bool, budget: &Budget,
    defer_schema: Option<&mut SchemaDeferral>) -> Result<(Option<Ir>, Option<Text>), BuildError> {
    match (static_schema(source, explicit, send_schema, budget), defer_schema) {
        (Err(BuildError::Unsupported("jsonSchema")), Some(defer)) if explicit.is_none() => {
            let text = |name: &str| source.get(name).unwrap_or(&Ir::Undefined).stored_text(budget);
            if send_schema {
                if text("jsonSchema")?.is_some_and(|schema| is_interface(&schema)) { defer.defer(); }
            }
            if text("extractJson")?.is_some() { defer.defer(); }
            // Validate all other provider settings now. The live schema replaces this value before dispatch.
            Ok((send_schema.then_some(Ir::Null), None))
        }
        (result, _) => result,
    }
}

// Literal JSON bypasses rendering, even inside descriptions. A caller that names its schema reads the whole reply.
fn static_schema(source: &dyn catalog::Source, explicit: Option<&str>, send_schema: bool, budget: &Budget)
    -> Result<(Option<Ir>, Option<Text>), BuildError> {
    if explicit.is_none() && !source.get("jsonSchemaEnabled").is_some_and(Ir::truthy) { return Ok((None, None)); }
    let text = |name: &str| source.get(name).unwrap_or(&Ir::Undefined).stored_text(budget);
    let dynamic = |value: &Text| risunest_cbs_experimental::cbs::parser::has_cbs_syntax(&value.units().collect::<Vec<_>>());
    let schema = if send_schema {
        let input = match explicit {
            Some(input) => Text::from_str(input, budget)?,
            None => text("jsonSchema")?.map_or_else(|| Text::from_str("", budget), Ok)?,
        };
        match convert_interface_to_schema(&input, budget, |input| {
            if dynamic(input) { return Err(StageError::Unsupported("jsonSchema".into())); }
            Ok(input.copy(budget)?)
        }) {
            Ok(schema) => Some(schema),
            Err(StageError::Invalid(message)) => return Err(BuildError::Thrown(Text::from_str(&message, budget)?)),
            Err(StageError::Unsupported(_)) => return Err(BuildError::Unsupported("jsonSchema")),
            Err(_) => return Err(BuildError::Unsupported("requestBudget")),
        }
    } else { None };
    if explicit.is_some() { return Ok((schema, None)); }
    let extract = text("extractJson")?.filter(|key| key.len_units() != 0);
    if extract.as_ref().is_some_and(dynamic) { return Err(BuildError::Unsupported("jsonSchema")); }
    Ok((schema, extract))
}

fn compatible(profile: Profile, id: &str, mode: &'static str, overrides: &Overrides, snapshot: &PreparationSnapshot,
    providers: &[PluginProvider], streaming: bool, mut defer_schema: Option<&mut SchemaDeferral>) -> Result<Target, PreparationError> {
    let instruct = profile::uses_instruct(Some(id), &snapshot.preset);
    let mut provider_fields;
    let fields = match profile {
        Profile::Anthropic => {
            let fields = if id == "ollama-cloud" { anthropic::OLLAMA_CLOUD_FIELDS } else { anthropic::FIELDS };
            // Claude extracts only buffered replies, by the stored schema. Bedrock always buffers.
            if overrides.schema.is_some() || (streaming && !catalog::is_bedrock_claude(id)) { fields } else {
                provider_fields = [fields, &["jsonSchemaEnabled", "extractJson", "jsonSchema"]].concat();
                &provider_fields
            }
        }
        Profile::Gemini => {
            provider_fields = [gemini::FIELDS, &["jsonSchema", "extractJson"]].concat();
            &provider_fields
        }
        Profile::Mistral => mistral::FIELDS,
        Profile::Plugin => plugin_transport::FIELDS,
        Profile::OpenAiCompatible => {
            provider_fields = openai::FIELDS.to_vec();
            provider_fields.push("jsonSchema");
            if instruct { provider_fields.extend_from_slice(&chat_template::FIELDS); }
            if id == "ollama-cloud" { provider_fields.extend_from_slice(openai::OLLAMA_CLOUD_FIELDS); }
            if streaming { provider_fields.extend(["localNetworkMode", "localNetworkTimeoutSec"]); }
            &provider_fields
        }
        // Only runLLMModel accepts NovelList's per-line speakers. Other callers expect one text.
        Profile::NovelList if overrides.direct => risunest_providers::novellist::project::FIELDS,
        Profile::Ollama | Profile::OllamaCloud | Profile::NovelList => return Err(model_refusal(mode)),
        _ => {
            provider_fields = profile::text_fields(profile);
            &provider_fields
        }
    };
    let budget = Budget::new(PREPARATION_LIMITS, Arc::new(AtomicBool::new(false))).map_err(budget_refusal)?;
    let fields = profile::request_fields(snapshot, id, fields);
    let records = profile::ProviderRecords::capture(snapshot, &fields, &budget)?;
    let settings = records.settings(&budget)?;
    // Text builders distinguish caller overrides from the stored values, even within a single request.
    let text = matches!(profile, Profile::TextTemplate(_) | Profile::NovelAi | Profile::LegacyInstruct | Profile::Echo | Profile::Cohere);
    let max_tokens = if text { None } else { overrides.max_tokens };
    let target = ProviderSource::new(&settings, &fields, &budget).map_err(budget_refusal)?
        .with_main_plugin(snapshot)
        .with_defaults(&budget).map_err(budget_refusal)?
        .for_target(profile, id, max_tokens, &budget).map_err(budget_refusal)?;
    if profile == Profile::Plugin {
        let provider = providers.iter().find(|provider| provider.matches_model(id, &snapshot.preset, &snapshot.root))
            .ok_or_else(|| model_refusal(mode))?;
        let config = PluginConfig::capture(&target, &budget, id, mode, provider)?;
        let first_system = profile::first_system_only(id, &target, Some(&config), &budget)?;
        return Ok(Target::new(Attempt::Compatible(CompatibleProvider::Plugin(Box::new(config))), first_system));
    }
    let first_system = profile::first_system_only(id, &target, None, &budget)?;
    if profile == Profile::NovelList {
        let provider = profile::novellist_config(&target, snapshot, &budget)?;
        return Ok(Target::new(Attempt::Compatible(provider), first_system));
    }
    // The request builders replay `<tool_call>` markers from the conversation being sent, as `decodeToolCall` reads it.
    let records = || ToolRecords::capture(&snapshot.history.conversation);
    let built = (|| -> Result<CompatibleProvider, BuildError> {
        if text {
            return profile::text_config_in_mode(profile, &target, snapshot, mode, overrides.max_tokens, overrides.temperature, &budget);
        }
        // A one-message request shows what every request of this plan refuses or throws.
        let messages = vec![PromptMessage::new(Role::User, Text::from_str(".", &budget)?)];
        Ok(match profile {
            Profile::Anthropic => {
                // requestClaude registers Messages requests for retrieval caching in every mode, except on Bedrock.
                let config = profile::anthropic_config_in_mode(&target, mode, &budget, defer_schema.as_deref_mut())?
                    .with_streaming(streaming).with_retrieval_caching(truth(&snapshot.root["claudeRetrivalCaching"])).with_tool_records(records());
                anthropic_transport::build(messages, &config, &budget)?;
                CompatibleProvider::Anthropic(Box::new(config))
            }
            Profile::Gemini => {
                let mut config = GeminiConfig::new(gemini::project(&target, &budget)?, streaming).with_mode(mode).with_tool_records(records());
                let (schema, extract) = request_schema(&target, overrides.schema.as_deref(), true, &budget, defer_schema.as_deref_mut())?;
                config.set_schema(schema, extract);
                config.build(messages, &budget)?;
                CompatibleProvider::Gemini(Box::new(config))
            }
            Profile::Mistral => {
                let projected = mistral::project_in_mode(&target, &Text::from_str(mode, &budget)?, &budget)?;
                let retry_count = snapshot.root["requestRetrys"].as_f64().unwrap_or(2.0) as u32;
                let config = MistralConfig::new(projected, retry_count).with_mode(mode).with_tool_records(records());
                config.build(messages, &budget)?;
                CompatibleProvider::Mistral(Box::new(config))
            }
            _ => {
                let bias = overrides.bias.iter().map(|(id, value)| Ok((Text::from_str(id, &budget)?, value.unwrap_or(f64::NAN))))
                    .collect::<Result<Vec<_>, Error>>()?;
                let mut config = profile::openai_config_in_mode(id, &target, &snapshot.root, mode, overrides.no_multi_gen, &budget)?
                    .with_streaming(streaming, profile::openai_stream_timeout(id, &target)).with_bias(bias).with_tool_records(records());
                if instruct {
                    let mut template = ChatTemplate::capture(&target, snapshot.host.as_ref(), &budget)?;
                    let names = profile::text_names(snapshot, &budget).map_err(|_| BuildError::Unsupported("requestBudget"))?;
                    template.set_names((!snapshot.history.character["name"].is_null()).then_some(names.character_name), names.user_name);
                    config.instruct_template = Some(template);
                }
                let (schema, extract) = request_schema(&target, overrides.schema.as_deref(), config.sends_schema(), &budget, defer_schema.as_deref_mut())?;
                config.set_schema(schema, extract);
                openai_transport::validate(messages, &mut config, &budget)?;
                CompatibleProvider::OpenAiCompatible(Box::new(config))
            }
        })
    })();
    match built {
        Ok(mut provider) => {
            if let (Profile::TextTemplate(TextModel::Ooba | TextModel::Mancer), CompatibleProvider::TextTemplate(config)) = (profile, &mut provider) {
                match profile::local_stop_strings(snapshot, &budget)? {
                    Some(stops) if stops.iter().any(|stop| risunest_cbs_experimental::cbs::parser::has_cbs_syntax(&stop.units().collect::<Vec<_>>())) => {
                        config.store_stop_strings(stops);
                        match defer_schema {
                            Some(defer) => defer.defer(),
                            None => config.render_stop_strings(&mut aux_context::schema(snapshot, &budget)?, &budget).map_err(aux_context::refusal)?,
                        }
                    }
                    stops => config.set_stop_strings(stops),
                }
            }
            if overrides.risu_access {
                provider = provider.with_tool_loop(ToolLoopSettings { remember_tool_usage: false, ..profile::tool_loop_settings(&snapshot.root) });
            }
            Ok(Target::new(Attempt::Compatible(provider), first_system))
        }
        Err(BuildError::Thrown(message)) => Ok(Target::new(Attempt::Thrown(message.units().collect()), first_system)),
        Err(BuildError::Unsupported(name)) => Err(unsupported(name)),
        Err(BuildError::Fail(_)) => Err(unsupported("requestBuild")),
        Err(BuildError::Budget(_)) => Err(unsupported("requestBudget")),
    }
}
