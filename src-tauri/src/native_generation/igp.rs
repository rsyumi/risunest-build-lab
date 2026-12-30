//! The optional emotion-model prompt evaluated against a Send's committed reply.

use super::{
    aux_request::{self, AuxContext, AuxPlan, Overrides},
    cbs::{self, Draws},
    emotion,
    host_port::HostPort,
    inputs::{effective_settings, PreparationError, PreparationSnapshot},
    ollama_decode::Cancellation,
    ollama_transport::TransportLimits,
    owner_response::{descriptor, stage_error, Refusal},
    preparation_effects::saved_text,
    prepare,
};
use super::request_triggers::RequestView;
use risunest_ir::{
    chat::PromptMessage,
    chat_ml::parse_chat_ml,
    stage::{HostReply, StageError, SubRequest, TextContext},
    Budget, Text, Value as Ir,
};
use serde_json::Value;
use std::sync::Arc;

pub(super) fn enabled(root: &Value) -> bool {
    match &root["igpPrompt"] {
        Value::String(value) => !value.is_empty(),
        Value::Bool(_) | Value::Number(_) => true,
        _ => false,
    }
}

fn resolve(snapshot: &PreparationSnapshot, db: &Value, user_agent: &str) -> Result<AuxPlan, PreparationError> {
    emotion::request_plan("emotion", Overrides::default(), snapshot, db, user_agent)
}

pub(super) fn admit(snapshot: &PreparationSnapshot, db: &Value) -> Result<(), PreparationError> {
    if !enabled(db) { return Ok(()); }
    resolve(snapshot, db, "")?;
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
    let mut plan = resolve(snapshot, &db, user_agent).map_err(failure)?;
    let keeps_history = plan.reads_conversation();
    plan.capture_conversation(snapshot, draws, RequestView::default(), budget).map_err(failure)?;
    // The request reads the messages after the reply's own work, without a database reader open over HTTP.
    if keeps_history { snapshot.history.detach(budget).map_err(stage_error)?; }
    let names = prepare::names(snapshot, &db, budget).map_err(failure)?;
    let user_name = Text::from_str(&names.user_name, budget).map_err(|error| stage_error(error.into()))?;
    Ok(Some(Request { plan, request, user_name }))
}

impl Request {
    pub(super) async fn send(mut self, limits: TransportLimits, budget: &Budget, cancel: &Cancellation, port: Option<&HostPort>) -> Option<String> {
        let context = AuxContext { limits, budget, user_name: &self.user_name, character_name: None, hypa_v3: false,
            plugin_port: port.map(|port| Arc::new(port.follow_up())) };
        match aux_request::run(&mut self.plan, &self.request, context, cancel).await {
            Ok(HostReply::Llm(Ok(output))) if !cancel.is_cancelled() =>
                emotion::answer_text(&output).map(saved_text).filter(|text| !text.is_empty()),
            _ => None,
        }
    }
}
