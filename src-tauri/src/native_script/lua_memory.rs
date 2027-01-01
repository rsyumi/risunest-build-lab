//! The two Lua worker pools share one allowance. Allocation only locks the idle
//! list under pressure. Each Lua state is dropped on its own pinned worker.
//! An engine that counts all memory it holds ([`risunest_lua_engine::MemoryCount::Whole`]) gives nothing back before
//! that, so an idle one stands here with the most it ever needed.
use super::{Command, EngineKey, Worker};
use risunest_lua_engine::MemoryBudget;
use std::{collections::VecDeque, sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, Weak, mpsc,
    atomic::{AtomicU64, Ordering::Relaxed}}, thread::ThreadId};

const CHUNK: u64 = 64 << 10;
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
    accounts: Vec<Weak<Account>>,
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

    fn evict_oldest(&mut self) {
        while self.retiring.is_empty() && !self.idle.is_empty() { self.evict(0); }
    }

    fn reclaim(&self) {
        for account in self.accounts.iter().filter_map(Weak::upgrade) { account.refund(); }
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
    reserved: AtomicU64,
    engines: Mutex<Engines>,
    released: Condvar,
}

impl Memory {
    pub(super) fn new(bytes: u64) -> Arc<Self> {
        Arc::new(Self { limit: AtomicU64::new(bytes), reserved: AtomicU64::new(0), engines: Mutex::default(), released: Condvar::new() })
    }

    pub(super) fn engines(&self) -> MutexGuard<'_, Engines> {
        self.engines.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn limit(&self) -> u64 { self.limit.load(Relaxed) }

    pub(super) fn account(self: &Arc<Self>) -> Arc<Account> {
        let account = Arc::new(Account { memory: self.clone(), admitted: AtomicU64::new(0),
            live: AtomicU64::new(0), spare: AtomicU64::new(0) });
        let mut engines = self.engines();
        engines.accounts.retain(|old| old.strong_count() != 0);
        engines.accounts.push(Arc::downgrade(&account));
        account
    }

    pub(super) fn usage(&self) -> Usage {
        let engines = self.engines();
        Usage { limit_mi_b: (self.limit() / MIB) as u32, default_mi_b: DEFAULT_MIB,
            used_bytes: engines.accounts.iter().filter_map(Weak::upgrade).map(|account| account.live.load(Relaxed)).sum(),
            active: engines.active, idle: engines.idle.len() }
    }

    // Several allocators can need the same space. Wait for an eviction already
    // in flight before discarding another engine or refusing an allocation.
    fn make_room(&self, bytes: u64, limit: u64) -> bool {
        let mut engines = self.engines();
        engines.reclaim();
        if self.reserved.load(Relaxed).saturating_add(bytes) <= limit { return true; }
        engines.evict_oldest();
        // A finalizer running during lua_close must never wait for its own worker.
        if engines.retiring.is_empty() || engines.retiring.contains(&std::thread::current().id()) { return false; }
        drop(self.released.wait(engines).unwrap_or_else(std::sync::PoisonError::into_inner));
        true
    }

    // Check under the same lock as publishing a newly idle engine. An owner
    // that was still active during a resize may finish above the new limit.
    pub(super) fn trim(&self, engines: &mut Engines) {
        if self.reserved.load(Relaxed) <= self.limit() { return; }
        engines.reclaim();
        if self.reserved.load(Relaxed) > self.limit() { engines.evict_oldest(); }
    }

    pub(super) fn retire(&self, close: impl FnOnce()) {
        struct Retirement<'a>(&'a Memory);
        impl Drop for Retirement<'_> {
            fn drop(&mut self) { self.0.retired(); }
        }

        let _retirement = Retirement(self);
        close();
    }

    fn retired(&self) {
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
        drop(self.released.wait_while(engines, |cache| self.reserved.load(Relaxed) > self.limit() && !cache.retiring.is_empty())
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

/// One pinned worker owns the engine and updates its byte count. Only
/// unused credit can be reclaimed by another worker, before evicting any VM.
#[repr(align(64))]
pub(super) struct Account {
    pub(super) memory: Arc<Memory>,
    // A waiting owner keeps the allowance it had at the start of the turn.
    pub(super) admitted: AtomicU64,
    live: AtomicU64,
    spare: AtomicU64,
}

impl Account {
    fn refund(&self) {
        let unused = self.spare.swap(0, Relaxed);
        if unused != 0 { self.memory.reserved.fetch_sub(unused, Relaxed); }
    }

    fn refill(&self, bytes: u64) -> bool {
        self.refund();
        loop {
            let limit = self.memory.limit().max(self.admitted.load(Relaxed));
            let reserved = self.memory.reserved.load(Relaxed);
            let available = limit.saturating_sub(reserved);
            if bytes > available {
                if !self.memory.make_room(bytes, limit) { return false; }
                continue;
            }
            // Never evict a VM or refuse an allocation just to round up.
            let charge = if available >= CHUNK { bytes.max(CHUNK) } else { bytes };
            if self.memory.reserved.compare_exchange_weak(reserved, reserved + charge, Relaxed, Relaxed).is_ok() {
                self.spare.store(charge - bytes, Relaxed);
                return true;
            }
        }
    }
}

impl MemoryBudget for Account {
    fn try_reserve(&self, bytes: usize) -> bool {
        let bytes = bytes as u64;
        if self.spare.fetch_update(Relaxed, Relaxed, |left| left.checked_sub(bytes)).is_err() && !self.refill(bytes) {
            return false;
        }
        self.live.store(self.live.load(Relaxed) + bytes, Relaxed);
        true
    }

    fn release(&self, bytes: usize) {
        let bytes = bytes as u64;
        let live = self.live.load(Relaxed) - bytes;
        self.live.store(live, Relaxed);
        let spare = self.spare.fetch_add(bytes, Relaxed) + bytes;
        // The account outlives the VM. Return even a partial block on lua_close.
        if live == 0 || spare >= 2 * CHUNK { self.refund(); }
    }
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

#[cfg(test)]
#[test]
fn spare_credit_is_available_to_other_engines_and_returned_in_full_on_close() {
    let memory = Memory::new(CHUNK);
    let (first, second) = (memory.account(), memory.account());
    assert!(first.try_reserve(21));
    first.release(8);
    assert_eq!(memory.usage().used_bytes, 13);
    let rest = CHUNK as usize - 13;
    assert!(second.try_reserve(rest));
    assert!(!first.try_reserve(1));
    assert_eq!(memory.usage().used_bytes, CHUNK);
    second.release(rest);
    first.release(13);
    assert_eq!(memory.reserved.load(Relaxed), 0);
    assert!(first.try_reserve(CHUNK as usize));
    first.release(CHUNK as usize);
}

#[cfg(test)]
#[test]
fn retirement_finishes_even_when_closing_the_engine_panics() {
    let memory = Memory::new(CHUNK);
    memory.engines().retiring.push(std::thread::current().id());
    let result = std::panic::catch_unwind(|| memory.retire(|| panic!("synthetic close failure")));
    assert!(result.is_err());
    assert!(memory.engines().retiring.is_empty());
}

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
