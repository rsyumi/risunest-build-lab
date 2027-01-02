//! The hard limit of a run. A guest that never asks for the time still looks at its stop flag in every loop, and this sets
//! the flag. One thread does so for every engine of the process. It starts with the first run and sleeps while none is late.
use std::{io, sync::{Condvar, Mutex, MutexGuard, PoisonError}, time::Instant};

pub(super) trait Stop: Send { fn stop(&self); }

struct Entry { id: u64, flag: Box<dyn Stop>, limit: Option<Instant>, late: bool }

struct Watch {
    entries: Vec<Entry>,
    next: u64,
    running: bool,
    /// When the thread looks again. `None` while it waits for a call.
    planned: Option<Instant>,
}

static WATCH: Mutex<Watch> = Mutex::new(Watch { entries: Vec::new(), next: 0, running: false, planned: None });
static EARLIER: Condvar = Condvar::new();

fn watch() -> MutexGuard<'static, Watch> { WATCH.lock().unwrap_or_else(PoisonError::into_inner) }

fn keep() {
    let mut watch = watch();
    loop {
        let now = Instant::now();
        for entry in watch.entries.iter_mut().filter(|entry| entry.limit.is_some_and(|limit| limit <= now)) {
            entry.flag.stop();
            (entry.limit, entry.late) = (None, true);
        }
        watch.planned = watch.entries.iter().filter_map(|entry| entry.limit).min();
        watch = match watch.planned {
            Some(at) => EARLIER.wait_timeout(watch, at.saturating_duration_since(now)).unwrap_or_else(PoisonError::into_inner).0,
            None => EARLIER.wait(watch).unwrap_or_else(PoisonError::into_inner),
        };
    }
}

impl Watch {
    fn plan(&self, limit: Instant) { if self.planned.is_none_or(|planned| limit < planned) { EARLIER.notify_one(); } }
}

/// A run under the watch. Its flag is never touched after this has dropped.
pub(super) struct Watched { id: u64, limit: Instant }

impl Watched {
    pub(super) fn new(flag: Box<dyn Stop>, limit: Instant) -> io::Result<Self> {
        let mut watch = watch();
        if !watch.running {
            std::thread::Builder::new().name("lua-box-watch".into()).stack_size(256 << 10).spawn(keep)?;
            watch.running = true;
        }
        let id = watch.next;
        watch.next += 1;
        watch.entries.push(Entry { id, flag, limit: Some(limit), late: false });
        watch.plan(limit);
        Ok(Self { id, limit })
    }

    pub(super) fn limit(&self) -> Instant { self.limit }

    fn set(&self, limit: Option<Instant>) {
        let mut watch = watch();
        if let Some(entry) = watch.entries.iter_mut().find(|entry| entry.id == self.id && !entry.late) { entry.limit = limit; }
        if let Some(limit) = limit { watch.plan(limit); }
    }

    /// The time `wait` takes does not count.
    pub(super) fn pause<T>(&mut self, wait: impl FnOnce() -> T) -> T {
        self.set(None);
        let started = Instant::now();
        let value = wait();
        self.limit = self.limit.checked_add(started.elapsed()).unwrap_or(self.limit);
        self.set(Some(self.limit));
        value
    }

    /// Whether the flag has been set.
    pub(super) fn late(&self) -> bool { watch().entries.iter().any(|entry| entry.id == self.id && entry.late) }

    /// Ends the watch, and says whether it has set the flag. It cannot do so any more afterwards.
    pub(super) fn end(self) -> bool {
        let mut watch = watch();
        let at = watch.entries.iter().position(|entry| entry.id == self.id);
        at.is_some_and(|at| watch.entries.swap_remove(at).late)
    }
}

impl Drop for Watched {
    fn drop(&mut self) { watch().entries.retain(|entry| entry.id != self.id); }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::{atomic::{AtomicU32, Ordering::SeqCst}, Arc}, time::Duration};

    struct Count(Arc<AtomicU32>);
    impl Stop for Count { fn stop(&self) { self.0.fetch_add(1, SeqCst); } }

    fn run(after: Duration) -> (Watched, Arc<AtomicU32>) {
        let stopped = Arc::new(AtomicU32::new(0));
        (Watched::new(Box::new(Count(stopped.clone())), Instant::now() + after).unwrap(), stopped)
    }

    fn eventually(run: &Watched) { while !run.late() { std::thread::yield_now(); } }

    #[test]
    fn only_a_run_past_its_limit_is_stopped_and_once() {
        let (patient, kept) = run(Duration::from_secs(3600));
        // A limit that is earlier than the one the thread waits for wakes it.
        let (late, stopped) = run(Duration::from_millis(5));
        eventually(&late);
        let (second, _second) = run(Duration::from_millis(5));
        eventually(&second);
        assert_eq!((stopped.load(SeqCst), kept.load(SeqCst), patient.late()), (1, 0, false));
    }

    #[test]
    fn a_wait_of_the_app_moves_the_limit() {
        let (mut paused, stopped) = run(Duration::from_millis(50));
        let before = paused.limit();
        // Another run passes its limit meanwhile, so the thread has looked at this one too.
        paused.pause(|| {
            let (other, _flag) = run(Duration::from_millis(100));
            eventually(&other);
        });
        assert_eq!(stopped.load(SeqCst), 0);
        assert!(paused.limit() >= before + Duration::from_millis(100));
        eventually(&paused);
    }

    #[test]
    fn a_run_that_ended_is_not_stopped() {
        let (ended, stopped) = run(Duration::from_millis(5));
        drop(ended);
        let (other, _flag) = run(Duration::from_millis(20));
        eventually(&other);
        assert_eq!(stopped.load(SeqCst), 0);
    }
}
