//! Additional Text, trigger and dynamic asset similarity searches. As in `new HypaProcesser()`,
//! local models run through the page's embedding call and remote
//! models over native HTTP.

use super::{
    host_port::HostPort,
    inputs::{array, PreparationSnapshot},
    memory_http::{Executor, Operation},
    memory_retrieval::terminal_failure,
    ollama_transport::TransportLimits,
    preparation_owner::{embedding_call, http_limits, EmbeddingCaller, OwnerError},
    rng::{Dependency, DependencyCut},
};
use crate::{native_script::lua_thread::HostAnswer, persistent_store::commands::hypa::native_cache::NativeCache};
use risunest_ir::{stage::{HostReply, HostRequest, StageError, Step, TriggerRequest}, Budget, Charge, OwnedVec, Text, Value as Ir};
use risunest_memory::hanurai::{Retrieval, RetrievalOutput};
use risunest_triggers::{input::TriggerInput, runner::SimilaritySearch};
use serde_json::{json, Value};
use std::{borrow::Cow, sync::Arc};

/// The embedding model `hypaModel || 'MiniLM'` names, where the route runs it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Model { Local, Remote }

fn decline() -> StageError { StageError::Unsupported(Cow::Borrowed("memory-local-embedding")) }
fn invalid(name: &'static str) -> StageError { StageError::Invalid(Cow::Borrowed(name)) }

/// A local search requires the page's embedding host.
pub(super) fn admit(snapshot: &PreparationSnapshot, db: &Value, trigger: &TriggerInput, request: &TriggerRequest, budget: &Budget)
    -> Result<Option<Model>, StageError> {
    if !risunest_triggers::runner::reaches_similarity(trigger, request, budget).map_err(super::triggers::route_error)? { return Ok(None); }
    model(snapshot, db).map(Some)
}

pub(super) fn model(snapshot: &PreparationSnapshot, db: &Value) -> Result<Model, StageError> {
    search_model(db, snapshot.host.as_ref().is_some_and(|host| host.local_mini_lm)).ok_or_else(decline)
}

pub(super) fn search_model(db: &Value, local_host: bool) -> Option<Model> {
    if super::memory::local_model(db).is_some() { return local_host.then_some(Model::Local); }
    super::memory::remote_embedding(db).map(|_| Model::Remote)
}

pub(super) fn settings(db: &Value) -> Value {
    if db["hypaModel"].as_str().is_some_and(super::memory::voyage_model) {
        return json!({ "hypaModel": db["hypaModel"], "voyageApiKey": db["voyageApiKey"] });
    }
    let custom = &db["hypaCustomSettings"];
    json!({ "hypaModel": db["hypaModel"], "supaMemoryKey": db["supaMemoryKey"],
        "hypaCustomSettings": { "url": custom["url"], "model": custom["model"], "key": custom["key"] } })
}

/// Whether the stored triggers hold a search at all, read without evaluating them: the owned run then opens the cache.
pub(super) fn may_search(snapshot: &PreparationSnapshot, embedded: Option<&Value>) -> bool {
    let searches = |triggers: &Value| array(triggers).iter().flat_map(|trigger| array(&trigger["effect"]))
        .any(|effect| match effect["type"].as_str() {
            Some("checkSimilarity" | "v2CheckSimilarity") => true,
            Some("triggerlua") => effect["code"].as_str().is_some_and(|code| code.contains("similarity")),
            Some("runtrigger") => effect["value"].as_str().is_some_and(|name| name.contains("similarity")),
            Some("v2RunTrigger") => effect["target"].as_str().is_some_and(|name| name.contains("similarity")),
            _ => false,
        });
    searches(&snapshot.history.character["triggerscript"])
        || array(&snapshot.root["modules"]).iter().chain(embedded).any(|module| searches(&module["trigger"]))
}

/// The search the start trigger stage holds, or `None` when the stored triggers reach none.
pub(super) fn stage(snapshot: &PreparationSnapshot, db: &Value, trigger: &TriggerInput, cut: DependencyCut,
    cache: Option<(&Operation, NativeCache)>, budget: &Budget) -> Result<Option<Box<dyn SimilaritySearch + Send>>, StageError> {
    let Some(model) = admit(snapshot, db, trigger, &super::triggers::start(), budget)? else { return Ok(None); };
    Ok(Some(Box::new(Search::capture(db, model, cut, cache, budget)?)))
}

/// Drive the same retrieval while its caller is suspended on the Lua thread. Only hard cancellation ends a search.
pub(super) async fn lua(snapshot: &PreparationSnapshot, source: Text, values: Vec<Text>, operation: &Operation,
    cache: Option<NativeCache>, transport: TransportLimits, port: Option<&HostPort>) -> Result<HostAnswer, StageError> {
    let budget = operation.budget();
    // Embedding settings belong to the database, outside the selected preset's mirrors.
    let db = &snapshot.root;
    let model = model(snapshot, db)?;
    let mut search = Search::capture(db, model, DependencyCut::default(), cache.map(|cache| (operation, cache)), budget)?;
    let mut executor = None;
    let step = search.search(values, source, budget);
    match drive(step, |reply| search.resume(reply, budget), operation, transport, port, &mut executor).await {
        Ok(ranked) => {
            let mut result = OwnedVec::new(budget)?;
            for text in ranked { result.push(Ir::Text(text))?; }
            Ok(HostAnswer::Similarity(HostReply::Value(Ir::Array(result))))
        }
        Err(StageError::Host(message)) => {
            let message = Text::from_units(&message, budget)?;
            // Voyage rejects with an Error, as do local failures. Other HTTP failures reject with a string.
            let voyage = db["hypaModel"].as_str().is_some_and(super::memory::voyage_model);
            Ok(if executor.is_some() && !voyage { HostAnswer::Similarity(HostReply::Failed { message }) }
                else { HostAnswer::SimilarityError(message) })
        }
        Err(error) => Err(error),
    }
}

async fn drive<T>(mut step: Result<Step<T>, StageError>, mut resume: impl FnMut(HostReply) -> Result<Step<T>, StageError>,
    operation: &Operation, transport: TransportLimits, port: Option<&HostPort>, executor: &mut Option<Executor>) -> Result<T, StageError> {
    loop {
        operation.budget().check()?;
        step = match step? {
            Step::Done(output) => return Ok(output),
            Step::NeedsHost(HostRequest::Embed(request)) => {
                let reply = embedding_call(request, port, operation, None, EmbeddingCaller::Lua).await.map_err(|error| match error {
                    OwnerError::Stage(error) => error,
                    OwnerError::Http(error) => terminal_failure(error),
                    OwnerError::Join => invalid("similarity-join"),
                })?;
                resume(reply)
            }
            Step::NeedsHost(HostRequest::Http(request)) => {
                if executor.is_none() {
                    *executor = Some(Executor::new(operation.clone(), http_limits(transport)).map_err(terminal_failure)?);
                }
                let http = executor.as_mut().ok_or_else(|| invalid("similarity-http"))?;
                let envelope = http.execute(request, None).await.map_err(terminal_failure)?;
                http.resume(envelope, &mut resume).map_err(terminal_failure)?
            }
            Step::NeedsHost(_) => return Err(invalid("similarity-host")),
        };
    }
}

pub(super) struct AssetSearch {
    retrieval: Box<dyn Retrieval + Send>,
    prepared: bool,
    identity: [Text; 3],
    operation: Operation,
    transport: TransportLimits,
    port: Option<Arc<HostPort>>,
}

pub(super) fn asset_search(snapshot: &PreparationSnapshot, operation: &Operation, cache: Option<NativeCache>,
    transport: TransportLimits, port: Option<Arc<HostPort>>) -> Result<AssetSearch, StageError> {
    let budget = operation.budget();
    let db = &snapshot.root;
    let local = model(snapshot, db)? == Model::Local;
    let retrieval = super::memory::search_retrieval(db, local, DependencyCut::default(), Dependency::TriggerSearch,
        cache.map(|cache| (operation, cache)), budget)?;
    let name = super::memory::local_model(db).or_else(|| super::memory::remote_embedding(db)).ok_or_else(decline)?;
    let custom = |field: &str| if name == "custom" { db["hypaCustomSettings"][field].as_str().unwrap_or_default() } else { "" };
    let identity = [Text::from_str(name, budget)?, Text::from_str(custom("url"), budget)?, Text::from_str(custom("model"), budget)?];
    Ok(AssetSearch { retrieval: Box::new(retrieval), prepared: false, identity, operation: operation.clone(), transport, port })
}

impl AssetSearch {
    pub(super) fn identity(&self) -> (&str, &str, &str) {
        let [name, url, model] = &self.identity;
        (name.as_unicode().unwrap_or_default(), url.as_unicode().unwrap_or_default(), model.as_unicode().unwrap_or_default())
    }

    /// The response worker owns one fixed list of names. Only an unknown reference needs vectors.
    pub(super) fn best(&mut self, names: &[Text], query: Text) -> Result<Option<Text>, StageError> {
        let budget = self.operation.budget();
        let mut executor = None;
        let retrieval = &mut self.retrieval;
        let mut finish = |step, retrieval: &mut dyn Retrieval| {
            let result = futures::executor::block_on(drive(step, |reply| retrieval.resume(reply, budget), &self.operation,
                self.transport, self.port.as_deref(), &mut executor));
            if matches!(result, Err(StageError::Cancelled)) && !self.operation.cancel().is_cancelled() {
                super::owner::output_authority_lost(self.operation.cancel());
            }
            result
        };
        if !self.prepared {
            let documents = names.iter().map(|text| text.copy(budget)).collect::<Result<Vec<_>, _>>()?;
            let step = retrieval.prepare(documents, budget);
            let RetrievalOutput::Prepared = finish(step, retrieval.as_mut())? else { return Err(invalid("asset-prepare")); };
            self.prepared = true;
        }
        let step = retrieval.query(query, budget);
        let RetrievalOutput::Scored(scored) = finish(step, retrieval.as_mut())? else { return Err(invalid("asset-query")); };
        Ok(scored.into_iter().next().and_then(|row| row.document))
    }
}

struct Running { retrieval: Box<dyn Retrieval + Send>, query: Option<Text> }

pub(super) struct Search {
    /// The settings `HypaProcesser` reads, in the shape the memory retrieval reads them.
    settings: Value,
    _charge: Charge,
    model: Model,
    cut: DependencyCut,
    cache: Option<(Operation, NativeCache)>,
    running: Option<Running>,
}

impl Search {
    pub(super) fn capture(db: &Value, model: Model, cut: DependencyCut, cache: Option<(&Operation, NativeCache)>, budget: &Budget)
        -> Result<Self, StageError> {
        let settings = settings(db);
        let bytes = serde_json::to_vec(&settings).map_err(|_| invalid("trigger-similarity-settings"))?.len();
        let charge = budget.reserve_owned(bytes)?;
        Ok(Self { settings, _charge: charge, model, cut, cache: cache.map(|(operation, cache)| (operation.clone(), cache)), running: None })
    }

    fn advance(&mut self, mut step: Result<Step<RetrievalOutput>, StageError>, budget: &Budget) -> Result<Step<Vec<Text>>, StageError> {
        loop {
            let output = match step {
                Ok(Step::NeedsHost(request)) => return Ok(Step::NeedsHost(request)),
                Ok(Step::Done(output)) => output,
                Err(error) => { self.running = None; return Err(error); }
            };
            let running = self.running.as_mut().ok_or_else(|| invalid("trigger-similarity"))?;
            match output {
                RetrievalOutput::Prepared => {
                    let query = running.query.take().ok_or_else(|| invalid("trigger-similarity"))?;
                    step = running.retrieval.query(query, budget);
                }
                RetrievalOutput::Scored(scored) => {
                    self.running = None;
                    budget.work(scored.len())?;
                    // A vector without a text, which a surplus embedding gives, joins as `undefined` does.
                    return scored.into_iter().map(|row| match row.document {
                        Some(text) => Ok(text),
                        None => Text::from_str("", budget).map_err(StageError::from),
                    }).collect::<Result<Vec<_>, _>>().map(Step::Done);
                }
            }
        }
    }
}

impl SimilaritySearch for Search {
    fn search(&mut self, documents: Vec<Text>, query: Text, budget: &Budget) -> Result<Step<Vec<Text>>, StageError> {
        if self.running.is_some() { return Err(invalid("trigger-similarity")); }
        let cache = self.cache.as_ref().map(|(operation, cache)| (operation, cache.clone()));
        // TS's HypaProcesser has no abort signal, so a user Stop lets the search finish.
        let retrieval = super::memory::search_retrieval(&self.settings, self.model == Model::Local, self.cut.clone(),
            Dependency::TriggerSearch, cache, budget)?;
        let mut running = Running { retrieval: Box::new(retrieval), query: Some(query) };
        let step = running.retrieval.prepare(documents, budget);
        self.running = Some(running);
        self.advance(step, budget)
    }

    fn resume(&mut self, reply: HostReply, budget: &Budget) -> Result<Step<Vec<Text>>, StageError> {
        let running = self.running.as_mut().ok_or_else(|| invalid("resume"))?;
        let step = running.retrieval.resume(reply, budget);
        self.advance(step, budget)
    }
}
