//! Contextual HypaV3 embeddings keep a separate vector for every chunk position.
use super::*;
use std::ops::Range;

struct Group { chunks: Range<usize>, bound: usize }
pub(super) struct Grouping {
    documents: Vec<Text>, _input: Charge, keys: OwnedVec<CacheKey>, groups: OwnedVec<Group>,
    pending: OwnedVec<usize>, next: usize, end: usize, limit: usize, fresh_width: usize,
    vectors: EmbeddingBatch, writes: OwnedVec<CacheWrite>,
}

fn missing() -> StageError { StageError::Invalid("hypa-summary-chunk-vector".into()) }

fn valid(vector: &EmbeddingVector, width: usize, budget: &Budget) -> Result<bool, StageError> {
    if vector.is_empty() || (width != 0 && vector.len() != width) { return Ok(false); }
    for i in 0..vector.len() {
        budget.work(1)?;
        if !(vector.value(i).expect("vector index") as f32).is_finite() { return Ok(false); }
    }
    Ok(true)
}

pub(super) fn check_query(output: &[Option<EmbeddingVector>], entries: &[Entry], budget: &Budget) -> Result<(), StageError> {
    let width = entries.first().map_or(0, |entry| entry.vector.len());
    if let [Some(query)] = output {
        if valid(query, width, budget)? { return Ok(()); }
    }
    Err(StageError::Invalid("hypa-query-vector".into()))
}

impl Grouping {
    fn read_hits(&mut self, hits: CacheHits, budget: &Budget) -> Result<(), StageError> {
        for (index, group) in self.groups.as_slice().iter().enumerate() {
            let mut complete = true;
            for key in &self.keys.as_slice()[group.chunks.clone()] {
                let mut vector = None;
                if let Some(row) = hits.get(key, budget)? {
                    let mut bits = OwnedVec::new(budget)?;
                    bits.extend(row.bits.as_slice())?;
                    let cached = EmbeddingVector::F32(bits);
                    if row.dimensions > 0 && valid(&cached, row.dimensions, budget)? { vector = Some(cached); }
                }
                complete &= vector.is_some();
                self.vectors.push(vector)?;
            }
            if !complete { self.pending.push(index)?; }
        }
        Ok(())
    }

    fn retry_stale(&mut self, budget: &Budget) -> Result<(), StageError> {
        if self.fresh_width == 0 { return Ok(()); }
        // Cache hits have one consistent width. Each missing group was replaced in full.
        for (index, group) in self.groups.as_slice().iter().enumerate() {
            budget.work(1)?;
            let width = self.vectors.as_slice()[group.chunks.start].as_ref().ok_or_else(missing)?.len();
            if width != self.fresh_width { self.pending.push(index)?; }
        }
        Ok(())
    }

    fn batch(&mut self, budget: &Budget) -> Result<OwnedVec<OwnedVec<Text>>, StageError> {
        let mut batch = OwnedVec::new(budget)?;
        let mut chunks = 0usize;
        let mut bound = 0usize;
        for &index in &self.pending.as_slice()[self.next..] {
            budget.work(1)?;
            let group = &self.groups.as_slice()[index];
            chunks = chunks.saturating_add(group.chunks.len());
            bound = bound.saturating_add(group.bound);
            // A single oversized summary travels intact for the provider's exact token count.
            if self.end > self.next && (self.end - self.next == 1_000 || chunks > 16_000 || bound > self.limit) { break; }
            let mut texts = OwnedVec::new(budget)?;
            for text in &self.documents[group.chunks.clone()] { texts.push(text.copy(budget)?)?; }
            batch.push(texts)?;
            self.end += 1;
        }
        Ok(batch)
    }

    pub(super) fn accept(&mut self, mut output: EmbeddingBatch, budget: &Budget) -> Result<(), StageError> {
        let mut slots = output.as_mut_slice().iter_mut();
        for &index in &self.pending.as_slice()[self.next..self.end] {
            for at in self.groups.as_slice()[index].chunks.clone() {
                budget.work(1)?;
                let vector = slots.next().and_then(Option::take).ok_or_else(missing)?;
                if !valid(&vector, self.fresh_width, budget)? { return Err(missing()); }
                self.fresh_width = vector.len();
                self.writes.push(CacheWrite { key: Some(self.keys.as_slice()[at]), bits: vector.cache_bits(budget)? })?;
                self.vectors.as_mut_slice()[at] = Some(vector);
            }
        }
        if slots.next().is_some() { return Err(missing()); }
        self.next = self.end;
        Ok(())
    }
}

impl<C: ImmediateCache, E: EmbeddingService> HypaV1Retrieval<C, E> {
    pub(super) fn start_groups(&mut self, documents: Vec<Text>, lengths: &[usize], budget: &Budget) -> Result<Step<RetrievalOutput>, StageError> {
        let limit = self.target.voyage_limit().ok_or_else(invalid)?;
        let input = budget.reserve_owned(documents.capacity().checked_mul(size_of::<Text>()).ok_or_else(owned_limit)?)?;
        let mut keys = OwnedVec::new(budget)?;
        let mut groups = OwnedVec::new(budget)?;
        for &length in lengths {
            budget.work(1)?;
            let start = keys.as_slice().len();
            if length == 0 || length > documents.len() - start { return Err(invalid()); }
            let chunks = start..start + length;
            let mut bound = 0usize;
            for &(key, bytes) in key::group_keys(&documents[chunks.clone()], &self.target, budget)?.as_slice() {
                bound = bound.saturating_add(bytes).saturating_add(64);
                keys.push(key)?;
            }
            groups.push(Group { chunks, bound })?;
        }
        if keys.as_slice().len() != documents.len() { return Err(invalid()); }
        let hits = self.read_cache(keys.as_slice(), budget)?;
        let mut state = Grouping {
            documents, _input: input, keys, groups, pending: OwnedVec::new(budget)?, next: 0, end: 0,
            limit, fresh_width: 0, vectors: OwnedVec::new(budget)?, writes: OwnedVec::new(budget)?,
        };
        state.read_hits(hits, budget)?;
        self.drive_groups(state, budget)
    }

    pub(super) fn drive_groups(&mut self, mut state: Grouping, budget: &Budget) -> Result<Step<RetrievalOutput>, StageError> {
        loop {
            budget.check()?;
            if state.next == state.pending.as_slice().len() {
                state.retry_stale(budget)?;
                if state.next == state.pending.as_slice().len() { break; }
            }
            let batch = state.batch(budget)?;
            let step = self.embeddings.embed_document_groups(self.target.copy(budget)?, batch, budget)?;
            budget.check()?;
            match step {
                Step::NeedsHost(request) => { self.state = State::Grouping(state); return Ok(Step::NeedsHost(request)); }
                Step::Done(output) => state.accept(output, budget)?,
            }
        }
        if self.target.experimental.is_some() {
            if state.vectors.as_slice().iter().any(Option::is_none) { return Err(missing()); }
            self.write_cache(state.writes.as_slice(), budget)?;
            // HypaProcessorV2 inserts complete cached groups into its Map before the groups it embeds.
            let mut order = OwnedVec::new(budget)?;
            let mut embedded = OwnedVec::new(budget)?;
            for _ in state.groups.as_slice() { budget.work(1)?; embedded.push(false)?; }
            for &index in state.pending.as_slice() { budget.work(1)?; embedded.as_mut_slice()[index] = true; }
            let cached = embedded.as_slice().iter().enumerate().filter(|(_, embedded)| !**embedded).map(|(index, _)| index);
            for index in cached.chain(state.pending.as_slice().iter().copied()) {
                for position in state.groups.as_slice()[index].chunks.clone() { budget.work(1)?; order.push(position)?; }
            }
            self.state = State::Experimental(experimental::Prepared::documents(state.vectors, order));
            return Ok(Step::Done(RetrievalOutput::Prepared));
        }
        let mut entries = OwnedVec::new(budget)?;
        for (document, slot) in state.documents.into_iter().zip(state.vectors.as_mut_slice()) {
            budget.work(1)?;
            entries.push(Entry { document: Some(document), vector: slot.take().ok_or_else(missing)? })?;
        }
        self.write_cache(state.writes.as_slice(), budget)?;
        self.state = State::Ready(entries);
        Ok(Step::Done(RetrievalOutput::Prepared))
    }
}
