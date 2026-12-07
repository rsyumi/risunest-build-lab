use super::cbs::{Continued, Draws, Recording, MAX_DRAWS};
use risunest_ir::clock::{Clock, Fixed, System};
use risunest_ir::rng::{OsEntropy, Rng, Tape};
use risunest_ir::Error;
use std::sync::{atomic::{AtomicBool, AtomicU8, Ordering}, Arc, Mutex, PoisonError};

#[derive(Clone, Default)]
pub(super) struct DependencyCut(Arc<CutState>);

#[repr(u8)]
#[derive(Clone, Copy)]
pub(super) enum Dependency { Summary = 1, HypaV3Summary, Embedding, HypaV3Embedding, LocalEmbedding, StoppableEmbeddingFailure }

#[derive(Default)]
struct CutState { started: AtomicBool, drew: AtomicBool, pending: AtomicU8 }

impl DependencyCut {
    pub(super) fn start(&self) { self.0.started.store(true, Ordering::Release); }
    pub(super) fn wait(&self, dependency: Dependency) {
        self.start();
        self.0.pending.store(dependency as u8, Ordering::Release);
    }
    pub(super) fn resumed(&self) { self.0.pending.store(0, Ordering::Release); }
    pub(super) fn pending(&self, dependency: Dependency) -> bool { self.0.pending.load(Ordering::Acquire) == dependency as u8 }
    pub(super) fn started(&self) -> bool { self.0.started.load(Ordering::Acquire) }
    #[allow(dead_code)]
    pub(super) fn drew(&self) -> bool { self.0.drew.load(Ordering::Acquire) }
}

struct Cursor { rng: Box<dyn Rng + Send>, draws: usize, cut: DependencyCut, probe: bool }

#[derive(Clone)]
pub(super) struct SharedRng(Arc<Mutex<Cursor>>);

impl Rng for SharedRng {
    fn random(&mut self) -> Result<f64, Error> {
        let mut cursor = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let after_dependency = cursor.cut.started();
        if after_dependency { cursor.cut.0.drew.store(true, Ordering::Release); }
        if cursor.draws == MAX_DRAWS { return Err(Error::Limit("cbs-draws")); }
        let value = if after_dependency {
            // Any draw beyond the stand-in boundary declines admission, so it stays off the recorded tape.
            if cursor.probe { 0.5 } else { OsEntropy.random()? }
        } else { cursor.rng.random()? };
        cursor.draws += 1;
        Ok(value)
    }
}

struct DependencyClock { fixed: Fixed, cut: DependencyCut }

impl Clock for DependencyClock {
    fn now_ms(&self) -> f64 {
        if self.cut.started() { System.now_ms() } else { self.fixed.now_ms() }
    }
}

pub(super) struct RunEntropy {
    pub rng: SharedRng,
    pub clock: Arc<dyn Clock + Send + Sync>,
    pub cut: DependencyCut,
}

impl RunEntropy {
    pub(super) fn new(draws: &Draws, probe: bool) -> Self {
        let (rng, now): (Box<dyn Rng + Send>, f64) = match draws {
            Draws::Record(recorder) => (Box::new(Recording(recorder.draws.clone())), recorder.now),
            Draws::Replay(entropy) => (Box::new(Tape::new(entropy.draws.iter().map(|draw| f64::from_bits(*draw)).collect())),
                f64::from_bits(entropy.now)),
            Draws::ReplayThenFresh { entropy, served } => (Box::new(Continued::new(entropy, served)), f64::from_bits(entropy.now)),
            Draws::Fresh => (Box::new(OsEntropy), System.now_ms()),
        };
        let cut = DependencyCut::default();
        let clock: Arc<dyn Clock + Send + Sync> = if probe { Arc::new(Fixed(now)) }
            else { Arc::new(DependencyClock { fixed: Fixed(now), cut: cut.clone() }) };
        Self { rng: SharedRng(Arc::new(Mutex::new(Cursor { rng, draws: 0, cut: cut.clone(), probe }))), clock, cut }
    }
}
