//! Replays `tests/fixtures/rust-core/memory/embedding-requests.*.json`: how many texts each embedding request holds.

use risunest_ir::stage::{EmbedRequest, HostReply, HostRequest, StageError, Step};
use risunest_ir::{Budget, Limits, OwnedVec, Text};
use risunest_memory::hanurai::{Retrieval, RetrievalOutput};
use risunest_memory::hypa_v1::*;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::sync::{atomic::AtomicBool, Arc, Mutex};

const CASES: &[u8] = include_bytes!("../../../../tests/fixtures/rust-core/memory/embedding-requests.cases.json");
const EXPECTED: &[u8] = include_bytes!("../../../../tests/fixtures/rust-core/memory/embedding-requests.expected.json");

fn budget() -> Budget {
    Budget::new(Limits { max_owned_bytes: 1 << 28, max_json_bytes: 1 << 24, max_text_units: 1 << 24, max_values: 1 << 20,
        max_depth: 64, max_work: 1 << 30 }, Arc::new(AtomicBool::new(false))).unwrap()
}

struct NoCache;
impl ImmediateCache for NoCache {
    fn read_batch(&mut self, _: &[CacheKey], b: &Budget) -> Result<OwnedVec<Option<CacheRow>>, CacheError> {
        OwnedVec::new(b).map_err(|error| CacheError::Terminal(error.into()))
    }
    fn write_batch(&mut self, _: &EmbeddingTarget, _: &[CacheWrite], _: &Budget) -> Result<(), CacheError> { Ok(()) }
}

/// Suspends for every request and answers it with one vector for each text.
struct Service { sent: Arc<Mutex<Vec<usize>>>, pending: usize }
impl Service {
    fn suspend(&mut self, count: usize, b: &Budget) -> Result<Step<EmbeddingBatch>, StageError> {
        self.sent.lock().unwrap().push(count);
        self.pending = count;
        Ok(Step::NeedsHost(HostRequest::Embed(EmbedRequest { model: Text::from_str("synthetic", b)?, texts: Vec::new() })))
    }
}
impl EmbeddingService for Service {
    fn embed(&mut self, request: EmbeddingRequest, b: &Budget) -> Result<Step<EmbeddingBatch>, StageError> {
        let EmbeddingInput::Batch(texts) = &request.input else { panic!("expected a list of texts") };
        self.suspend(texts.as_slice().len(), b)
    }
    fn embed_document_groups(&mut self, _: EmbeddingTarget, groups: OwnedVec<OwnedVec<Text>>, b: &Budget) -> Result<Step<EmbeddingBatch>, StageError> {
        self.suspend(groups.as_slice().len(), b)
    }
    fn resume(&mut self, _: HostReply, b: &Budget) -> Result<Step<EmbeddingBatch>, StageError> {
        let mut rows = OwnedVec::new(b)?;
        for _ in 0..self.pending {
            let mut row = OwnedVec::new(b)?;
            row.push(1.0)?;
            rows.push(Some(EmbeddingVector::F64(row)))?;
        }
        Ok(Step::Done(rows))
    }
}

/// Finishes one round and returns how many tasks waited behind each request.
fn finish(retrieval: &mut HypaV1Retrieval<NoCache, Service>, mut step: Step<RetrievalOutput>, b: &Budget) -> Vec<Option<usize>> {
    let mut queued = Vec::new();
    loop {
        match step {
            Step::Done(RetrievalOutput::Prepared) => return queued,
            Step::Done(RetrievalOutput::Scored(_)) => panic!("expected prepared texts"),
            Step::NeedsHost(_) => {
                queued.push(retrieval.queued_embeddings());
                step = retrieval.resume(HostReply::Embeddings(Vec::new()), b).unwrap();
            }
        }
    }
}

#[test]
fn requests_hold_the_texts_that_typescript_puts_into_them() {
    let cases: Value = serde_json::from_slice(CASES).unwrap();
    let expected: Value = serde_json::from_slice(EXPECTED).unwrap();
    let digest: String = Sha256::digest(CASES).iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(expected["fixtureSha256"], digest, "the expected file is stale");
    for (case, expected) in cases["cases"].as_array().unwrap().iter().zip(expected["cases"].as_array().unwrap()) {
        assert_eq!(case["id"], expected["id"]);
        let id = &case["id"];
        let expected: Vec<usize> = expected["result"].as_array().unwrap().iter().map(|count| count.as_u64().unwrap() as usize).collect();
        let b = budget();
        let mut texts = Vec::new();
        for run in case["texts"].as_array().unwrap() {
            let unit: Vec<u16> = match run[0].as_str() { Some(text) => text.encode_utf16().collect(), None => vec![run[0].as_u64().unwrap() as u16] };
            for _ in 0..run[2].as_u64().unwrap() {
                let mut units: Vec<u16> = format!("{:03}", texts.len()).encode_utf16().collect();
                units.extend(unit.repeat(run[1].as_u64().unwrap() as usize));
                texts.push(Text::from_units(&units, &b).unwrap());
            }
        }
        let (model, route) = (case["model"].as_str().unwrap(), case["route"].as_str().unwrap());
        let empty = Text::from_str("", &b).unwrap();
        let target = EmbeddingTarget::capture(&Text::from_str(model, &b).unwrap(), None, &empty, &empty, &b).unwrap();
        let local = model == "MiniLM";
        let target = if local { target.for_local_model() } else { target };
        let sent = Arc::new(Mutex::new(Vec::new()));
        let service = Service { sent: sent.clone(), pending: 0 };
        if route == "documents" {
            let mut start = 0;
            let ends = target.request_ends(&texts, EmbeddingPurpose::Document, &b).unwrap();
            let counts: Vec<_> = ends.as_slice().iter().map(|&end| { let count = end - start; start = end; count }).collect();
            assert_eq!(counts, expected, "{id}: vectors alone");
            let mut retrieval = HypaV1Retrieval::new(target, NoCache, service, 64).unwrap();
            let step = retrieval.prepare(texts, &b).unwrap();
            finish(&mut retrieval, step, &b);
        } else {
            let mut retrieval = HypaV1Retrieval::new(target.for_experimental_summary(if local { 10 } else { 50 }), NoCache, service, 64).unwrap();
            let queued = if route == "chunks" {
                let step = retrieval.prepare(texts, &b).unwrap();
                finish(&mut retrieval, step, &b)
            } else {
                let document = vec![Text::from_str("document", &b).unwrap()];
                let step = if retrieval.is_contextual_summary() { retrieval.prepare_groups(document, &[1], &b) } else { retrieval.prepare(document, &b) }.unwrap();
                finish(&mut retrieval, step, &b);
                sent.lock().unwrap().clear();
                let step = retrieval.prepare_queries(texts, &b).unwrap();
                finish(&mut retrieval, step, &b)
            };
            // A contextual provider can split one task into several requests.
            if !model.starts_with("voyage") {
                assert_eq!(queued, (0..expected.len()).rev().map(Some).collect::<Vec<_>>(), "{id}: tasks that wait");
            }
        }
        assert_eq!(*sent.lock().unwrap(), expected, "{id}");
    }
}
