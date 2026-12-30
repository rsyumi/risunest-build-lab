use super::{
    cbs::HostCapture,
    host_port::{HostCall, HostPort},
    inputs::{fallback_when_blank, truth, PreparationError, PreparationSnapshot},
    ollama_transport::{self as transport, Failure, Stage, TransportContext},
    owner::{self, CompatibleProvider, Diagnostic, OwnerHost, OwnerLimits, ReadyConfig},
    preparation_effects::{saved_text, PreparedVariablePlan, RecordUnit},
    preparation_owner::{self, CompletionValue, OwnerError, Resources},
    prepare::{unescape_messages, PreparedOllamaTurn, PreparedSend, RequestSchema},
    profile::SendTarget,
    service, tool_driver, tools::Tools,
};
use super::request_triggers::{RequestView, Rules, ViewRecords};
use crate::native_mcp::McpOwner;
use crate::persistent_store::commands::hypa::native_cache::NativeCache;
use risunest_ir::{chat::PromptMessage, json, provider::ToolSpec, Budget, OwnedVec, Value as Ir};
use serde::Deserialize;
use serde_json::Value;
use std::future::Future;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum PreviewKind { Prompt, Body }

/// What a preview of one send shows. The body holds the provider key as the TS preview does, so it goes only to the
/// caller and has no `Debug`.
pub(super) enum Outcome {
    /// `previewFormated` as JSON: the prompt machine's message list before the request reformats it.
    Prompt(String),
    /// `previewBody`: the provider's own preview string.
    Body(String),
    /// The initiating page kept its accepted afterRequest result.
    BodyHandled,
    Limit,
    /// The start trigger set `stopSending`.
    Stopped,
    Preparation(PreparationError),
    Request(Diagnostic),
}

type VariableRead = crate::persistent_store::StoreResult<Option<(i64, Value)>>;

struct PreviewVariables<F> {
    read: F,
    revision: i64,
    previous: Option<Value>,
    after_request: bool,
    history: Option<risunest_ir::history::HistoryRef>,
}

impl<F: Fn(i64) -> R, R: Future<Output = VariableRead>> PreviewVariables<F> {
    // Request rules see the effects of Start and editprocess. This snapshot is never committed.
    fn stage(&mut self, snapshot: &mut PreparationSnapshot, plan: PreparedVariablePlan) -> Result<(), Diagnostic> {
        let history = &mut snapshot.history;
        // The captured view already includes edits across page boundaries, with their original stored fields.
        if let Some(edit) = plan.messages.filter(|_| self.history.is_none()) {
            let gap = || owner::EditFailure::Trigger(risunest_ir::stage::StageError::Invalid("history-gap".into())).diagnostic();
            for change in edit.ranges.into_iter().rev() {
                let start = change.start.checked_sub(history.offset()).ok_or_else(gap)?;
                let end = start.checked_add(change.base.len()).filter(|end| *end <= history.messages.len()).ok_or_else(gap)?;
                history.messages.splice(start..end, change.rows);
            }
        }
        if let Some(note) = plan.note { history.conversation["note"] = note.value; }
        for record in plan.records {
            let (object, key) = match record.unit {
                RecordUnit::Character(field) => (&mut history.character, field),
                RecordUnit::LocalLore => (&mut history.conversation, "localLore"),
                RecordUnit::Persona(id) => {
                    let Some(persona) = snapshot.root["personas"].as_array_mut()
                        .and_then(|personas| personas.iter_mut().find(|persona| persona["id"] == id)) else { continue };
                    (persona, "personaPrompt")
                }
            };
            if let Some(value) = record.value { object[key] = value; }
            else if let Some(fields) = object.as_object_mut() { fields.remove(key); }
        }
        if !plan.assignments.is_empty() {
            let state = &mut history.conversation["scriptstate"];
            self.previous = Some(state.clone());
            if !state.is_object() { *state = Value::Object(Default::default()); }
            for (name, value) in plan.assignments {
                let key = format!("${name}");
                if plan.removed.contains(&name) { state.as_object_mut().unwrap().remove(&key); }
                else { state[key] = value; }
            }
        }
        Ok(())
    }

    async fn refresh(&mut self, schema: Option<&mut RequestSchema>, state: &mut Value, budget: &Budget) -> Result<(), Failure> {
        let operation = if schema.is_some() { "schema-variables" } else { "request-variables" };
        let Some((revision, current)) = (self.read)(self.revision).await
            .map_err(|_| Failure::Type { stage: Stage::Request, operation })? else { return Ok(()) };
        // Apply only committed changes, keeping local preview effects and the prompt's draw state.
        if let Some(schema) = schema {
            schema.refresh_variables(self.previous.as_ref().unwrap_or(state), &current, budget).map_err(owner::schema_failure)?;
        }
        if let Some(previous) = &mut self.previous {
            let variables = state.as_object_mut().expect("staged script variables");
            for (key, value) in current.as_object().into_iter().flatten() {
                if previous.get(key) != Some(value) { variables.insert(key.clone(), value.clone()); }
            }
            for key in previous.as_object().into_iter().flat_map(|fields| fields.keys()) {
                if current.get(key).is_none() { variables.remove(key); }
            }
            *previous = current;
        } else { *state = current; }
        self.revision = revision;
        Ok(())
    }
}

/// Prepare with fresh draws and a read-only cache for memory, Additional Text and trigger searches. Drop variable and memory plans.
pub(super) async fn prepare<R: Future<Output = VariableRead>>(snapshot: PreparationSnapshot, kind: PreviewKind, host: &OwnerHost, port: Option<Arc<HostPort>>,
    mcp: McpOwner, cache: NativeCache, max_bytes: usize, emotions: &Mutex<Vec<String>>, read_variables: impl Fn(i64) -> R) -> Outcome {
    let port = port.map(|port| Arc::new(HostPort::clone(&port).with_mcp()));
    let operation = match preparation_owner::admit(Arc::new(())) {
        Ok(operation) => operation,
        Err(error) => return Outcome::Preparation(service::owner_error(&OwnerError::Http(error))),
    };
    let id_bytes = snapshot.history.lua_history.as_ref().map_or(0, |source| source.preview_id_bytes());
    let _id_charge = match operation.budget().reserve_owned(id_bytes) {
        Ok(charge) => charge,
        Err(error) => return Outcome::Preparation(service::owner_error(&OwnerError::from(error))),
    };
    let cancel = operation.cancel().clone();
    let resources = match Resources::for_snapshot(operation, OwnerLimits::production().transport, host, None, Some(cache.read_only())) {
        Ok(resources) => resources.with_embedding_port(port.clone()).with_preview_port(port.clone())
            .with_prompt_only(kind == PreviewKind::Prompt),
        Err(error) => return Outcome::Preparation(service::owner_error(&OwnerError::Http(error))),
    };
    let preparing = preparation_owner::prepare(snapshot, resources);
    tokio::pin!(preparing);
    let result = if let Some(port) = &port {
        tokio::select! { biased;
            _ = port.closed() => { cancel.cancel(); preparing.await }
            result = &mut preparing => result,
        }
    } else { preparing.await };
    let (value, _retention) = result.into_parts();
    let diagnostic = service::completion_diagnostic(&value);
    let CompletionValue::Prepared { snapshot, attempt } = value else {
        return Outcome::Preparation(diagnostic.unwrap_or_else(|| PreparationError::Invalid("preparation-terminal".into())));
    };
    let mut prepared = match attempt.result {
        Ok(PreparedSend::Turn(prepared)) => prepared,
        Ok(PreparedSend::Stopped) => return Outcome::Stopped,
        Err(error) => return Outcome::Preparation(error),
    };
    let limits = OwnerLimits::production();
    let mut context = match TransportContext::new(limits.compat, cancel.clone()) {
        Ok(context) => context,
        Err(_) => return Outcome::Preparation(PreparationError::Invalid("preview-limits".into())),
    };
    if kind == PreviewKind::Prompt {
        let messages = prepared.before_request.as_deref().or(prepared.buffered_messages.as_deref()).unwrap_or_default();
        return prompt(messages, &context.budget).map(Outcome::Prompt)
            .unwrap_or_else(|failure| Outcome::Request(owner::transport_failure(&failure)));
    }
    let renamed = attempt.variables.character_name_write().map(str::to_owned);
    let (mut config, targets) = match service::preview_config(&mut prepared, &snapshot, host, renamed.as_deref()) {
        Ok(config) => config,
        Err(error) => return Outcome::Preparation(error),
    };
    config.set_chat(&snapshot.history.conversation);
    // The request worker takes the snapshot. Only fallback model IDs borrow its settings.
    let ids: Vec<_> = targets.as_slice().iter().map(|target| target.id.to_owned()).collect();
    let mut remaining = targets.zip(&ids).map(|(target, id)| {
        let SendTarget { explicit, blocked_plugin, profile, bedrock, streaming, batch, gemini_image_output, multi_gen, .. } = target;
        SendTarget { id, explicit, blocked_plugin, profile, bedrock, streaming, batch, gemini_image_output, multi_gen }
    }).collect::<Vec<_>>().into_iter();
    let mut snapshot = Box::new(snapshot);
    let rendering = async {
        let failed = |failure| owner::transport_failure(&failure);
        let mut variables = PreviewVariables { read: read_variables, revision: snapshot.history.revision, previous: None,
            after_request: false, history: attempt.preview_history };
        if prepared.request_triggers { variables.stage(&mut snapshot, attempt.variables)?; }
        // `getTools()` runs once, before the first model's hooks.
        let mut offered = list_tools(std::mem::take(&mut prepared.tools), mcp, port.clone(), &context).await.map_err(failed)?;
        config.offer_tools(&mut offered);
        if remaining.len() != 0 {
            let blank_advances = fallback_when_blank(&snapshot.preset, &snapshot.root);
            let mut prompt = owner::FallbackPrompt::new(&mut prepared, &snapshot);
            prompt.bind(&mut prepared, &mut config, &context.budget, true).map_err(failed)?;
            let after = snapshot.host.as_ref().is_some_and(|host| host.has_after_request(false));
            while let Some(target) = remaining.next() {
                // A model that rejects the tools fails before it builds a request, and the next model answers.
                if !config.rejects_tools() {
                    let (body, current) = render_body(snapshot, &mut prepared, &mut config, port.as_deref(), &context, &mut variables).await?;
                    snapshot = current;
                    if body.len() > max_bytes { return Ok(Outcome::Limit); }
                    if !blank_advances { return Ok(Outcome::Body(body)); }
                    if after {
                        let process_emotions = std::mem::take(&mut *emotions.lock().unwrap_or_else(|error| error.into_inner()));
                        let call = HostCall::PreviewBody { body, process_emotions };
                        let answer = owner::ask_replacer(call, port.as_deref(), &cancel, &context.budget).await.and_then(owner::replacer_result)
                            .map_err(|error| error.diagnostic("replacer-after"))?;
                        match answer {
                            Some(Ir::Bool(true)) => variables.after_request = true,
                            Some(Ir::Bool(false)) => return Ok(Outcome::BodyHandled),
                            _ => return Err(owner::ReplacerFailure::Failed { detail: "result", message: None }.diagnostic("replacer-after")),
                        }
                    } else if !body.encode_utf16().all(risunest_ir::text::is_whitespace) {
                        return Ok(Outcome::Body(body));
                    }
                }
                context.budget.restart_interval().map_err(|error| failed(transport::at(Stage::Request, error)))?;
                let mut next = match service::preview_fallback(&mut prepared, &snapshot, host, renamed.as_deref(), target) {
                    Ok(next) => next,
                    Err(error) => return Ok(Outcome::Preparation(error)),
                };
                next.config.set_chat(&snapshot.history.conversation);
                config.return_tools(&mut offered);
                prompt.advance_target(&mut prepared, &mut config, &context.budget, next, remaining.len() != 0).map_err(failed)?;
                config.offer_tools(&mut offered);
            }
        }
        render_body(snapshot, &mut prepared, &mut config, port.as_deref(), &context, &mut variables).await.map(|(body, _)| Outcome::Body(body))
    };
    let result = if let Some(port) = &port {
        tokio::select! { biased;
            _ = port.closed() => { cancel.cancel(); Err(owner::transport_failure(&Failure::Cancelled)) }
            result = rendering => result,
        }
    } else { rendering.await };
    result.unwrap_or_else(Outcome::Request)
}

/// The definitions of the selected tools, as the request writes them. A preview calls none.
async fn list_tools(selection: super::tool_entries::ToolSelection, mcp: McpOwner, port: Option<Arc<HostPort>>, context: &TransportContext)
    -> Result<Vec<ToolSpec>, Failure> {
    if selection.entries.is_empty() { return Ok(Vec::new()); }
    let mut tools = Tools::for_preview(mcp, selection, port, context.cancel.clone()).map_err(tool_driver::tools_failure)?;
    let listed = tools.list(&context.budget).await.map_err(tool_driver::tools_failure)?;
    Ok(listed.into_iter().map(super::tools::Listed::into_spec).collect())
}

async fn render_body<R: Future<Output = VariableRead>>(mut snapshot: Box<PreparationSnapshot>, prepared: &mut PreparedOllamaTurn, config: &mut ReadyConfig,
    port: Option<&HostPort>, context: &TransportContext, variables: &mut PreviewVariables<impl Fn(i64) -> R>)
    -> Result<(String, Box<PreparationSnapshot>), Diagnostic> {
    let budget = &context.budget;
    let before = snapshot.host.as_ref().is_some_and(HostCapture::has_before_request);
    let edited = before || prepared.request_triggers;
    let refresh = before || variables.after_request || super::memory::summary_page_calls(&snapshot)
        || snapshot.host.as_ref().is_some_and(HostCapture::has_edit_process);
    let mut previous = None;
    let edit = if edited {
        let messages = match config {
            ReadyConfig::Ollama(_) => prepared.before_request.as_mut().expect("request prompt"),
            ReadyConfig::Compatible { messages, .. } => messages,
        };
        Some(owner::begin_request_edit(messages, &mut previous, port, context, true, "model", before).await
            .map_err(|error| error.diagnostic("replacer-before"))?)
    } else { None };
    let replaced = match edit {
        Some(edit) if prepared.request_triggers => {
            if refresh {
                variables.refresh(prepared.schema.as_mut(), &mut snapshot.history.conversation["scriptstate"], budget).await
                    .map_err(|failure| owner::transport_failure(&failure))?;
            }
            let records = variables.history.clone().map(ViewRecords::History);
            let rules = Rules::capture(&snapshot, RequestView { records, ..Default::default() }, budget)
                .map_err(|error| owner::EditFailure::Trigger(error).diagnostic())?;
            Some(edit.finish(rules, false).await.map_err(|error| error.diagnostic())?.0)
        }
        Some(edit) => Some(edit.finish(None, false).await.map_err(|error| error.diagnostic())?.0),
        None => None,
    };
    let raw = match config {
        ReadyConfig::Ollama(config) => {
            prepared.before_request = None;
            transport::format_messages(prepared, replaced, budget).map_err(|failure| owner::transport_failure(&failure))?;
            let captured = config.captured();
            transport::preview(prepared, &captured, config.cloud(), &ollama_source(&snapshot.root),
                ollama_stream(&snapshot.root, captured.streaming).as_ref(), OwnerLimits::production().transport, budget)
        }
        ReadyConfig::Compatible { provider, messages, first_system, .. } => {
            let messages = replaced.unwrap_or_else(|| std::mem::take(messages));
            owner::check_first_system(*first_system, &messages).map_err(|failure| owner::transport_failure(&failure))?;
            if let Some(diagnostic) = provider.take_bias_error(prepared) { return Err(*diagnostic); }
            if refresh && !prepared.request_triggers {
                if let Some(schema) = prepared.schema.as_mut().filter(|schema| provider.uses_schema_variables(schema, true)) {
                    variables.refresh(Some(schema), &mut snapshot.history.conversation["scriptstate"], budget).await
                        .map_err(|failure| owner::transport_failure(&failure))?;
                }
            }
            match provider {
                // `requestEcho` ignores `previewBody`: it waits, then the preview shows its answer.
                CompatibleProvider::Echo(config) => config.preview(budget).await.map(|text| saved_text(&text)),
                provider => Box::pin(body(provider, messages, edited, prepared.schema.as_mut(), context)).await,
            }
        }
    }.map_err(|failure| owner::transport_failure(&failure))?;
    // The page applies afterRequest to the same escaped body it receives for display.
    Ok((escaped(&snapshot, raw), snapshot))
}

fn prompt(messages: &[PromptMessage], budget: &Budget) -> Result<String, Failure> {
    let at = |error| transport::at(Stage::Request, error);
    let mut values = OwnedVec::new(budget).map_err(at)?;
    for message in messages { values.push(message.to_value(budget).map_err(at)?).map_err(at)?; }
    let text = json::stringify(&Ir::Array(values), budget).map_err(at)?
        .ok_or(Failure::Type { stage: Stage::Request, operation: "serialize-request" })?;
    Ok(text.as_unicode().expect("JSON.stringify escapes isolated units").to_owned())
}

// The owned dispatch's unescape, then the family's own request build.
async fn body(provider: &mut CompatibleProvider, mut messages: Vec<PromptMessage>, edited: bool,
    schema: Option<&mut RequestSchema>, context: &TransportContext) -> Result<String, Failure> {
    let budget = &context.budget;
    if !edited { unescape_messages(&mut messages, budget).map_err(|error| transport::at(Stage::Request, error))?; }
    if let CompatibleProvider::OpenAiCompatible(config) = provider {
        config.resolve_openrouter(OwnerLimits::production().transport, context).await?;
    }
    provider.apply_schema(schema, true, budget)?;
    let text = match provider {
        CompatibleProvider::OpenAiCompatible(config) => super::openai_transport::preview(messages, config, budget)?,
        CompatibleProvider::Anthropic(config) => super::anthropic_transport::preview(messages, config, budget)?,
        CompatibleProvider::Gemini(config) => config.preview(messages, budget)?,
        CompatibleProvider::Mistral(config) => config.preview(messages, budget)?,
        CompatibleProvider::TextTemplate(config) => config.preview(messages, budget)?,
        CompatibleProvider::NovelAi(config) => config.preview(budget)?,
        CompatibleProvider::NovelList(config) => config.preview(messages, budget)?,
        CompatibleProvider::LegacyInstruct(config) => config.preview(budget)?,
        CompatibleProvider::Echo(_) => unreachable!("an Echo preview has no request body"),
        CompatibleProvider::Cohere(config) => config.preview(messages, budget)?,
        CompatibleProvider::Plugin(_) | CompatibleProvider::BlockedPlugin(_) =>
            return Ok(r#"{"error":"Plugin is not supported in preview mode"}"#.to_owned()),
        CompatibleProvider::Unbuilt(target) => return Err(target.failure()),
    };
    text.as_unicode().map(str::to_owned).ok_or(Failure::Type { stage: Stage::Request, operation: "serialize-request" })
}

// `requestChatData` applies `risuEscape` to a successful result when the chatroom escapes its output, and the body
// preview is such a result.
fn escaped(snapshot: &PreparationSnapshot, body: String) -> String {
    if !truth(&snapshot.history.character["escapeOutput"]) { return body; }
    body.chars().map(|unit| match unit { '{' => '\u{e9b8}', '}' => '\u{e9b9}', '(' => '\u{e9ba}', ')' => '\u{e9bb}', unit => unit }).collect()
}

// `db.ollamaModelSource`, which database loading defaults from the selected models.
fn ollama_source(root: &Value) -> Value {
    match root.get("ollamaModelSource") {
        Some(source) if !source.is_null() => source.clone(),
        _ => Value::from(if root["aiModel"] == "ollama-cloud" || root["subModel"] == "ollama-cloud" { "cloud" } else { "local" }),
    }
}

// `db.useStreaming && arg.useStreaming` as `requestChatDataMain` sets it: the stored value when it is falsy, otherwise the
// first target's delivery, which `escapeOutput` turns off; none when it is not stored.
fn ollama_stream(root: &Value, streaming: bool) -> Option<Value> {
    root.get("useStreaming").map(|value| if truth(value) { Value::Bool(streaming) } else { value.clone() })
}
