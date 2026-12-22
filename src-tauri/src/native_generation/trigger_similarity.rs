//! Declarative and Lua trigger similarity searches. Each search builds the HypaV1 retrieval
//! that `new HypaProcesser()` builds from the stored settings: local models through the page's embedding call, remote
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
use risunest_ir::{stage::{HostReply, HostRequest, StageError, Step}, Budget, Charge, OwnedVec, Text, Value as Ir};
use risunest_memory::hanurai::{Retrieval, RetrievalOutput};
use risunest_triggers::{input::TriggerInput, runner::SimilaritySearch};
use serde_json::{json, Value};
use std::borrow::Cow;

/// The embedding model `hypaModel || 'MiniLM'` names, where the route runs it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Model { Local, Remote }

fn decline() -> StageError { StageError::Unsupported(Cow::Borrowed("memory-local-embedding")) }
fn invalid(name: &'static str) -> StageError { StageError::Invalid(Cow::Borrowed(name)) }

/// A local search requires the embedding host offered by the page on ordinary sends.
pub(super) fn admit(snapshot: &PreparationSnapshot, db: &Value, trigger: &TriggerInput, budget: &Budget)
    -> Result<Option<Model>, StageError> {
    if !super::triggers::reaches_similarity(trigger, budget)? { return Ok(None); }
    model(snapshot, db).map(Some)
}

pub(super) fn model(snapshot: &PreparationSnapshot, db: &Value) -> Result<Model, StageError> {
    if super::memory::local_model(db).is_some() {
        return snapshot.host.as_ref().filter(|host| host.local_mini_lm).map(|_| Model::Local).ok_or_else(decline);
    }
    super::memory::remote_embedding(db).map(|_| Model::Remote).ok_or_else(decline)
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
    let Some(model) = admit(snapshot, db, trigger, budget)? else { return Ok(None); };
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
    let mut step = search.search(values, source, budget);
    loop {
        budget.check()?;
        step = match step {
            Ok(Step::Done(ranked)) => {
                let mut result = OwnedVec::new(budget)?;
                for text in ranked { result.push(Ir::Text(text))?; }
                return Ok(HostAnswer::Similarity(HostReply::Value(Ir::Array(result))));
            }
            Ok(Step::NeedsHost(HostRequest::Embed(request))) => {
                let reply = embedding_call(request, port, operation, None, EmbeddingCaller::Lua).await.map_err(|error| match error {
                    OwnerError::Stage(error) => error,
                    OwnerError::Http(error) => terminal_failure(error),
                    OwnerError::Join => invalid("lua-similarity-join"),
                })?;
                search.resume(reply, budget)
            }
            Ok(Step::NeedsHost(HostRequest::Http(request))) => {
                if executor.is_none() {
                    executor = Some(Executor::new(operation.clone(), http_limits(transport)).map_err(terminal_failure)?);
                }
                let http = executor.as_mut().ok_or_else(|| invalid("lua-similarity-http"))?;
                let envelope = http.execute(request, None).await.map_err(terminal_failure)?;
                http.resume(envelope, |reply| search.resume(reply, budget)).map_err(terminal_failure)?
            }
            Ok(Step::NeedsHost(_)) => return Err(invalid("lua-similarity-host")),
            Err(StageError::Host(message)) => {
                let message = Text::from_units(&message, budget)?;
                // Voyage rejects with an Error, as do local failures. Other HTTP failures reject with a string.
                let voyage = db["hypaModel"].as_str().is_some_and(super::memory::voyage_model);
                return Ok(if executor.is_some() && !voyage { HostAnswer::Similarity(HostReply::Failed { message }) }
                    else { HostAnswer::SimilarityError(message) });
            }
            Err(error) => return Err(error),
        };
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
        let custom = &db["hypaCustomSettings"];
        let settings = if db["hypaModel"].as_str().is_some_and(super::memory::voyage_model) {
            json!({ "hypaModel": db["hypaModel"], "voyageApiKey": db["voyageApiKey"] })
        } else {
            json!({ "hypaModel": db["hypaModel"], "supaMemoryKey": db["supaMemoryKey"],
                "hypaCustomSettings": { "url": custom["url"], "model": custom["model"], "key": custom["key"] } })
        };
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
