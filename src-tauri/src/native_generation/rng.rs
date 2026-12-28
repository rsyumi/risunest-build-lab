use super::cbs::Draws;
use risunest_ir::clock::{Clock, System};
use risunest_ir::rng::{OsEntropy, Rng};
use risunest_ir::Error;
use std::sync::{atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering}, Arc, Mutex, PoisonError};

#[derive(Clone, Default)]
pub(super) struct DependencyCut(Arc<CutState>);

#[repr(u8)]
#[derive(Clone, Copy)]
pub(super) enum Dependency { Summary = 1, HypaV3Summary, Embedding, HypaV3Embedding, LocalEmbedding, StoppableEmbeddingFailure,
    TriggerSearch }

#[derive(Default)]
struct CutState { started: AtomicBool, pending: AtomicU8, v3_queue: AtomicUsize }

impl DependencyCut {
    pub(super) fn start(&self) { self.0.started.store(true, Ordering::Release); }
    pub(super) fn wait(&self, dependency: Dependency) {
        self.start();
        self.0.pending.store(dependency as u8, Ordering::Release);
    }
    // Keep the experimental queue open across tokenizer calls. Zero is inactive, one is the last running batch.
    pub(super) fn wait_for_v3_summary(&self, queued: Option<usize>) {
        self.0.v3_queue.store(queued.map_or(0, |n| n + 1), Ordering::Release);
        self.wait(Dependency::HypaV3Summary);
    }
    pub(super) fn wait_for_v3_embedding(&self, queued: usize) {
        self.0.v3_queue.store(queued + 1, Ordering::Release);
        self.wait(Dependency::HypaV3Embedding);
    }
    pub(super) fn finish_v3(&self) { self.0.v3_queue.store(0, Ordering::Release); }
    pub(super) fn queued_hypa_v3(&self) -> Option<usize> { self.0.v3_queue.load(Ordering::Acquire).checked_sub(1) }
    pub(super) fn resumed(&self) { self.0.pending.store(0, Ordering::Release); }
    pub(super) fn pending(&self, dependency: Dependency) -> bool { self.0.pending.load(Ordering::Acquire) == dependency as u8 }
    pub(super) fn started(&self) -> bool { self.0.started.load(Ordering::Acquire) }
}

/// The run's one `Math.random()`, shared by its stages.
#[derive(Clone)]
pub(super) struct SharedRng(Arc<Mutex<Box<dyn Rng + Send>>>);

impl Rng for SharedRng {
    fn random(&mut self) -> Result<f64, Error> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).random()
    }
}

pub(super) struct RunEntropy {
    pub rng: SharedRng,
    pub clock: Arc<dyn Clock + Send + Sync>,
    pub cut: DependencyCut,
}

impl RunEntropy {
    pub(super) fn new(draws: &Draws) -> Self {
        let (rng, clock): (Box<dyn Rng + Send>, Arc<dyn Clock + Send + Sync>) = match draws {
            Draws::Fresh => (Box::new(OsEntropy), Arc::new(System)),
            #[cfg(test)]
            Draws::Pinned(entropy) => (
                match &entropy.draws {
                    Some(draws) => Box::new(risunest_ir::rng::Tape::new(draws.clone())),
                    None => Box::new(OsEntropy),
                },
                match entropy.now {
                    Some(now) => Arc::new(risunest_ir::clock::Fixed(now)),
                    None => Arc::new(System),
                },
            ),
        };
        Self { rng: SharedRng(Arc::new(Mutex::new(rng))), clock, cut: DependencyCut::default() }
    }
}
