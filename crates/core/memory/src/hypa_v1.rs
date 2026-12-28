//! Hypa-v1 preparation and retrieval over immediate cache IO and resumable native embedding services.
mod experimental;
mod grouped;
mod key;
use crate::hanurai::{Retrieval, RetrievalOutput, ScoredDocument};
use risunest_ir::stage::{HostReply, StageError, Step};
use risunest_ir::{Budget, Charge, OwnedVec, Text};
use std::collections::HashMap;
use std::mem::size_of;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CacheKey(pub [u8; 32]);
impl CacheKey {
    pub fn hex(&self) -> [u8; 64] {
        let mut out = [0; 64];
        for (index, byte) in self.0.iter().enumerate() {
            out[index * 2] = b"0123456789abcdef"[(byte >> 4) as usize];
            out[index * 2 + 1] = b"0123456789abcdef"[(byte & 15) as usize];
        }
        out
    }
}

pub struct EmbeddingTarget {
    model: Text,
    custom_endpoint: Text,
    custom_model: Text,
    identity_model: Text,
    identity_endpoint: Text,
    local: bool,
    summary_chunks: bool,
    /// The texts `HypaProcessorV2` puts into one request.
    experimental: Option<usize>,
}
impl EmbeddingTarget {
    pub fn capture(model: &Text, configured: Option<&Text>, endpoint: &Text, custom_model: &Text, budget: &Budget) -> Result<Self, StageError> {
        let model = if model.equals_ascii(b"auto") {
            match configured { Some(value) if value.len_units() > 0 => value.copy(budget)?, _ => Text::from_str("MiniLM", budget)? }
        } else { model.copy(budget)? };
        let custom_endpoint = endpoint.trim(budget)?;
        let custom_model = custom_model.trim(budget)?;
        let (identity_model, identity_endpoint) = if model.equals_ascii(b"custom") {
            let mut name = Text::from_str("custom", budget)?;
            if custom_model.len_units() > 0 { name.append(&Text::from_str(":", budget)?)?; name.append(&custom_model)?; }
            (name, custom_endpoint.copy(budget)?)
        } else { (model.copy(budget)?, Text::from_str("", budget)?) };
        Ok(Self { model, custom_endpoint, custom_model, identity_model, identity_endpoint, local: false, summary_chunks: false, experimental: None })
    }
    fn copy(&self, budget: &Budget) -> Result<Self, StageError> {
        Ok(Self { model: self.model.copy(budget)?, custom_endpoint: self.custom_endpoint.copy(budget)?,
            custom_model: self.custom_model.copy(budget)?, identity_model: self.identity_model.copy(budget)?,
            identity_endpoint: self.identity_endpoint.copy(budget)?, local: self.local, summary_chunks: self.summary_chunks, experimental: self.experimental })
    }
    fn voyage_limit(&self) -> Option<usize> {
        if self.model.equals_ascii(b"voyageContext3") { Some(120_000) }
        else if self.model.equals_ascii(b"voyageContext4") { Some(32_000) }
        else { None }
    }
    /// The page runs the model, so no server limits the size of a request.
    pub fn for_local_model(mut self) -> Self { self.local = true; self }
    pub fn for_summary_chunks(mut self) -> Self { self.summary_chunks = true; self }
    pub fn for_experimental_summary(mut self, batch: usize) -> Self { self.experimental = Some(batch.max(1)); self.for_summary_chunks() }
    fn text_producer(&self) -> &'static str { if self.experimental.is_some() { "hypa-v2" } else { "hypa-v1-text" } }
    pub fn producer(&self) -> &'static str {
        if self.is_contextual_summary() && self.experimental.is_none() { "hypa-v3-group" } else { self.text_producer() }
    }
    pub fn is_contextual_summary(&self) -> bool { self.summary_chunks && self.voyage_limit().is_some() }
    pub fn cache_key(&self, document: &Text, budget: &Budget) -> Result<CacheKey, StageError> { Ok(key::key(document, self, budget)?.0) }
    /// The end of each request that `embedDocuments` or `getEmbeds` makes for `texts`.
    pub fn request_ends(&self, texts: &[Text], purpose: EmbeddingPurpose, budget: &Budget) -> Result<OwnedVec<usize>, StageError> {
        let mut requests = Requests::new(self, REQUEST_ROWS, purpose == EmbeddingPurpose::Document && self.voyage_limit().is_none(), budget)?;
        let mut all = OwnedVec::new(budget)?;
        for (index, text) in texts.iter().enumerate() {
            let nfc_bytes = if requests.voyage.is_some() { key::key(text, self, budget)?.1 } else { 0 };
            requests.push(text, nfc_bytes, budget)?;
            all.push(index)?;
        }
        let mut ends = OwnedVec::new(budget)?;
        let (mut end, mut window) = (0, 0);
        while end < texts.len() {
            end = requests.end(all.as_slice(), end, &mut window, budget)?;
            ends.push(end)?;
        }
        Ok(ends)
    }
    pub fn model(&self) -> &Text { &self.model }
    pub fn custom_endpoint(&self) -> &Text { &self.custom_endpoint }
    pub fn custom_model(&self) -> &Text { &self.custom_model }
    pub fn identity(&self) -> (&Text, &Text) { (&self.identity_model, &self.identity_endpoint) }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmbeddingPurpose { Document, Query }
pub enum EmbeddingInput { Scalar(Text), Batch(OwnedVec<Text>) }
pub struct EmbeddingRequest { pub target: EmbeddingTarget, pub purpose: EmbeddingPurpose, pub input: EmbeddingInput }
/// f32 bits preserve cache serialization, including payload bits. Arithmetic widens to f64.
pub enum EmbeddingVector { F64(OwnedVec<f64>), F32(OwnedVec<u32>) }
impl EmbeddingVector {
    pub fn len(&self) -> usize { match self { Self::F64(values) => values.as_slice().len(), Self::F32(bits) => bits.as_slice().len() } }
    pub fn is_empty(&self) -> bool { self.len() == 0 }
    pub fn value(&self, index: usize) -> Option<f64> {
        match self { Self::F64(values) => values.as_slice().get(index).copied(),
            Self::F32(bits) => bits.as_slice().get(index).map(|bits| f32::from_bits(*bits) as f64) }
    }
    fn cache_bits(&self, budget: &Budget) -> Result<OwnedVec<u32>, StageError> {
        let mut out = OwnedVec::new(budget)?;
        for index in 0..self.len() {
            budget.work(1)?;
            out.push(match self { Self::F32(bits) => bits.as_slice()[index], Self::F64(values) => (values.as_slice()[index] as f32).to_bits() })?;
        }
        Ok(out)
    }
}
/// None is a missing/null vector slot, distinct from a present empty vector.
pub type EmbeddingBatch = OwnedVec<Option<EmbeddingVector>>;
pub trait EmbeddingService {
    fn embed(&mut self, request: EmbeddingRequest, budget: &Budget) -> Result<Step<EmbeddingBatch>, StageError>;
    fn embed_document_groups(&mut self, _target: EmbeddingTarget, _groups: OwnedVec<OwnedVec<Text>>, _budget: &Budget)
        -> Result<Step<EmbeddingBatch>, StageError> { Err(invalid()) }
    fn resume(&mut self, reply: HostReply, budget: &Budget) -> Result<Step<EmbeddingBatch>, StageError>;
}

pub struct CacheRow { pub key: CacheKey, pub dimensions: usize, pub bits: OwnedVec<u32> }
pub struct CacheWrite { pub key: Option<CacheKey>, pub bits: OwnedVec<u32> }
pub enum CacheError { Unavailable, Terminal(StageError) }
/// Each call completes one ordered, atomic batch. Ordinary write errors preserve earlier completed batches.
pub trait ImmediateCache {
    fn read_batch(&mut self, keys: &[CacheKey], budget: &Budget) -> Result<OwnedVec<Option<CacheRow>>, CacheError>;
    fn write_batch(&mut self, target: &EmbeddingTarget, entries: &[CacheWrite], budget: &Budget) -> Result<(), CacheError>;
}

struct KeyIndex { map: HashMap<CacheKey, usize>, charge: Option<Charge> }
impl KeyIndex {
    fn new() -> Self { Self { map: HashMap::new(), charge: None } }
    fn insert(&mut self, key: CacheKey, index: usize, budget: &Budget) -> Result<(), StageError> {
        budget.work(1)?;
        if self.map.len() == self.map.capacity() {
            let bytes = |capacity: usize| capacity.checked_add(1).and_then(|v| v.checked_mul(2))
                .and_then(|v| v.checked_mul(size_of::<(CacheKey, usize)>() + 1)).and_then(|v| v.checked_add(16)).ok_or_else(owned_limit);
            let capacity = self.map.capacity().checked_mul(2).and_then(|v| v.checked_add(1)).ok_or_else(owned_limit)?.max(3);
            let requested = bytes(capacity)?;
            let mut charge = budget.reserve_owned(requested)?;
            self.map.try_reserve(1).map_err(|_| StageError::Limit("allocation".into()))?;
            let actual = bytes(self.map.capacity())?;
            if actual > requested { charge = budget.reserve_owned(actual)?; }
            self.charge = Some(charge);
        }
        self.map.insert(key, index);
        Ok(())
    }
    fn get(&self, key: &CacheKey, budget: &Budget) -> Result<Option<usize>, StageError> {
        budget.work(1)?;
        Ok(self.map.get(key).copied())
    }
}
fn owned_limit() -> StageError { StageError::Limit("owned-bytes".into()) }
fn invalid() -> StageError { StageError::Invalid("hypa-v1-state".into()) }
struct Entry { document: Option<Text>, vector: EmbeddingVector }
struct ProducedVector { source: Option<usize>, vector: Option<EmbeddingVector> }
struct CacheHits { rows: OwnedVec<CacheRow>, index: KeyIndex }
impl CacheHits {
    fn new(budget: &Budget) -> Result<Self, StageError> { Ok(Self { rows: OwnedVec::new(budget)?, index: KeyIndex::new() }) }
    fn get(&self, key: &CacheKey, budget: &Budget) -> Result<Option<&CacheRow>, StageError> {
        Ok(self.index.get(key, budget)?.map(|index| &self.rows.as_slice()[index]))
    }
}
struct Preparation {
    documents: OwnedVec<Text>, keys: OwnedVec<CacheKey>, hits: CacheHits,
    pending: OwnedVec<usize>, vectors: OwnedVec<ProducedVector>, next: usize, stale_checked: bool,
    fresh_width: usize, requested: usize, short_reply: bool,
    window_end: usize, requests: Requests,
}
/// `embedDocuments` sends at most this many texts in one request.
const REQUEST_ROWS: usize = 50;
/// The tokens that one request may hold, bounded by the UTF-8 bytes of its texts.
const REQUEST_BYTES: usize = 110_000;
/// How the pending texts become windows of at most `rows` texts, and how a contextual provider splits a window.
struct Requests {
    rows: usize,
    /// The UTF-8 size of each text, for a service that limits the tokens of a request.
    bytes: Option<OwnedVec<usize>>,
    /// What a contextual provider admits per request and the size it counts for each text.
    voyage: Option<(usize, OwnedVec<usize>)>,
}
impl Requests {
    fn new(target: &EmbeddingTarget, rows: usize, limited: bool, budget: &Budget) -> Result<Self, StageError> {
        Ok(Self {
            rows,
            bytes: (limited && !target.local).then(|| OwnedVec::new(budget)).transpose()?,
            voyage: target.voyage_limit().map(|limit| Ok::<_, StageError>((limit, OwnedVec::new(budget)?))).transpose()?,
        })
    }
    fn push(&mut self, text: &Text, nfc_bytes: usize, budget: &Budget) -> Result<(), StageError> {
        if let Some(bytes) = &mut self.bytes { bytes.push(text.utf8_accounting_len(budget)?)?; }
        if let Some((_, sizes)) = &mut self.voyage { sizes.push(nfc_bytes)?; }
        Ok(())
    }
    fn window_end(&self, pending: &[usize], start: usize) -> usize {
        let full = start.saturating_add(self.rows).min(pending.len());
        let Some(bytes) = &self.bytes else { return full; };
        let mut size = 0usize;
        // A text over the limit travels alone.
        pending[start..full].iter().enumerate().find_map(|(offset, &index)| {
            size = size.saturating_add(bytes.as_slice()[index]);
            (offset > 0 && size > REQUEST_BYTES).then_some(start + offset)
        }).unwrap_or(full)
    }
    /// The end of the request that starts at `next`, inside a window that ends at `window`.
    fn end(&self, pending: &[usize], next: usize, window: &mut usize, budget: &Budget) -> Result<usize, StageError> {
        if next == *window {
            *window = self.window_end(pending, next);
            budget.work(*window - next)?;
        }
        let Some((limit, sizes)) = &self.voyage else { return Ok(*window); };
        let mut end = next;
        let mut bound = 0usize;
        for &index in &pending[next..*window] {
            budget.work(1)?;
            bound = bound.saturating_add(sizes.as_slice()[index]).saturating_add(64);
            // Keep a single oversized text intact for the provider's own tokenizer.
            if end > next && bound > *limit { break; }
            end += 1;
        }
        Ok(end)
    }
}
enum State {
    New, Preparing(Preparation), Grouping(grouped::Grouping), Ready(OwnedVec<Entry>), Querying(OwnedVec<Entry>),
    Embedding(experimental::Round), Experimental(experimental::Prepared), Failed,
}
pub struct HypaV1Retrieval<C, E> {
    target: EmbeddingTarget, cache: C, embeddings: E, cache_batch: usize, state: State,
}
impl<C: ImmediateCache, E: EmbeddingService> HypaV1Retrieval<C, E> {
    pub fn new(target: EmbeddingTarget, cache: C, embeddings: E, cache_batch_limit: usize) -> Result<Self, StageError> {
        if cache_batch_limit == 0 { return Err(StageError::Invalid("hypa-cache-batch-limit".into())); }
        Ok(Self { target, cache, embeddings, cache_batch: cache_batch_limit.min(1024), state: State::New })
    }

    /// HypaV3 ranks the chunks itself, by position for contextual models and by text otherwise.
    pub fn for_summary_chunks(mut self) -> Self { self.target = self.target.for_summary_chunks(); self }
    fn read_cache(&mut self, keys: &[CacheKey], budget: &Budget) -> Result<CacheHits, StageError> {
        let mut hits = CacheHits::new(budget)?;
        for keys in keys.chunks(self.cache_batch) {
            budget.check()?;
            match self.cache.read_batch(keys, budget) {
                Ok(mut rows) => for row in rows.as_mut_slice() {
                    budget.work(1)?;
                    if let Some(row) = row.take() {
                        if let Some(index) = hits.index.get(&row.key, budget)? { hits.rows.as_mut_slice()[index] = row; }
                        else {
                            hits.index.insert(row.key, hits.rows.as_slice().len(), budget)?;
                            hits.rows.push(row)?;
                        }
                    }
                },
                Err(CacheError::Unavailable) => return CacheHits::new(budget),
                Err(CacheError::Terminal(error)) => return Err(error),
            }
            budget.check()?;
        }
        let mut dimensions = 0;
        for row in hits.rows.as_slice() {
            budget.work(1)?;
            if dimensions == 0 { dimensions = row.dimensions; }
            else if row.dimensions != dimensions { return CacheHits::new(budget); }
        }
        Ok(hits)
    }
    fn write_cache(&mut self, writes: &[CacheWrite], budget: &Budget) -> Result<(), StageError> {
        for batch in writes.chunks(self.cache_batch) {
            budget.check()?;
            match self.cache.write_batch(&self.target, batch, budget) {
                Ok(()) => {}, Err(CacheError::Unavailable) => break, Err(CacheError::Terminal(error)) => return Err(error),
            }
            budget.check()?;
        }
        Ok(())
    }
    fn initial(&mut self, documents: Vec<Text>, budget: &Budget) -> Result<Preparation, StageError> {
        let _input = budget.reserve_owned(documents.capacity().checked_mul(size_of::<Text>()).ok_or_else(owned_limit)?)?;
        // A contextual provider limits its requests itself.
        let mut requests = Requests::new(&self.target, REQUEST_ROWS, self.target.voyage_limit().is_none(), budget)?;
        let mut keys = OwnedVec::new(budget)?;
        let mut texts = OwnedVec::new(budget)?;
        for document in documents {
            let (key, nfc_bytes) = key::key(&document, &self.target, budget)?;
            keys.push(key)?;
            requests.push(&document, nfc_bytes, budget)?;
            texts.push(document)?;
        }
        let hits = self.read_cache(keys.as_slice(), budget)?;
        let mut state = Preparation { documents: texts, keys, hits, pending: OwnedVec::new(budget)?,
            vectors: OwnedVec::new(budget)?, next: 0, stale_checked: false, fresh_width: 0, requested: 0, short_reply: false,
            window_end: 0, requests };
        for (index, key) in state.keys.as_slice().iter().enumerate() {
            if state.hits.get(key, budget)?.is_none() { state.pending.push(index)?; }
        }
        Ok(state)
    }
    fn append(&self, state: &mut Preparation, mut output: EmbeddingBatch, budget: &Budget) -> Result<(), StageError> {
        let slots = output.as_mut_slice();
        let count = if self.target.summary_chunks {
            // HypaV3 cannot rank until there is a vector for each distinct chunk.
            state.short_reply = slots.len() < state.requested;
            slots.len().min(state.requested)
        } else { slots.len() };
        // Any surplus row stays anonymous. It cannot acquire a key from a later request.
        let start = state.next - state.requested;
        for (offset, slot) in slots[..count].iter_mut().enumerate() {
            budget.work(1)?;
            let source = (offset < state.requested).then(|| state.pending.as_slice()[start + offset]);
            state.vectors.push(ProducedVector { source, vector: slot.take() })?;
        }
        Ok(())
    }
    fn require_summary_vectors(state: &Preparation, writes: &[CacheWrite], budget: &Budget) -> Result<(), StageError> {
        // Pending chunks have no usable cache hit. A returned vector also covers subsequent identical chunks.
        let mut fresh = KeyIndex::new();
        for key in writes.iter().filter_map(|write| write.key) { fresh.insert(key, 0, budget)?; }
        for &index in &state.pending.as_slice()[writes.len()..] {
            if fresh.get(&state.keys.as_slice()[index], budget)?.is_none() {
                return Err(StageError::Invalid("hypa-summary-chunk-vector".into()));
            }
        }
        Ok(())
    }
    fn drive(&mut self, mut state: Preparation, budget: &Budget) -> Result<Step<RetrievalOutput>, StageError> {
        loop {
            budget.check()?;
            if state.next < state.pending.as_slice().len() && !state.short_reply {
                let end = state.requests.end(state.pending.as_slice(), state.next, &mut state.window_end, budget)?;
                let mut texts = OwnedVec::new(budget)?;
                for &index in &state.pending.as_slice()[state.next..end] { texts.push(state.documents.as_slice()[index].copy(budget)?)?; }
                state.requested = end - state.next;
                state.next = end;
                let request = EmbeddingRequest { target: self.target.copy(budget)?, purpose: EmbeddingPurpose::Document, input: EmbeddingInput::Batch(texts) };
                let step = self.embeddings.embed(request, budget)?;
                budget.check()?;
                match step {
                    Step::NeedsHost(request) => { self.state = State::Preparing(state); return Ok(Step::NeedsHost(request)); }
                    Step::Done(output) => { budget.check()?; self.append(&mut state, output, budget)?; continue; }
                }
            }
            if !state.stale_checked {
                state.stale_checked = true;
                state.fresh_width = state.vectors.as_slice().first().and_then(|row| row.vector.as_ref()).map_or(0, EmbeddingVector::len);
                if state.fresh_width > 0 {
                    for (index, key) in state.keys.as_slice().iter().enumerate() {
                        if let Some(row) = state.hits.get(key, budget)? {
                            if row.dimensions != state.fresh_width { state.pending.push(index)?; }
                        }
                    }
                    if !state.short_reply && state.next < state.pending.as_slice().len() { continue; }
                }
            }
            return self.finish(state, budget);
        }
    }
    fn finish(&mut self, mut state: Preparation, budget: &Budget) -> Result<Step<RetrievalOutput>, StageError> {
        let mut entries = OwnedVec::new(budget)?;
        let mut writes = OwnedVec::new(budget)?;
        // Construct every cache entry before any write; a late absent vector must leave zero writes.
        for row in state.vectors.as_mut_slice() {
            budget.work(1)?;
            let vector = row.vector.take().ok_or_else(|| StageError::Invalid("hypa-embedding-vector".into()))?;
            let key = row.source.map(|source| state.keys.as_slice()[source]);
            let document = row.source.map(|source| state.documents.as_slice()[source].copy(budget)).transpose()?;
            writes.push(CacheWrite { key, bits: vector.cache_bits(budget)? })?;
            entries.push(Entry { document, vector })?;
        }
        self.write_cache(writes.as_slice(), budget)?;
        if self.target.summary_chunks && writes.as_slice().len() < state.pending.as_slice().len() {
            Self::require_summary_vectors(&state, writes.as_slice(), budget)?;
        }
        for (index, key) in state.keys.as_slice().iter().enumerate() {
            if let Some(row) = state.hits.get(key, budget)? {
                if state.fresh_width > 0 && row.dimensions != state.fresh_width { continue; }
                let mut bits = OwnedVec::new(budget)?;
                bits.extend(row.bits.as_slice())?;
                entries.push(Entry { document: Some(state.documents.as_slice()[index].copy(budget)?), vector: EmbeddingVector::F32(bits) })?;
            }
        }
        self.state = State::Ready(entries);
        Ok(Step::Done(RetrievalOutput::Prepared))
    }
    fn scored(&mut self, entries: OwnedVec<Entry>, output: EmbeddingBatch, budget: &Budget) -> Result<Step<RetrievalOutput>, StageError> {
        budget.check()?;
        let query = output.as_slice().first().and_then(Option::as_ref);
        if self.target.is_contextual_summary() {
            grouped::check_query(output.as_slice(), entries.as_slice(), budget)?;
        }
        let mut scores = OwnedVec::new(budget)?;
        let mut order = OwnedVec::new(budget)?;
        for (index, entry) in entries.as_slice().iter().enumerate() {
            let query = query.ok_or_else(|| StageError::Invalid("hypa-query-vector".into()))?;
            let mut score = 0.0;
            for at in 0..query.len() {
                budget.work(1)?;
                let product = query.value(at).expect("query index") * entry.vector.value(at).unwrap_or(f64::NAN);
                score += product;
            }
            scores.push(score)?;
            order.push(index)?;
        }
        if !self.target.summary_chunks { rank(order.as_mut_slice(), &|index| scores.as_slice()[index], budget)?; }
        let _result_charge = budget.reserve_owned(order.as_slice().len().checked_mul(size_of::<ScoredDocument>()).ok_or_else(owned_limit)?)?;
        let mut result = Vec::new();
        result.try_reserve_exact(order.as_slice().len()).map_err(|_| StageError::Limit("allocation".into()))?;
        for &index in order.as_slice() {
            budget.work(1)?;
            let document = entries.as_slice()[index].document.as_ref().map(|text| text.copy(budget)).transpose()?;
            result.push(ScoredDocument { document, score: scores.as_slice()[index] });
        }
        self.state = State::Ready(entries);
        Ok(Step::Done(RetrievalOutput::Scored(result)))
    }
}

impl<C: ImmediateCache, E: EmbeddingService> Retrieval for HypaV1Retrieval<C, E> {
    fn is_contextual_summary(&self) -> bool { self.target.is_contextual_summary() }
    fn queued_embeddings(&self) -> Option<usize> {
        let State::Embedding(round) = &self.state else { return None };
        Some(round.queued())
    }
    fn document_order(&self) -> Option<&[usize]> {
        let State::Experimental(prepared) = &self.state else { return None };
        Some(prepared.order.as_slice())
    }
    fn prepare_queries(&mut self, queries: Vec<Text>, budget: &Budget) -> Result<Step<RetrievalOutput>, StageError> {
        let State::Experimental(prepared) = std::mem::replace(&mut self.state, State::Failed) else { return Err(invalid()); };
        self.start_experimental(queries, Some(prepared), budget)
    }
    fn prepare_groups(&mut self, documents: Vec<Text>, group_lengths: &[usize], budget: &Budget) -> Result<Step<RetrievalOutput>, StageError> {
        if !matches!(std::mem::replace(&mut self.state, State::Failed), State::New)
            || !self.is_contextual_summary() { return Err(invalid()); }
        self.start_groups(documents, group_lengths, budget)
    }
    fn prepare(&mut self, documents: Vec<Text>, budget: &Budget) -> Result<Step<RetrievalOutput>, StageError> {
        if !matches!(std::mem::replace(&mut self.state, State::Failed), State::New) || self.is_contextual_summary() { return Err(invalid()); }
        if self.target.experimental.is_some() { return self.start_experimental(documents, None, budget); }
        let state = self.initial(documents, budget)?;
        self.drive(state, budget)
    }
    fn query(&mut self, query: Text, budget: &Budget) -> Result<Step<RetrievalOutput>, StageError> {
        if let State::Experimental(prepared) = &self.state { return prepared.score(&query, budget); }
        let State::Ready(entries) = std::mem::replace(&mut self.state, State::Failed) else { return Err(invalid()); };
        budget.check()?;
        let request = EmbeddingRequest { target: self.target.copy(budget)?, purpose: EmbeddingPurpose::Query, input: EmbeddingInput::Scalar(query) };
        let step = self.embeddings.embed(request, budget)?;
        budget.check()?;
        match step {
            Step::NeedsHost(request) => { self.state = State::Querying(entries); Ok(Step::NeedsHost(request)) }
            Step::Done(output) => self.scored(entries, output, budget),
        }
    }
    fn resume(&mut self, reply: HostReply, budget: &Budget) -> Result<Step<RetrievalOutput>, StageError> {
        let state = std::mem::replace(&mut self.state, State::Failed);
        if !matches!(state, State::Preparing(_) | State::Grouping(_) | State::Querying(_) | State::Embedding(_)) { return Err(invalid()); }
        budget.check()?;
        let step = self.embeddings.resume(reply, budget)?;
        budget.check()?;
        match step {
            Step::NeedsHost(request) => { self.state = state; Ok(Step::NeedsHost(request)) }
            Step::Done(output) => match state {
                State::Preparing(mut state) => { budget.check()?; self.append(&mut state, output, budget)?; self.drive(state, budget) }
                State::Grouping(mut state) => { state.accept(output, budget)?; self.drive_groups(state, budget) }
                State::Embedding(mut state) => { state.accept(output, budget)?; self.drive_experimental(state, budget) }
                State::Querying(entries) => self.scored(entries, output, budget),
                _ => unreachable!(),
            },
        }
    }
}

fn rank(order: &mut [usize], key: &dyn Fn(usize) -> f64, budget: &Budget) -> Result<(), StageError> {
    let length = order.len();
    if length < 2 { budget.check()?; return Ok(()); }
    let levels = length.ilog2() as usize + 1;
    // Cover merge copies and the retained run stack as well as transient old/new allocations.
    budget.work(length.checked_mul(levels).and_then(|v| v.checked_mul(64)).ok_or_else(|| StageError::Limit("work".into()))?)?;
    let _scratch = budget.reserve_owned(length.checked_add(256).and_then(|v| v.checked_mul(size_of::<usize>() * 4)).ok_or_else(owned_limit)?)?;
    let failure = std::cell::RefCell::new(None);
    risunest_ir::ordering::sort_descending(order, &|index| {
        if failure.borrow().is_none() {
            if let Err(error) = budget.work(1) { *failure.borrow_mut() = Some(error); }
        }
        // Finish the bounded internal sort without further comparisons after cancellation/exhaustion.
        if failure.borrow().is_some() { f64::NAN } else { key(index) }
    }, budget)?;
    if let Some(error) = failure.into_inner() { return Err(error.into()); }
    budget.check()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use risunest_ir::Limits;
    use std::cell::Cell;
    use std::sync::{Arc, atomic::{AtomicBool, Ordering}};

    fn budget(work: usize, cancel: Arc<AtomicBool>) -> Budget {
        Budget::new(Limits { max_owned_bytes: 1 << 20, max_json_bytes: 1 << 20, max_text_units: 1 << 20,
            max_values: 10000, max_depth: 128, max_work: work }, cancel).unwrap()
    }
    fn merge_scores(length: usize) -> Vec<f64> {
        (0..length).map(|index| if index < length / 2 { (length / 2 - index) as f64 }
            else { (length + length / 2 - index) as f64 }).collect()
    }
    fn healthy_reads(scores: &[f64]) -> usize {
        let b = budget(10_000_000, Arc::new(AtomicBool::new(false)));
        let reads = Cell::new(0);
        let mut order: Vec<_> = (0..scores.len()).collect();
        rank(&mut order, &|index| { reads.set(reads.get() + 1); scores[index] }, &b).unwrap();
        assert!(order.windows(2).all(|pair| scores[pair[0]] >= scores[pair[1]]));
        assert_eq!(b.owned_bytes(), Budget::context_bytes());
        reads.get()
    }

    #[derive(Default)]
    struct ChunkCache {
        stale: Option<CacheKey>,
        written: Vec<(CacheKey, u32)>,
    }
    impl ImmediateCache for ChunkCache {
        fn read_batch(&mut self, keys: &[CacheKey], budget: &Budget) -> Result<OwnedVec<Option<CacheRow>>, CacheError> {
            let result = (|| {
                let mut rows = OwnedVec::new(budget)?;
                if let Some(key) = self.stale.filter(|key| keys.contains(key)) {
                    let mut bits = OwnedVec::new(budget)?;
                    bits.extend(&[0, 0])?;
                    rows.push(Some(CacheRow { key, dimensions: 2, bits }))?;
                }
                Ok::<_, risunest_ir::Error>(rows)
            })();
            result.map_err(|error| CacheError::Terminal(error.into()))
        }
        fn write_batch(&mut self, _: &EmbeddingTarget, entries: &[CacheWrite], _: &Budget) -> Result<(), CacheError> {
            if entries.iter().any(|entry| entry.key.is_none()) { return Err(CacheError::Unavailable); }
            self.written.extend(entries.iter().map(|entry| (entry.key.unwrap(), entry.bits.as_slice()[0])));
            Ok(())
        }
    }
    struct DistinctVectors(std::collections::VecDeque<&'static [f64]>);
    impl EmbeddingService for DistinctVectors {
        fn embed(&mut self, request: EmbeddingRequest, budget: &Budget) -> Result<Step<EmbeddingBatch>, StageError> {
            let mut batch = OwnedVec::new(budget)?;
            for score in match request.purpose { EmbeddingPurpose::Document => self.0.pop_front().unwrap(), EmbeddingPurpose::Query => &[1.0] } {
                let mut vector = OwnedVec::new(budget)?;
                vector.push(*score)?;
                batch.push(Some(EmbeddingVector::F64(vector)))?;
            }
            Ok(Step::Done(batch))
        }
        fn resume(&mut self, _: HostReply, _: &Budget) -> Result<Step<EmbeddingBatch>, StageError> { unreachable!() }
    }

    #[test]
    fn legacy_hypa_ranks_signed_scores_and_retains_document_order_for_ties() {
        let b = budget(1_000_000, Arc::new(AtomicBool::new(false)));
        let text = |value: &str| Text::from_str(value, &b).unwrap();
        let target = EmbeddingTarget::capture(&text("ada"), None, &text(""), &text(""), &b).unwrap();
        let replies = DistinctVectors([&[0.0, 1.0, -1.0, 0.0][..]].into());
        let mut retrieval = HypaV1Retrieval::new(target, ChunkCache::default(), replies, 64).unwrap();
        let documents = ["Copper lighthouse", "Basalt observatory", "Glass greenhouse", "Wooden clocktower"];
        assert!(matches!(retrieval.prepare(documents.into_iter().map(text).collect(), &b).unwrap(), Step::Done(RetrievalOutput::Prepared)));
        let Step::Done(RetrievalOutput::Scored(scores)) = retrieval.query(text("query"), &b).unwrap()
            else { panic!("expected scored documents"); };
        let top: Vec<_> = scores.iter().take(3).map(|score| score.document.as_ref().unwrap().as_unicode().unwrap()).collect();
        assert_eq!(top, ["Basalt observatory", "Copper lighthouse", "Wooden clocktower"]);
    }

    #[test]
    fn document_batches_respect_what_each_model_admits() {
        struct Documents<'a> { remaining: &'a [&'a str], batches: Vec<usize> }
        impl EmbeddingService for Documents<'_> {
            fn embed(&mut self, request: EmbeddingRequest, budget: &Budget) -> Result<Step<EmbeddingBatch>, StageError> {
                let EmbeddingInput::Batch(texts) = request.input else { panic!("expected documents"); };
                let count = texts.as_slice().len();
                assert!(count > 0);
                self.batches.push(count);
                let mut batch = OwnedVec::new(budget)?;
                for (text, expected) in texts.as_slice().iter().zip(&self.remaining[..count]) {
                    assert!(text.as_unicode() == Some(*expected), "preserve original text and order");
                    let mut vector = OwnedVec::new(budget)?;
                    vector.push(1.0)?;
                    batch.push(Some(EmbeddingVector::F64(vector)))?;
                }
                self.remaining = &self.remaining[count..];
                Ok(Step::Done(batch))
            }
            fn resume(&mut self, _: HostReply, _: &Budget) -> Result<Step<EmbeddingBatch>, StageError> { unreachable!() }
        }

        let document = "e\u{301}".repeat(1968); // 4,000 bytes including framing after NFC.
        let shorter = "e\u{301}".repeat(1936);
        let oversized = "🦀".repeat(8100);
        let mut input = vec![document.as_str(); 51];
        // Together the first two cost 4,001, putting the ninth and 31st one byte over.
        input[0] = "x";
        input[1] = &shorter;
        input.extend([oversized.as_str(), document.as_str()]);
        for (model, expected) in [
            ("voyageContext3", &[30, 20, 3][..]),
            ("voyageContext4", &[8, 8, 8, 8, 8, 8, 2, 1, 1, 1][..]),
            ("ada", &[19, 18, 14, 2][..]),
            ("MiniLM", &[50, 3][..]),
        ] {
            let b = budget(10_000_000, Arc::new(AtomicBool::new(false)));
            let text = |value: &str| Text::from_str(value, &b).unwrap();
            let target = EmbeddingTarget::capture(&text("auto"), Some(&text(model)), &text(""), &text(""), &b).unwrap();
            let target = if model == "MiniLM" { target.for_local_model() } else { target };
            let service = Documents { remaining: &input, batches: Vec::new() };
            let mut retrieval = HypaV1Retrieval::new(target, ChunkCache::default(), service, 64).unwrap();
            let documents = input.iter().copied().map(text).collect();
            assert!(matches!(retrieval.prepare(documents, &b).unwrap(), Step::Done(RetrievalOutput::Prepared)));
            assert_eq!(retrieval.embeddings.batches, expected, "document batches for {model}");
            assert_eq!(retrieval.cache.written.len(), input.len());
        }
    }

    #[test]
    fn partial_and_surplus_document_batches_preserve_source_keys() {
        let b = budget(1_000_000, Arc::new(AtomicBool::new(false)));
        let text = |value: &str| Text::from_str(value, &b).unwrap();
        for (first, written, anonymous) in [(&[1.0; 49][..], 49, 0), (&[1.0; 51][..], 50, 1)] {
            let target = EmbeddingTarget::capture(&text("ada"), None, &text(""), &text(""), &b).unwrap();
            let documents: Vec<_> = (0..51).map(|index| text(&format!("document {index}"))).collect();
            let keys: Vec<_> = documents.iter().map(|doc| target.cache_key(doc, &b).unwrap()).collect();
            let replies = DistinctVectors([first, &[9.0][..]].into());
            let mut retrieval = HypaV1Retrieval::new(target, ChunkCache::default(), replies, 64).unwrap();
            assert!(matches!(retrieval.prepare(documents, &b).unwrap(), Step::Done(RetrievalOutput::Prepared)));
            let expected: Vec<_> = keys[..written].iter().map(|&key| (key, 1.0f32.to_bits()))
                .chain(std::iter::once((keys[50], 9.0f32.to_bits()))).collect();
            if anonymous == 0 {
                assert_eq!(retrieval.cache.written, expected, "only the producing request can assign a cache key");
            } else {
                assert!(retrieval.cache.written.is_empty(), "a surplus vector cannot give its batch a cache key");
            }
            let Step::Done(RetrievalOutput::Scored(scores)) = retrieval.query(text("query"), &b).unwrap()
                else { panic!("expected scored documents"); };
            assert_eq!(scores[0].document.as_ref().unwrap().as_unicode(), Some("document 50"));
            assert_eq!(scores.iter().filter(|row| row.document.is_none()).count(), anonymous);
        }
    }

    #[test]
    fn summary_chunks_keep_the_first_produced_vector_visible_for_duplicate_text() {
        let b = budget(1_000_000, Arc::new(AtomicBool::new(false)));
        let text = |value: &str| Text::from_str(value, &b).unwrap();
        let target = EmbeddingTarget::capture(&text("ada"), None, &text(""), &text(""), &b).unwrap();
        let replies = DistinctVectors([&[1.0, 9.0][..]].into());
        let mut retrieval = HypaV1Retrieval::new(target, ChunkCache::default(), replies, 64).unwrap().for_summary_chunks();
        assert!(matches!(retrieval.prepare(vec![text("same"), text("same")], &b).unwrap(), Step::Done(RetrievalOutput::Prepared)));
        let Step::Done(RetrievalOutput::Scored(scores)) = retrieval.query(text("query"), &b).unwrap() else { panic!("expected scores"); };
        let first = scores.iter().find(|row| row.document.as_ref().unwrap().as_unicode() == Some("same")).unwrap();
        assert_eq!(first.score, 1.0);
    }

    #[test]
    fn short_summary_vectors_check_distinct_chunks_after_writing_completed_vectors() {
        let b = budget(1_000_000, Arc::new(AtomicBool::new(false)));
        let text = |value: &str| Text::from_str(value, &b).unwrap();
        for second in ["same", "missing"] {
            let target = EmbeddingTarget::capture(&text("ada"), None, &text(""), &text(""), &b).unwrap();
            let written = target.cache_key(&text("same"), &b).unwrap();
            let replies = DistinctVectors([&[1.0][..]].into());
            let mut retrieval = HypaV1Retrieval::new(target, ChunkCache::default(), replies, 64).unwrap().for_summary_chunks();
            let output = retrieval.prepare(vec![text("same"), text(second)], &b);
            if second == "same" {
                assert!(matches!(output, Ok(Step::Done(RetrievalOutput::Prepared))));
            } else {
                assert!(matches!(output, Err(StageError::Invalid(kind)) if kind == "hypa-summary-chunk-vector"));
            }
            assert_eq!(retrieval.cache.written, [(written, 1.0f32.to_bits())]);
        }
    }

    #[test]
    fn summary_vector_slots_belong_to_their_own_request_batch() {
        let b = budget(1_000_000, Arc::new(AtomicBool::new(false)));
        let text = |value: &str| Text::from_str(value, &b).unwrap();
        for (stale, batches, prepared, expected, remaining) in [
            (false, [&[1.0; 49][..], &[9.0][..]], false, 0..49, 1),
            (false, [&[1.0; 51][..], &[9.0][..]], true, 0..51, 0),
            (true, [&[1.0; 50][..], &[][..]], false, 1..51, 0),
        ] {
            let target = EmbeddingTarget::capture(&text("ada"), None, &text(""), &text(""), &b).unwrap();
            let documents: Vec<_> = (0..51).map(|index| text(&format!("summary {index}"))).collect();
            let keys: Vec<_> = documents.iter().map(|doc| target.cache_key(doc, &b).unwrap()).collect();
            let cache = ChunkCache { stale: stale.then_some(keys[0]), ..Default::default() };
            let mut retrieval = HypaV1Retrieval::new(target, cache, DistinctVectors(batches.into()), 64).unwrap().for_summary_chunks();
            let output = retrieval.prepare(documents, &b);
            let expected: Vec<_> = expected.map(|index| {
                let score = if prepared && index == 50 { 9.0f32 } else { 1.0 };
                (keys[index], score.to_bits())
            }).collect();
            assert_eq!(retrieval.cache.written, expected, "cache writes must stay paired with their request's document");
            assert_eq!(retrieval.embeddings.0.len(), remaining);
            if prepared {
                assert!(matches!(output, Ok(Step::Done(RetrievalOutput::Prepared))));
            } else {
                assert!(matches!(output, Err(StageError::Invalid(kind)) if kind == "hypa-summary-chunk-vector"));
            }
        }
    }

    #[test]
    fn sorting_work_exhaustion_inside_comparison_stops_key_reads_and_releases_scratch() {
        for length in [64usize, 129, 1025] {
            let scores = merge_scores(length);
            let total = healthy_reads(&scores);
            let preflight = length * (length.ilog2() as usize + 1) * 64 + length * usize::BITS as usize;
            for allowed in [8, total / 2, total - 8] {
                let b = budget(preflight + allowed, Arc::new(AtomicBool::new(false)));
                let reads = Cell::new(0usize);
                let mut order: Vec<_> = (0..length).collect();
                let result = rank(&mut order, &|index| { reads.set(reads.get() + 1); scores[index] }, &b);
                assert!(matches!(result, Err(StageError::Limit(kind)) if kind == "work"));
                assert_eq!(reads.get(), allowed, "stop inside the actual comparator, including late merge/gallop work");
                assert_eq!(b.owned_bytes(), Budget::context_bytes());
            }
        }
    }

    #[test]
    fn sorting_cancellation_inside_comparison_stops_key_reads_and_releases_scratch() {
        for length in [64usize, 129, 1025] {
            let scores = merge_scores(length);
            let total = healthy_reads(&scores);
            for stop_at in [8, total / 2, total - 8] {
                let cancel = Arc::new(AtomicBool::new(false));
                let b = budget(10_000_000, cancel.clone());
                let reads = Cell::new(0usize);
                let mut order: Vec<_> = (0..length).collect();
                let result = rank(&mut order, &|index| {
                    let count = reads.get() + 1;
                    reads.set(count);
                    if count == stop_at { cancel.store(true, Ordering::Relaxed); }
                    scores[index]
                }, &b);
                assert!(matches!(result, Err(StageError::Cancelled)));
                assert_eq!(reads.get(), stop_at, "a final-only cancellation check would continue reading keys");
                assert_eq!(b.owned_bytes(), Budget::context_bytes());
            }
        }
    }
}
