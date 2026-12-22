//! The optional emotion-model prompt evaluated against a Send's committed reply.

use super::{
    aux_request::{self, AuxContext, AuxPlan, Overrides},
    cbs::{self, Draws},
    inputs::{effective_settings, unsupported, PreparationError, PreparationSnapshot},
    ollama_decode::Cancellation,
    ollama_transport::TransportLimits,
    owner_response::{descriptor, stage_error, Refusal},
    preparation_effects::saved_text,
    prepare,
};
use risunest_ir::{
    chat::PromptMessage,
    chat_ml::parse_chat_ml,
    provider::OutputShape,
    stage::{HostReply, StageError, SubRequest, TextContext},
    Budget, Text, Value as Ir,
};
use serde_json::Value;

pub(super) fn enabled(root: &Value) -> bool {
    match &root["igpPrompt"] {
        Value::String(value) => !value.is_empty(),
        Value::Bool(_) | Value::Number(_) => true,
        _ => false,
    }
}

fn resolve(snapshot: &PreparationSnapshot, db: &Value, budget: &Budget, user_agent: &str) -> Result<AuxPlan, PreparationError> {
    aux_request::screen_request(snapshot, db, budget)?;
    let plan = aux_request::resolve("emotion", Overrides::default(), snapshot, db, snapshot.host.as_ref(), user_agent)?;
    if plan.needs_plugin_port() { return Err(unsupported("plugins")); }
    Ok(plan)
}

pub(super) fn admit(snapshot: &PreparationSnapshot, db: &Value, budget: &Budget) -> Result<(), PreparationError> {
    if !enabled(db) { return Ok(()); }
    if db["igpPrompt"].as_str().is_some_and(|prompt| cbs::uses_unavailable_registration(prompt, snapshot.host.as_ref())) {
        return Err(unsupported("cbs"));
    }
    resolve(snapshot, db, budget, "")?;
    Ok(())
}

pub(super) struct Request {
    plan: AuxPlan,
    request: SubRequest,
    user_name: Text,
}

pub(super) fn prepare(snapshot: &PreparationSnapshot, budget: &Budget, draws: &Draws, user_agent: &str)
    -> Result<Option<Request>, Refusal> {
    let failure = |error| match error {
        PreparationError::Unsupported(name) => Refusal::Failed(descriptor("unsupported-output", Some(&name), Some("igp"))),
        _ => Refusal::Failed(descriptor("invalid", Some("settings"), Some("igp"))),
    };
    let db = effective_settings(snapshot).map_err(failure)?;
    if !enabled(&db) { return Ok(None); }
    let build = || -> Result<Option<SubRequest>, StageError> {
        let Some(prompt) = prepare::stored_scalar(&db["igpPrompt"], budget)?.stored_text(budget)? else { return Ok(None); };
        let input = prepare::prompt_input(snapshot, budget)?;
        let mut parser = cbs::processor(&input, budget, draws, snapshot.host.as_ref())?;
        let context = TextContext::default();
        let parsed = parser.process(&prompt, &context, budget)?.text;
        if parsed.len_units() == 0 { return Ok(None); }
        let units = parsed.units().collect::<Vec<_>>();
        let parts = parse_chat_ml(&units, budget)?.ok_or_else(|| StageError::Invalid("igp.chatML".into()))?;
        let mut messages = Vec::with_capacity(parts.len());
        for part in parts {
            // parseChatML runs CBS once more on each message after extracting thoughts.
            let content = parser.process(&Text::from_units(&part.content, budget)?, &context, budget)?.text;
            let mut message = PromptMessage::new(part.role, content);
            message.thoughts = Some(part.thoughts.iter().map(|thought| Text::from_units(thought, budget)).collect::<Result<_, _>>()?);
            messages.push(message);
        }
        Ok(Some(SubRequest { mode: Text::from_str("emotion", budget)?, messages, options: Ir::Undefined, collect_plugin_stream: false }))
    };
    let Some(request) = build().map_err(stage_error)? else { return Ok(None); };
    let plan = resolve(snapshot, &db, budget, user_agent).map_err(failure)?;
    let names = prepare::names(snapshot, &db, budget).map_err(failure)?;
    let user_name = Text::from_str(&names.user_name, budget).map_err(|error| stage_error(error.into()))?;
    Ok(Some(Request { plan, request, user_name }))
}

impl Request {
    pub(super) async fn send(mut self, limits: TransportLimits, budget: &Budget, cancel: &Cancellation) -> Option<String> {
        let context = AuxContext { limits, budget, user_name: &self.user_name, character_name: None, hypa_v3: false, plugin_port: None };
        match aux_request::run(&mut self.plan, &self.request, context, cancel).await {
            Ok(HostReply::Llm(Ok(output))) if output.shape == OutputShape::Text && !cancel.is_cancelled() => output.texts.first().map(saved_text).filter(|text| !text.is_empty()),
            _ => None,
        }
    }
}
