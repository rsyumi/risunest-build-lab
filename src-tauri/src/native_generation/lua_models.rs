//! The model calls of card and module Lua (`LLM`, `axLLM`, `simpleLLM`): what a send or a press needs for them before it
//! starts, and the calls themselves.

use super::{aux_request::{self, AuxPlan, Overrides}, host_port::HostPort, inlay_read,
    inputs::{effective_settings, unsupported, PreparationError, PreparationSnapshot}, lua_admission::Served, memory_http::Operation,
    ollama_decode::{CancelOrigin, Cancellation}, ollama_transport::TransportLimits, owner::{OutputLua, OwnerHost},
    preparation_effects::saved_text, preparation_owner::{self, AuxConfig, OwnerError}, prepare};
use crate::native_script::lua_thread::{HostAnswer, ModelCall, ModelMessage, ModelReplyForm, AUXILIARY_MODES};
use futures::{future::LocalBoxFuture, FutureExt};
use risunest_ir::chat::{MessageRole, Multimodal, MultimodalData, MultimodalKind, PromptMessage};
use risunest_ir::stage::{HostReply, InlayAnswer, InlayMedia, StageError, SubRequest};
use risunest_ir::{json, provider::OutputShape, Budget, OwnedVec, Text, Value as Ir};
use risunest_native_lua_experimental::HostValue;
use serde_json::Value;
use std::{borrow::Cow, cell::OnceCell, future::Future, pin::Pin, rc::Rc, task::{Context, Poll}};

type Answer = Result<HostAnswer, StageError>;

/// The models a script's calls can reach.
#[derive(Debug, Default)]
pub(super) struct Models { modes: Vec<&'static str>, streaming: bool }

impl Models {
    pub(super) fn is_empty(&self) -> bool { self.modes.is_empty() }

    /// A call of `LLM` or `simpleLLM` in `source`.
    pub(super) fn chat(&mut self, source: &str) { self.add("model", source); }

    /// A call of `axLLM` in `source`, whose options name the model by one of the mode names.
    pub(super) fn auxiliary(&mut self, source: &str) {
        for mode in AUXILIARY_MODES {
            if mode == "otherAx" || ['"', '\''].iter().any(|quote| source.contains(&format!("{quote}{mode}{quote}"))) {
                self.add(mode, source);
            }
        }
    }

    fn add(&mut self, mode: &'static str, source: &str) {
        if !self.modes.contains(&mode) { self.modes.push(mode); }
        self.streaming |= source.contains("streaming");
    }
}

fn plan(snapshot: &PreparationSnapshot, db: &Value, mode: &'static str, streaming: bool, user_agent: &str) -> Result<AuxPlan, PreparationError> {
    let options = Overrides { no_multi_gen: true, use_streaming: streaming, force_streaming: streaming, ..Default::default() };
    aux_request::resolve_script(mode, options, snapshot, db, snapshot.host.as_ref(), user_agent)
}

/// Whether a call of `models` needs the page. A call whose model cannot be used fails when the script makes it, if it does.
pub(super) fn needs_page(models: &Models, snapshot: &PreparationSnapshot) -> bool {
    if models.is_empty() { return false; }
    let Ok(db) = effective_settings(snapshot) else { return false; };
    let page = |mode, streaming| plan(snapshot, &db, mode, streaming, "").is_ok_and(|plan| plan.needs_plugin_port());
    models.modes.iter().any(|mode| page(mode, false) || models.streaming && page(mode, true))
}

/// The reply of a call that could not be made, as a failed request replies.
pub(super) fn failed(form: ModelReplyForm, message: Text, budget: &Budget) -> Answer {
    reply(form, false, ReplyValue::Text(message), budget)
}

fn reply(form: ModelReplyForm, success: bool, result: ReplyValue, budget: &Budget) -> Answer {
    if form == ModelReplyForm::Object { return Ok(HostAnswer::ModelObject { success, result: result.into_host() }); }
    let mut answer = Ir::Object(OwnedVec::new(budget)?);
    answer.define(Text::from_str("success", budget)?, Ir::Bool(success), budget)?;
    answer.define(Text::from_str("result", budget)?, result.into_ir(budget)?, budget)?;
    Ok(HostAnswer::Model(json::stringify(&answer, budget)?.ok_or_else(|| StageError::Invalid("lua-model-reply".into()))?))
}

/// What a model call uses of the run it belongs to.
#[derive(Clone, Copy)]
pub(super) struct ModelHost<'a> {
    pub host: &'a OwnerHost,
    pub port: Option<&'a HostPort>,
    pub lost: Option<&'a (dyn Fn() + Send + Sync)>,
}

/// One request of a running script. Dropping it ends the request, and takes back a call the page still holds.
struct Request<'a> { operation: Rc<OnceCell<Operation>>, pending: Option<LocalBoxFuture<'a, Answer>> }

impl Future for Request<'_> {
    type Output = Answer;
    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Answer> {
        let Some(pending) = &mut self.pending else { return Poll::Pending; };
        let answer = std::task::ready!(pending.as_mut().poll(context));
        self.pending = None;
        Poll::Ready(answer)
    }
}

impl Drop for Request<'_> {
    fn drop(&mut self) {
        let (Some(pending), Some(operation)) = (&mut self.pending, self.operation.get()) else { return; };
        operation.cancel().cancel_as(CancelOrigin::Owner);
        let _ = pending.as_mut().now_or_never();
    }
}

pub(super) fn serve<'a>(mut call: ModelCall, snapshot: &'a PreparationSnapshot, host: ModelHost<'a>, budget: &Budget, transport: TransportLimits,
    cancel: &'a Cancellation, output: Option<&'a OutputLua<'a>>) -> Served<'a> {
    let (rendered, view) = (std::mem::take(&mut call.rendered), call.view.take().unwrap_or_default());
    let planned = || -> Result<(AuxPlan, String), PreparationError> {
        let db = effective_settings(snapshot)?;
        aux_request::screen_request(snapshot, &db)?;
        let mut plan = plan(snapshot, &db, call.mode, call.streaming, host.host.user_agent())?;
        if plan.needs_plugin_port() && host.port.is_none() { return Err(unsupported("lua-host:LLMMain")); }
        plan.set_rendered(rendered, snapshot, budget)?;
        plan.capture_rules(snapshot, *view, budget)?;
        Ok((plan, prepare::names(snapshot, &db, budget)?.user_name))
    };
    let (mut plan, user_name) = match planned() {
        Ok(planned) => planned,
        Err(PreparationError::Unsupported(name)) => return Served::Failed(StageError::Unsupported(Cow::Owned(name))),
        Err(PreparationError::Invalid(name)) => return Served::Failed(StageError::Invalid(Cow::Owned(name))),
        Err(_) => return Served::Failed(StageError::Invalid("lua-model-config".into())),
    };
    if let Some(name) = &call.character_name { plan.set_template_names(&saved_text(name), &user_name); }
    let page = plan.needs_plugin_port();
    let operation = Rc::new(OnceCell::new());
    let started = operation.clone();
    let pending = async move {
        let operation = preparation_owner::admit_request().map_err(|_| StageError::Limit("lua-model".into()))?;
        let _ = started.set(operation.clone());
        request(call, plan, &user_name, host, transport, &operation).await
    }.boxed_local();
    let mut request = Request { operation, pending: Some(pending) };
    let pending = std::future::poll_fn(move |context| {
        if cancel.is_cancelled() || output.is_some_and(OutputLua::stop_requested) { return Poll::Ready(Err(StageError::Cancelled)); }
        Pin::new(&mut request).poll(context)
    }).boxed_local();
    if page { Served::PagePending(pending) } else { Served::Pending(pending) }
}

async fn request(call: ModelCall, plan: AuxPlan, user_name: &str, host: ModelHost<'_>, transport: TransportLimits, operation: &Operation) -> Answer {
    let budget = operation.budget();
    let mut messages = Vec::with_capacity(call.messages.len());
    for message in call.messages {
        match prompt_message(message, host.host, operation).await.map_err(stage_error)? {
            Ok(message) => messages.push(message),
            Err(message) => return Ok(HostAnswer::ModelError(message)),
        }
    }
    let request = SubRequest { mode: Text::from_str(call.mode, budget)?, messages, options: Ir::Undefined,
        collect_plugin_stream: call.form == ModelReplyForm::Json };
    let page = host.port.filter(|_| plan.uses_plugin_port());
    let mut config = AuxConfig::new(&Text::from_str(user_name, budget)?, plan, budget)?;
    let answered = preparation_owner::script_request(&request, &mut config, transport, operation, host.port, host.host, host.lost).await
        .map_err(stage_error)?;
    let (success, result) = match answered {
        // The script gets no answer that it could store in place of the reply it works on.
        HostReply::Llm(Err(_)) | HostReply::Failed { .. } if page.is_some_and(|port| !port.page_available()) => return Err(StageError::Cancelled),
        HostReply::Llm(Ok(mut output)) => match output.shape {
            // A reply of several lines is no success, but a script still gets its `[role, text]` pairs.
            OutputShape::Multiline(roles) if roles.len() == output.texts.len() => (false, ReplyValue::Lines(roles, output.texts)),
            shape => match output.texts.pop().filter(|_| output.texts.is_empty()) {
                Some(text) if shape == OutputShape::Text => (true, ReplyValue::Text(text)),
                Some(text) if shape == OutputShape::Streamed && call.form == ModelReplyForm::Json => (true, ReplyValue::Text(text)),
                // `simpleLLM` returns the `ReadableStream` itself, which reaches Lua as an empty table.
                Some(_) if shape == OutputShape::Streamed => (false, ReplyValue::Lines(Vec::new(), Vec::new())),
                _ => return Err(StageError::Invalid("lua-model-reply".into())),
            },
        },
        HostReply::Llm(Err(failure)) => {
            let mut text = Text::from_str("Error: ", budget)?;
            text.append(&match failure.sdk_message { Some(message) => message, None => Text::from_str("The request failed", budget)? })?;
            (false, ReplyValue::Text(text))
        }
        HostReply::Failed { message } => return Ok(HostAnswer::ModelError(message)),
        HostReply::Cancelled => return Err(StageError::Cancelled),
        HostReply::Unsupported(name) => return Err(StageError::Unsupported(name)),
        _ => return Err(StageError::Invalid("lua-model-reply".into())),
    };
    reply(call.form, success, result, budget)
}

/// What a script reads as the `result` of its call.
enum ReplyValue { Text(Text), Lines(Vec<MessageRole>, Vec<Text>) }

fn role_name(role: MessageRole) -> &'static str {
    match role { MessageRole::User => "user", MessageRole::Char => "char" }
}

impl ReplyValue {
    fn into_host(self) -> HostValue {
        let text = |text: &Text| HostValue::Text(text.units().collect());
        match self {
            Self::Text(value) => text(&value),
            Self::Lines(roles, texts) => HostValue::List(roles.iter().zip(&texts)
                .map(|(role, line)| HostValue::List(vec![HostValue::Text(role_name(*role).encode_utf16().collect()), text(line)])).collect()),
        }
    }

    fn into_ir(self, budget: &Budget) -> Result<Ir, StageError> {
        let (roles, texts) = match self {
            Self::Text(value) => return Ok(Ir::Text(value)),
            Self::Lines(roles, texts) => (roles, texts),
        };
        let mut lines = OwnedVec::new(budget)?;
        for (role, line) in roles.into_iter().zip(texts) {
            let mut pair = OwnedVec::new(budget)?;
            pair.push(Ir::Text(Text::from_str(role_name(role), budget)?))?;
            pair.push(Ir::Text(line))?;
            lines.push(Ir::Array(pair))?;
        }
        Ok(Ir::Array(lines))
    }
}

/// The message with the inlays it names, as they are stored, or the message of a failed read.
async fn prompt_message(message: ModelMessage, host: &OwnerHost, operation: &Operation) -> Result<Result<PromptMessage, Text>, OwnerError> {
    let mut prompt = PromptMessage::new(message.role, message.content);
    let mut media = Vec::new();
    for id in message.inlays {
        let (kind, data, width, height) = match inlay_read::original(id, host.inlays.as_ref(), operation).await? {
            InlayAnswer::Image { data, width, height } => (MultimodalKind::Image, data, width, height),
            InlayAnswer::Media { kind: InlayMedia::Audio, data } => (MultimodalKind::Audio, data, None, None),
            InlayAnswer::Media { kind: InlayMedia::Video, data } => (MultimodalKind::Video, data, None, None),
            InlayAnswer::Signature { text } => (MultimodalKind::Signature, text, None, None),
            InlayAnswer::Failed { message } => return Ok(Err(message)),
            InlayAnswer::Missing | InlayAnswer::Caption { .. } => continue,
            _ => return Err(StageError::Invalid("lua-model-inlay".into()).into()),
        };
        media.push(Multimodal { kind, data: MultimodalData::Inline(data), width, height, extra: Vec::new() });
    }
    if !media.is_empty() { prompt.multimodals = Some(media); }
    Ok(Ok(prompt))
}

fn stage_error(error: OwnerError) -> StageError {
    match error {
        OwnerError::Http(error) => super::memory_retrieval::terminal_failure(error),
        OwnerError::Stage(error) => error,
        OwnerError::Join => StageError::Invalid("lua-model-join".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_generation::{aux_request::tests::{plugin_capture, records}, cbs::{HostCapture, PluginCapture}, host_port::HostExchange,
        ollama_transport_tests::generation::loopback::{self, respond, End}, owner::OwnerLimits, owner_tests::first_message_trigger,
        prepare::PREPARATION_LIMITS};
    use crate::native_media::SendMedia;
    use crate::persistent_store::generation::preparation_tests::{database, stored};
    use risunest_ir::chat::Role;
    use serde_json::json;
    use std::{sync::Arc, time::Duration};

    #[tokio::test]
    async fn a_call_its_script_has_left_gives_the_page_back() {
        let (_directory, mut store, mut intent) = stored(&database(&json!({"preset":{"subModel":"pluginmodel:::synthetic"}})));
        let mut capture = HostCapture::new(vec![(0, 0)], 8_640_000_000_000_000);
        capture.page_calls = true;
        capture.plugins = Some(PluginCapture { settled: true, script_providers: plugin_capture("provider").aux_providers, ..Default::default() });
        intent.host = Some(capture);
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        let budget = Budget::new(PREPARATION_LIMITS, Arc::default()).unwrap();
        let (host, port, cancel) = (OwnerHost::new("Synthetic").unwrap(), HostPort::default(), Cancellation::new());
        let page = uuid::Uuid::new_v4();
        let (mut asked, mut ended) = (Vec::new(), Vec::new());
        for _ in 0..2 {
            let call = ModelCall { mode: "submodel", streaming: false, form: ModelReplyForm::Object, character_name: None, rendered: Vec::new(), view: None,
                messages: vec![ModelMessage { role: Role::User, content: Text::from_str("Hi.", &budget).unwrap(), inlays: Vec::new() }] };
            let served = serve(call, &snapshot, ModelHost { host: &host, port: Some(&port), lost: None }, &budget,
                OwnerLimits::production().transport, &cancel, None);
            let Served::PagePending(mut answer) = served else { panic!("a plugin model answers on the page") };
            asked.push(loop {
                let offer = tokio::select! {
                    answer = &mut answer => panic!("answered before the page: {answer:?}"),
                    offer = port.exchange(page, true, None, None, Duration::from_secs(20)) => offer.unwrap(),
                };
                match offer {
                    HostExchange::Call { id, .. } => break id.0,
                    HostExchange::Cancelled { id } => ended.push(id.0),
                    other => panic!("expected the plugin's call: {other:?}"),
                }
            });
        }
        assert_eq!(ended, [asked[0]]);
        assert_ne!(asked[0], asked[1]);
    }

    #[tokio::test]
    async fn a_script_sends_a_file_as_large_as_every_other_request_may() {
        let reply = json!({"choices":[{"message":{"role":"assistant","content":"Seen"}}]}).to_string();
        let server = loopback::serve(|_, _| vec![respond("200 OK", &[("Content-Type", "application/json")], vec![reply.into_bytes()], End::Finish)]).await;
        let mut db = database(&records(&json!({"subModel":"gpt4om","openAIKey":"synthetic"})));
        db["characters"][0]["triggerscript"] = first_message_trigger();
        let (_directory, mut store, intent) = stored(&db);
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        // As base64 more than one text of a preparation may hold.
        const FILE: usize = 60 << 20;
        let mut host = OwnerHost::new("Synthetic").unwrap();
        host.openai_test_url = Some(format!("{}/v1/chat/completions", server.origin));
        host.inlays = Some(Arc::new(|_, _, _, _, _| Ok(SendMedia::Stored { kind: "image".into(), mime: "image/png".into(), bytes: vec![0; FILE],
            width: Some(1), height: Some(1) })));
        let budget = Budget::new(PREPARATION_LIMITS, Arc::default()).unwrap();
        let text = |value: &str| Text::from_str(value, &budget).unwrap();
        let call = ModelCall { mode: "submodel", streaming: false, form: ModelReplyForm::Object, character_name: None, rendered: Vec::new(), view: None,
            messages: vec![ModelMessage { role: Role::System, content: text("Guide"), inlays: Vec::new() },
                ModelMessage { role: Role::User, content: text("Look"), inlays: vec![text("photo")] }] };
        let cancel = Cancellation::new();
        let served = serve(call, &snapshot, ModelHost { host: &host, port: None, lost: None }, &budget, OwnerLimits::production().transport, &cancel, None);
        let Served::Pending(answer) = served else { panic!("the model answers without the page") };
        let answer = answer.await;
        assert!(matches!(answer, Ok(HostAnswer::ModelObject { success: true, .. })), "{answer:?}");
        let requests = server.requests();
        let [sent] = requests.as_slice() else { panic!("{} requests", requests.len()) };
        let body: Value = serde_json::from_slice(&sent.body).unwrap();
        assert_eq!(body["messages"][0]["content"], "Edited");
        let url = body["messages"][1]["content"].as_array().unwrap().iter().find_map(|part| part["image_url"]["url"].as_str()).unwrap();
        assert_eq!(url.len(), "data:image/png;base64,".len() + FILE / 3 * 4);
    }
}
