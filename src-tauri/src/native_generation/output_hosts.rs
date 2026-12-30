//! What an output trigger asks of the reply's owner besides the page and its scripts: the models it calls and the
//! embeddings of its searches. The response worker owns its thread, so it waits here.

use super::{cbs::Draws, host_port::HostPort, inputs::{effective_settings, PreparationSnapshot}, memory_http::{Executor, Operation},
    memory_retrieval::terminal_failure, ollama_decode::{CancelOrigin, Cancellation}, ollama_transport::TransportLimits,
    owner::OwnerHost, owner_response::page_lost, preparation_effects::saved_text,
    preparation_owner::{self, AuxConfig, EmbeddingCaller, OwnerError}, prepare,
    request_triggers::{stored_at_once, RequestView, ViewRecords}, rng::{Dependency, DependencyCut},
    trigger_similarity::Search, triggers::{self, OutputCalls}};
use crate::persistent_store::commands::hypa::native_cache::NativeCache;
use futures::{executor::block_on, FutureExt};
use risunest_ir::stage::{Effect, HostReply, HostRequest, StageError, Step, SubRequest};
use risunest_ir::{Budget, Text, Value};
use risunest_prompt::response::{ResponseEffect, ResponseStage};
use risunest_records::root::copy;
use risunest_triggers::runner::SimilaritySearch;
use std::{borrow::Cow, future::Future, pin::pin, sync::Arc};

/// A search under the limits of its operation, which are wider than those of the reply.
struct OwnedSearch { search: Search, operation: Operation }

impl SimilaritySearch for OwnedSearch {
    fn search(&mut self, documents: Vec<Text>, query: Text, _: &Budget) -> Result<Step<Vec<Text>>, StageError> {
        self.search.search(documents, query, self.operation.budget())
    }

    fn resume(&mut self, reply: HostReply, _: &Budget) -> Result<Step<Vec<Text>>, StageError> {
        self.search.resume(reply, self.operation.budget())
    }
}

/// The hosts of the send that the calls use.
pub(super) struct Services<'a> {
    pub host: Option<&'a OwnerHost>,
    pub page: Option<&'a HostPort>,
    pub embedding: Option<&'a HostPort>,
    pub transport: TransportLimits,
    pub cancel: &'a Cancellation,
}

pub(super) struct OutputHosts { operation: Operation, executor: Option<Executor>, cut: DependencyCut }

impl OutputHosts {
    /// The hosts with the search the run holds, for a run that can ask a model or search.
    pub(super) fn capture(snapshot: &PreparationSnapshot, calls: OutputCalls, cache: Option<NativeCache>, cut: &DependencyCut)
        -> Result<Option<(Self, Option<Box<dyn SimilaritySearch + Send>>)>, StageError> {
        if !calls.models && !calls.search { return Ok(None); }
        let operation = preparation_owner::admit(Arc::new(())).map_err(terminal_failure)?;
        let search = calls.search.then(|| -> Result<Box<dyn SimilaritySearch + Send>, StageError> {
            let db = effective_settings(snapshot).map_err(|_| config())?;
            let search = Search::capture(&db, cut.clone(), cache.map(|cache| (&operation, cache)), operation.budget())?;
            Ok(Box::new(OwnedSearch { search, operation: operation.clone() }))
        }).transpose()?;
        Ok(Some((Self { operation, executor: None, cut: cut.clone() }, search)))
    }

    /// Whether `request` belongs to a model call or a search. A Google token count is another request.
    pub(super) fn serves(&self, request: &HostRequest) -> bool {
        match request {
            HostRequest::Llm(_) | HostRequest::Embed(_) => true,
            HostRequest::Http(_) => self.cut.pending(Dependency::TriggerSearch),
            _ => false,
        }
    }

    pub(super) fn answer<T>(&mut self, request: HostRequest, snapshot: &PreparationSnapshot, stage: &mut ResponseStage, services: &Services<'_>,
        resume: impl FnOnce(&mut ResponseStage, HostReply) -> Result<Step<T>, StageError>) -> Result<Step<T>, StageError> {
        let answered = match request {
            HostRequest::Llm(request) => self.model(&request, snapshot, stage, services),
            HostRequest::Embed(request) => {
                let call = preparation_owner::embedding_call(request, services.embedding, &self.operation, None, EmbeddingCaller::Lua);
                self.wait(services.cancel, async { call.await.map_err(owner_error) })
            }
            HostRequest::Http(request) => {
                if self.executor.is_none() {
                    self.executor = Some(Executor::new(self.operation.clone(), preparation_owner::http_limits(services.transport))
                        .map_err(terminal_failure)?);
                }
                let mut http = self.executor.take().expect("the executor was just set");
                let envelope = self.wait(services.cancel, async { http.execute(request, None).await.map_err(terminal_failure) })?;
                let step = http.resume(envelope, |reply| resume(stage, reply)).map_err(terminal_failure)?;
                self.executor = Some(http);
                return step;
            }
            _ => return Err(StageError::Invalid(Cow::Borrowed("output-trigger-host"))),
        };
        let answered = match answered {
            Ok(HostReply::Cancelled) | Err(StageError::Cancelled) if !services.cancel.is_cancelled() => Err(page_lost()),
            Ok(HostReply::Cancelled) => Err(StageError::Cancelled),
            answered => answered,
        };
        resume(stage, answered?)
    }

    /// Waits for one answer. Stop ends the request too, since nothing reads its answer.
    fn wait<T>(&self, cancel: &Cancellation, request: impl Future<Output = Result<T, StageError>>) -> Result<T, StageError> {
        let mut request = pin!(request);
        block_on(async {
            tokio::select! { biased;
                _ = cancel.cancelled() => {}
                result = &mut request => return result,
            }
            self.operation.cancel().cancel_as(CancelOrigin::Owner);
            // Takes back a call that the page still holds.
            let _ = request.as_mut().now_or_never();
            Err(StageError::Cancelled)
        })
    }

    fn model(&self, request: &SubRequest, snapshot: &PreparationSnapshot, stage: &ResponseStage, services: &Services<'_>)
        -> Result<HostReply, StageError> {
        let budget = self.operation.budget();
        let host = services.host.ok_or_else(config)?;
        let Some(Value::Bool(streaming)) = request.options.get(b"useStreaming", budget)? else { return Err(config()) };
        let db = effective_settings(snapshot).map_err(|_| config())?;
        let mut plan = triggers::llm_plan(snapshot, &db, &request.mode, *streaming, host.user_agent())?;
        let effects = || stage.pending_effects().iter().filter_map(|effect| match effect {
            ResponseEffect::Conversation(effect) => Some(effect),
            _ => None,
        });
        let names = prepare::names(snapshot, &db, budget).map_err(|_| config())?;
        let renamed = effects().filter_map(|effect| match effect {
            Effect::CharacterField { field, value } if field.equals_ascii(b"name") => Some(saved_text(value)),
            _ => None,
        }).last();
        if let Some(character) = renamed { plan.set_template_names(&character, &names.user_name); }
        // The stage's conversation has the reply and the variables, and not yet the messages the trigger edits.
        let writes = effects().filter(|effect| stored_at_once(effect) && !matches!(effect, Effect::ChatVariable { .. }))
            .map(|effect| effect.copy(budget)).collect::<Result<_, _>>()?;
        let view = RequestView { writes, in_trigger: true,
            records: Some(ViewRecords::Reply { character: copy(stage.character(), budget)?,
                    conversation: copy(stage.conversation(), budget)?, history_source: stage.history(budget)? }) };
        plan.capture_conversation(snapshot, &Draws::Fresh, view, budget).map_err(|_| config())?;
        let page = services.page.filter(|_| plan.uses_plugin_port());
        let mut config = AuxConfig::new(&Text::from_str(&names.user_name, budget)?, plan, budget)?;
        let port = services.page.filter(|port| port.page_available()).map(HostPort::follow_up);
        let call = preparation_owner::script_request(request, &mut config, services.transport, &self.operation, port.as_ref(), host, None);
        match self.wait(services.cancel, async { call.await.map_err(owner_error) })? {
            // The trigger gets no answer that it could store in place of the reply it works on.
            HostReply::Llm(Err(_)) | HostReply::Failed { .. } if page.is_some_and(|port| !port.page_available()) => Err(StageError::Cancelled),
            reply => Ok(reply),
        }
    }
}

fn config() -> StageError { StageError::Invalid(Cow::Borrowed("trigger-llm-config")) }

fn owner_error(error: OwnerError) -> StageError {
    match error {
        OwnerError::Http(error) => terminal_failure(error),
        OwnerError::Stage(error) => error,
        OwnerError::Join => StageError::Invalid(Cow::Borrowed("output-trigger-join")),
    }
}
