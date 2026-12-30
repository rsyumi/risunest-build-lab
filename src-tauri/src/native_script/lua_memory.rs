//! The two Lua worker pools share one allowance. Allocation only locks the idle
//! list under pressure. Each Lua state is dropped on its own pinned worker.
use super::{Command, EngineKey, Worker};
use risunest_native_lua_experimental::MemoryBudget;
use std::{collections::VecDeque, sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, mpsc,
    atomic::{AtomicU64, Ordering::Relaxed}}, thread::ThreadId};

const MIB: u64 = 1 << 20;
const DEFAULT_MIB: u32 = if cfg!(any(target_os = "android", target_os = "ios")) { 512 } else { 1024 };

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Usage {
    pub(super) limit_mi_b: u32,
    pub(super) default_mi_b: u32,
    pub(super) used_bytes: u64,
    pub(super) active: usize,
    pub(super) idle: usize,
}

struct Idle {
    id: ThreadId,
    key: EngineKey,
    sender: mpsc::Sender<Command>,
}

#[derive(Default)]
pub(super) struct Engines {
    active: usize,
    idle: VecDeque<Idle>,
    retiring: Vec<ThreadId>,
}

impl Engines {
    // Lock order is queue, then engines. Removing the key and sending Evict
    // under this lock ensures a later Run on the same worker always follows it.
    pub(super) fn checkout(&mut self, workers: &[Worker], key: Option<&EngineKey>) -> Option<usize> {
        let mut free = None;
        for (index, worker) in workers.iter().enumerate().filter(|(_, w)| !w.running) {
            let id = worker.handle.thread().id();
            match self.idle.iter().position(|idle| idle.id == id) {
                Some(at) if Some(&self.idle[at].key) == key => {
                    self.idle.remove(at);
                    return Some(index);
                }
                None if free.is_none() => free = Some(index),
                _ => {}
            }
        }
        free
    }

    pub(super) fn start(&mut self) { self.active += 1; }

    pub(super) fn finish(&mut self, worker: &mut Worker, cached: bool) {
        self.active -= 1;
        worker.running = false;
        if let Some(key) = worker.key.take().filter(|_| cached) {
            self.idle.push_back(Idle { id: worker.handle.thread().id(), key, sender: worker.sender.clone() });
        }
    }

    fn evict(&mut self, index: usize) {
        if let Some(idle) = self.idle.remove(index) {
            if idle.sender.send(Command::Evict).is_ok() { self.retiring.push(idle.id); }
        }
    }

    pub(super) fn trim_pool(&mut self, workers: &[Worker], capacity: usize) {
        if self.idle.len() <= capacity { return; }
        let mut local = self.idle.iter().enumerate().filter(|(_, idle)|
            workers.iter().any(|worker| worker.handle.thread().id() == idle.id));
        if let Some((oldest, _)) = local.next() {
            if local.count() >= capacity {
                self.evict(oldest);
            }
        }
    }

    pub(super) fn remove(&mut self, worker: &Worker) {
        if worker.running { self.active -= 1; }
        self.idle.retain(|idle| idle.id != worker.handle.thread().id());
    }
}

pub(super) struct Memory {
    limit: AtomicU64,
    used: AtomicU64,
    engines: Mutex<Engines>,
    released: Condvar,
}

impl Memory {
    pub(super) fn new(bytes: u64) -> Arc<Self> {
        Arc::new(Self { limit: AtomicU64::new(bytes), used: AtomicU64::new(0), engines: Mutex::default(), released: Condvar::new() })
    }

    pub(super) fn engines(&self) -> MutexGuard<'_, Engines> {
        self.engines.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn limit(&self) -> u64 { self.limit.load(Relaxed) }
    #[cfg(test)]
    pub(crate) fn review_state(&self) -> (u64, usize, usize, usize) {
        let engines = self.engines();
        (self.used.load(Relaxed), engines.active, engines.idle.len(), engines.retiring.len())
    }

    pub(super) fn usage(&self) -> Usage {
        let engines = self.engines();
        Usage { limit_mi_b: (self.limit() / MIB) as u32, default_mi_b: DEFAULT_MIB,
            used_bytes: self.used.load(Relaxed), active: engines.active, idle: engines.idle.len() }
    }

    // Several allocators can need the same space. Wait for an eviction already
    // in flight before discarding another engine or refusing an allocation.
    fn make_room(&self, bytes: u64, limit: u64) -> bool {
        let mut engines = self.engines();
        if self.used.load(Relaxed).saturating_add(bytes) <= limit { return true; }
        if engines.retiring.is_empty() { engines.evict(0); }
        // A finalizer running during lua_close must never wait for its own worker.
        if engines.retiring.is_empty() || engines.retiring.contains(&std::thread::current().id()) { return false; }
        drop(self.released.wait(engines).unwrap_or_else(std::sync::PoisonError::into_inner));
        true
    }

    // Check under the same lock as publishing a newly idle engine. An owner
    // that was still active during a resize may finish above the new limit.
    pub(super) fn trim(&self, engines: &mut Engines) {
        if self.used.load(Relaxed) > self.limit() && engines.retiring.is_empty() { engines.evict(0); }
    }

    pub(super) fn retired(&self) {
        let mut engines = self.engines();
        let id = std::thread::current().id();
        engines.retiring.retain(|worker| *worker != id);
        self.trim(&mut engines);
        self.released.notify_all();
    }

    pub(super) fn resize(&self, bytes: u64) {
        let mut engines = self.engines();
        self.limit.store(bytes, Relaxed);
        self.trim(&mut engines);
        drop(self.released.wait_while(engines, |cache| self.used.load(Relaxed) > self.limit() && !cache.retiring.is_empty())
            .unwrap_or_else(std::sync::PoisonError::into_inner));
    }

    pub(super) fn clear_idle(&self) {
        let mut engines = self.engines();
        while !engines.idle.is_empty() { engines.evict(0); }
        drop(self.released.wait_while(engines, |cache| !cache.retiring.is_empty())
            .unwrap_or_else(std::sync::PoisonError::into_inner));
    }
}

pub(super) fn shared() -> &'static Arc<Memory> {
    static MEMORY: OnceLock<Arc<Memory>> = OnceLock::new();
    MEMORY.get_or_init(|| Memory::new(u64::from(DEFAULT_MIB) * MIB))
}

/// A lower setting applies to the next turn. An owner waiting on a dialog
/// keeps its original allowance until it returns, even if its cache is cleared.
pub(super) struct Account {
    pub(super) memory: Arc<Memory>,
    pub(super) admitted: AtomicU64,
}

impl MemoryBudget for Account {
    fn try_reserve(&self, bytes: usize) -> bool {
        let bytes = bytes as u64;
        loop {
            let limit = self.memory.limit().max(self.admitted.load(Relaxed));
            let used = self.memory.used.load(Relaxed);
            if used.saturating_add(bytes) > limit {
                if !self.memory.make_room(bytes, limit) { return false; }
            } else if self.memory.used.compare_exchange_weak(used, used + bytes, Relaxed, Relaxed).is_ok() {
                return true;
            }
        }
    }

    fn release(&self, bytes: usize) { self.memory.used.fetch_sub(bytes as u64, Relaxed); }
}

fn configure(memory: &Memory, limit_mi_b: Option<u32>, clear_idle: bool) -> Result<Usage, String> {
    if let Some(limit) = limit_mi_b {
        let limit = match limit {
            0 => DEFAULT_MIB,
            256..=8192 => limit,
            _ => return Err("invalid-lua-memory-limit".into()),
        };
        memory.resize(u64::from(limit) * MIB);
    }
    if clear_idle { memory.clear_idle(); }
    Ok(memory.usage())
}

/// Other running engines that hold all but `left` bytes of the process's allowance.
#[cfg(test)]
pub(crate) struct ReviewHeld(u64);
#[cfg(test)]
impl ReviewHeld {
    pub(crate) fn all_but(left: u64) -> Self {
        let memory = shared();
        memory.clear_idle();
        let bytes = memory.limit() - memory.used.load(Relaxed) - left;
        memory.used.fetch_add(bytes, Relaxed);
        Self(bytes)
    }
}
#[cfg(test)]
impl Drop for ReviewHeld { fn drop(&mut self) { shared().used.fetch_sub(self.0, Relaxed); } }

#[cfg(test)]
#[test]
fn lua_memory_reports_the_effective_platform_limit_and_rejects_invalid_changes() {
    let memory = Memory::new(1);
    for invalid in [1, 255, 8193, u32::MAX] {
        assert!(configure(&memory, Some(invalid), false).is_err());
        assert_eq!(memory.limit(), 1);
    }
    for custom in [256, 777, 8192] {
        configure(&memory, Some(custom), false).unwrap();
        assert_eq!(memory.limit(), u64::from(custom) << 20);
        assert_eq!(configure(&memory, None, false).unwrap().limit_mi_b, custom);
    }
    let automatic = configure(&memory, Some(0), false).unwrap();
    let default = if cfg!(any(target_os = "android", target_os = "ios")) { 512 } else { 1024 };
    assert_eq!(serde_json::to_value(automatic).unwrap(), serde_json::json!({
        "limitMiB": default, "defaultMiB": default, "active": 0, "idle": 0, "usedBytes": 0
    }));
}

#[tauri::command]
pub(crate) async fn native_lua_memory(limit_mi_b: Option<u32>, clear_idle: Option<bool>) -> Result<Usage, String> {
    if limit_mi_b.is_none() && !clear_idle.unwrap_or_default() { return Ok(shared().usage()); }
    tauri::async_runtime::spawn_blocking(move || configure(shared(), limit_mi_b, clear_idle.unwrap_or_default()))
        .await.map_err(|_| "lua-memory-worker".to_owned())?
}
