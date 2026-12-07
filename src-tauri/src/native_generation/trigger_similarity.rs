//! The `checkSimilarity` and `v2CheckSimilarity` searches of a native trigger. Each search builds the HypaV1 retrieval
//! that `new HypaProcesser()` builds from the stored settings: MiniLM through the page's embedding call, the four remote
//! models over native HTTP. A Lua `similarity` call can hold the same search.

use super::{
    inputs::{array, PreparationSnapshot},
    memory_http::Operation,
    rng::{Dependency, DependencyCut},
};
use crate::persistent_store::commands::hypa::native_cache::NativeCache;
use risunest_ir::{stage::{HostReply, StageError, Step}, Budget, Charge, Text};
use risunest_memory::hanurai::{Retrieval, RetrievalOutput};
use risunest_triggers::{input::TriggerInput, runner::SimilaritySearch};
use serde_json::{json, Value};
use std::borrow::Cow;

/// The embedding model `hypaModel || 'MiniLM'` names, where the route runs it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Model { MiniLm, Remote }

fn decline() -> StageError { StageError::Unsupported(Cow::Borrowed("memory-local-embedding")) }
fn invalid(name: &'static str) -> StageError { StageError::Invalid(Cow::Borrowed(name)) }

/// The model of a search the start trigger can reach, or its refusal: a model the route does not run, or MiniLM where the
/// page offers no local MiniLM (it does only for ordinary sends).
pub(super) fn admit(snapshot: &PreparationSnapshot, db: &Value, trigger: &TriggerInput, budget: &Budget)
    -> Result<Option<Model>, StageError> {
    if !super::triggers::reaches_similarity(trigger, budget)? { return Ok(None); }
    if db["hypaModel"].is_null() || db["hypaModel"] == "MiniLM" {
        return match snapshot.host.as_ref().is_some_and(|host| host.local_mini_lm) {
            true => Ok(Some(Model::MiniLm)),
            false => Err(decline()),
        };
    }
    super::memory::remote_embedding(db).map(|_| Some(Model::Remote)).ok_or_else(decline)
}

/// Whether the stored triggers hold a search at all, read without evaluating them: the owned run then opens the cache.
pub(super) fn may_search(snapshot: &PreparationSnapshot) -> bool {
    let searches = |triggers: &Value| array(triggers).iter().flat_map(|trigger| array(&trigger["effect"]))
        .any(|effect| effect["type"] == "checkSimilarity" || effect["type"] == "v2CheckSimilarity");
    searches(&snapshot.history.character["triggerscript"])
        || array(&snapshot.root["modules"]).iter().any(|module| searches(&module["trigger"]))
}

/// The search the start trigger stage holds, or `None` when the stored triggers reach none.
pub(super) fn stage(snapshot: &PreparationSnapshot, db: &Value, trigger: &TriggerInput, cut: DependencyCut,
    cache: Option<(&Operation, NativeCache)>, budget: &Budget) -> Result<Option<Box<dyn SimilaritySearch + Send>>, StageError> {
    let Some(model) = admit(snapshot, db, trigger, budget)? else { return Ok(None); };
    Ok(Some(Box::new(Search::capture(snapshot, db, model, cut, cache, budget)?)))
}

struct Running { retrieval: Box<dyn Retrieval + Send>, query: Option<Text> }

pub(super) struct Search {
    /// The settings `HypaProcesser` reads, in the shape the memory retrieval reads them.
    settings: Value,
    _charge: Charge,
    model: Model,
    cut: DependencyCut,
    dependency: Dependency,
    cache: Option<(Operation, NativeCache)>,
    running: Option<Running>,
}

impl Search {
    pub(super) fn capture(snapshot: &PreparationSnapshot, db: &Value, model: Model, cut: DependencyCut,
        cache: Option<(&Operation, NativeCache)>, budget: &Budget) -> Result<Self, StageError> {
        let custom = &db["hypaCustomSettings"];
        let settings = json!({ "hypaModel": db["hypaModel"], "supaMemoryKey": db["supaMemoryKey"],
            "hypaCustomSettings": { "url": custom["url"], "model": custom["model"], "key": custom["key"] } });
        let bytes = serde_json::to_vec(&settings).map_err(|_| invalid("trigger-similarity-settings"))?.len();
        let charge = budget.reserve_owned(bytes)?;
        // TS's HypaProcesser has no abort signal, so a user Stop lets the search finish, unless the page stops its
        // embedding call on Stop for a HypaV3 search of the same send.
        let stops = model == Model::MiniLm && snapshot.host.as_ref().is_some_and(|host| !host.finish_local_embedding_on_stop);
        let dependency = if stops { Dependency::StoppableTriggerSearch } else { Dependency::TriggerSearch };
        Ok(Self { settings, _charge: charge, model, cut, dependency,
            cache: cache.map(|(operation, cache)| (operation.clone(), cache)), running: None })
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
        let retrieval = super::memory::search_retrieval(&self.settings, self.model == Model::MiniLm, self.cut.clone(),
            self.dependency, cache, budget)?;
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
