//! HypaProcessorV2 retrieval. Documents have positional identities, including repeated text. A contextual model embeds
//! them in the groups of `grouped`. Queries share the document cache but are looked up by their exact, unnormalized
//! paragraph text.
use super::*;
use crate::hypa_v2::key::{Key, KeyIndex as TextIndex};

pub(super) struct Prepared {
    documents: EmbeddingBatch,
    pub(super) order: OwnedVec<usize>,
    queries: Option<(TextIndex, EmbeddingBatch)>,
}

impl Prepared {
    pub(super) fn documents(documents: EmbeddingBatch, order: OwnedVec<usize>) -> Self { Self { documents, order, queries: None } }

    pub(super) fn score(&self, text: &Text, budget: &Budget) -> Result<Step<RetrievalOutput>, StageError> {
        let (index, queries) = self.queries.as_ref().ok_or_else(invalid)?;
        let position = index.get(&Key::text(text, budget)?, budget)?.ok_or_else(invalid)?;
        let query = queries.as_slice()[position].as_ref().ok_or_else(invalid)?;
        let n = self.documents.as_slice().len();
        let _charge = budget.reserve_owned(n.checked_mul(size_of::<ScoredDocument>()).ok_or_else(owned_limit)?)?;
        let mut results = Vec::new();
        results.try_reserve_exact(n).map_err(|_| StageError::Limit("allocation".into()))?;
        for slot in self.documents.as_slice() {
            let document = slot.as_ref().ok_or_else(invalid)?;
            let (mut dot, mut a, mut b) = (0.0, 0.0, 0.0);
            for i in 0..query.len() {
                budget.work(1)?;
                let x = query.value(i).ok_or_else(invalid)?;
                let y = document.value(i).ok_or_else(invalid)?;
                dot += x * y;
                a += x * x;
                b += y * y;
            }
            results.push(ScoredDocument { document: None, score: dot / (a.sqrt() * b.sqrt()) });
        }
        Ok(Step::Done(RetrievalOutput::Scored(results)))
    }
}

pub(super) struct Round {
    texts: Vec<Text>, _input: Charge, keys: OwnedVec<CacheKey>,
    /// The most texts one task embeds, and what a contextual provider admits per request.
    batch: usize, bounds: Option<(usize, OwnedVec<usize>)>,
    cached: OwnedVec<usize>, pending: OwnedVec<usize>, next: usize, end: usize, window: usize,
    cached_width: usize, fresh_width: usize,
    vectors: EmbeddingBatch, writes: OwnedVec<CacheWrite>,
    /// Present in the query round, after the document round has written its cache.
    prepared: Option<Prepared>,
}

impl Round {
    pub(super) fn queued(&self) -> usize { (self.pending.as_slice().len() - self.window).div_ceil(self.batch) }

    fn missing(&self) -> StageError {
        StageError::Invalid(if self.prepared.is_some() { "hypa-query-vector" } else { "hypa-summary-chunk-vector" }.into())
    }

    fn document_width(&self) -> Option<usize> {
        self.prepared.as_ref()?.documents.as_slice().first()?.as_ref().map(EmbeddingVector::len)
    }

    fn load(&mut self, hits: CacheHits, budget: &Budget) -> Result<(), StageError> {
        let expected = self.document_width();
        for (position, key) in self.keys.as_slice().iter().enumerate() {
            let mut vector = None;
            if let Some(row) = hits.get(key, budget)? {
                let bits = row.bits.as_slice();
                budget.work(bits.len())?;
                if !bits.is_empty() && bits.len() == row.dimensions && expected.is_none_or(|width| width == bits.len())
                    && bits.iter().all(|&value| f32::from_bits(value).is_finite()) {
                    let mut copy = OwnedVec::new(budget)?;
                    copy.extend(bits)?;
                    vector = Some(EmbeddingVector::F32(copy));
                    self.cached_width = bits.len();
                    self.cached.push(position)?;
                }
            }
            if vector.is_none() { self.pending.push(position)?; }
            self.vectors.push(vector)?;
        }
        Ok(())
    }

    pub(super) fn accept(&mut self, mut output: EmbeddingBatch, budget: &Budget) -> Result<(), StageError> {
        if output.as_slice().len() != self.end - self.next { return Err(self.missing()); }
        for (&position, slot) in self.pending.as_slice()[self.next..self.end].iter().zip(output.as_mut_slice()) {
            let vector = slot.take().ok_or_else(|| self.missing())?;
            let width = vector.len();
            if width == 0 || (self.fresh_width != 0 && self.fresh_width != width)
                || self.document_width().is_some_and(|expected| expected != width) { return Err(self.missing()); }
            self.fresh_width = width;
            let bits = vector.cache_bits(budget)?;
            if !bits.as_slice().iter().all(|&value| f32::from_bits(value).is_finite()) { return Err(self.missing()); }
            self.writes.push(CacheWrite { key: Some(self.keys.as_slice()[position]), bits })?;
            self.vectors.as_mut_slice()[position] = Some(vector);
        }
        self.next = self.end;
        Ok(())
    }

    fn finish(mut self, budget: &Budget) -> Result<Prepared, StageError> {
        if let Some(mut prepared) = self.prepared {
            let mut index = TextIndex::new();
            for (i, query) in self.texts.iter().enumerate() { index.first(Key::text(query, budget)?, i, budget)?; }
            prepared.queries = Some((index, self.vectors));
            Ok(prepared)
        } else {
            // HypaProcessorV2 inserts cache hits into its Map before the newly embedded chunks.
            self.cached.extend(self.pending.as_slice())?;
            Ok(Prepared::documents(self.vectors, self.cached))
        }
    }
}

impl<C: ImmediateCache, E: EmbeddingService> HypaV1Retrieval<C, E> {
    pub(super) fn start_experimental(&mut self, texts: Vec<Text>, prepared: Option<Prepared>, budget: &Budget)
        -> Result<Step<RetrievalOutput>, StageError> {
        if prepared.as_ref().is_some_and(|data| data.queries.is_some()) { return Err(invalid()); }
        let input = budget.reserve_owned(texts.capacity().checked_mul(size_of::<Text>()).ok_or_else(owned_limit)?)?;
        let batch = self.target.experimental.ok_or_else(invalid)?;
        let mut bounds = match self.target.voyage_limit() { Some(limit) => Some((limit, OwnedVec::new(budget)?)), None => None };
        let mut keys = OwnedVec::new(budget)?;
        let mut unique = OwnedVec::new(budget)?;
        let mut seen = KeyIndex::new();
        for text in &texts {
            let key = match &mut bounds {
                Some((_, sizes)) => {
                    // A contextual query is a group of its own.
                    let group = key::group_keys(std::slice::from_ref(text), &self.target, budget)?;
                    sizes.push(group.as_slice()[0].1)?;
                    group.as_slice()[0].0
                }
                None => self.target.cache_key(text, budget)?,
            };
            keys.push(key)?;
            if seen.get(&key, budget)?.is_none() {
                seen.insert(key, 0, budget)?;
                unique.push(key)?;
            }
        }
        drop(seen);
        let hits = self.read_cache(unique.as_slice(), budget)?;
        let mut state = Round {
            texts, _input: input, keys, batch, bounds, prepared,
            cached: OwnedVec::new(budget)?, pending: OwnedVec::new(budget)?, next: 0, end: 0, window: 0,
            cached_width: 0, fresh_width: 0, vectors: OwnedVec::new(budget)?, writes: OwnedVec::new(budget)?,
        };
        state.load(hits, budget)?;
        self.drive_experimental(state, budget)
    }

    pub(super) fn drive_experimental(&mut self, mut state: Round, budget: &Budget) -> Result<Step<RetrievalOutput>, StageError> {
        loop {
            budget.check()?;
            if state.next == state.pending.as_slice().len() {
                self.write_cache(state.writes.as_slice(), budget)?;
                if state.cached_width == 0 || state.fresh_width == 0 || state.cached_width == state.fresh_width { break; }
                // A fresh width change invalidates the whole consistent set of hits. Reinsert those last.
                std::mem::swap(&mut state.pending, &mut state.cached);
                state.cached_width = 0;
                state.next = 0;
                state.window = 0;
                state.writes = OwnedVec::new(budget)?;
            }
            state.end = batch_end(state.pending.as_slice(), state.next, &mut state.window, state.batch, state.bounds.as_ref(), budget)?;
            let mut texts = OwnedVec::new(budget)?;
            for &i in &state.pending.as_slice()[state.next..state.end] { texts.push(state.texts[i].copy(budget)?)?; }
            let purpose = if state.prepared.is_some() { EmbeddingPurpose::Query } else { EmbeddingPurpose::Document };
            let request = EmbeddingRequest { target: self.target.copy(budget)?, purpose, input: EmbeddingInput::Batch(texts) };
            let step = self.embeddings.embed(request, budget)?;
            budget.check()?;
            match step {
                Step::NeedsHost(request) => { self.state = State::Embedding(state); return Ok(Step::NeedsHost(request)); }
                Step::Done(output) => state.accept(output, budget)?,
            }
        }
        self.state = State::Experimental(state.finish(budget)?);
        Ok(Step::Done(RetrievalOutput::Prepared))
    }
}
