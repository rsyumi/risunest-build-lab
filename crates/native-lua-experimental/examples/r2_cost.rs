// Throwaway: what shared accounting costs with one and with several busy threads.
use risunest_native_lua_experimental::{Cancellation, Limits, MemoryBudget, Runtime, Step};
use std::{sync::{atomic::{AtomicU64, Ordering::Relaxed}, Arc, Barrier}, thread, time::{Duration, Instant}};

struct Memory { limit: AtomicU64, used: AtomicU64 }
struct Account { memory: Arc<Memory>, admitted: AtomicU64 }
impl MemoryBudget for Account {
    fn try_reserve(&self, bytes: usize) -> bool {
        let bytes = bytes as u64;
        loop {
            let limit = self.memory.limit.load(Relaxed).max(self.admitted.load(Relaxed));
            let used = self.memory.used.load(Relaxed);
            if used.saturating_add(bytes) > limit { return false; }
            if self.memory.used.compare_exchange_weak(used, used + bytes, Relaxed, Relaxed).is_ok() { return true; }
        }
    }
    fn release(&self, bytes: usize) { self.memory.used.fetch_sub(bytes as u64, Relaxed); }
}

const SCRIPTS: [(&str, &str); 3] = [
    ("small objects", "local n = 0 for i = 1, 400000 do local t = { i, 'x' .. i } n = n + #t[2] end return n"),
    ("json-like tables", "local n = 0 for r = 1, 20 do local all = {} for i = 1, 8000 do all[i] = { role = 'char', data = 'row ' .. i, time = i } end n = n + #all end return n"),
    ("text replacement", "local text = string.rep('lorem ipsum dolor ', 60) local n = 0 for i = 1, 6000 do n = n + #string.gsub(text .. i, 'ipsum', '<b>%0</b>') end return n"),
];

fn round(threads: usize, script: &'static str, memory: Option<Arc<Memory>>) -> f64 {
    let ready = Arc::new(Barrier::new(threads + 1));
    let workers: Vec<_> = (0..threads).map(|_| {
        let (ready, memory) = (ready.clone(), memory.clone());
        thread::Builder::new().stack_size(8 << 20).spawn(move || {
            let budget = memory.map(|memory| Arc::new(Account { memory, admitted: AtomicU64::new(1 << 30) }) as Arc<dyn MemoryBudget>);
            let limits = Limits { memory_bytes: 256 << 20, ..Limits::default() };
            let mut runtime = Runtime::with_memory_budget(limits, budget).unwrap();
            ready.wait();
            let started = Instant::now();
            runtime.start(script, Duration::from_secs(60), Cancellation::default()).unwrap();
            loop {
                match runtime.step() { Step::Suspended => continue, Step::Complete(_) => break, other => panic!("{other:?}") }
            }
            started.elapsed().as_secs_f64() * 1000.0
        }).unwrap()
    }).collect();
    ready.wait();
    workers.into_iter().map(|worker| worker.join().unwrap()).fold(0.0, f64::max)
}

fn main() {
    println!("R2 cpus {}", thread::available_parallelism().unwrap());
    for (name, script) in SCRIPTS {
        for threads in [1, 2, 4] {
            let (mut own, mut shared) = (Vec::new(), Vec::new());
            for sample in 0..13 {
                let memory = || Some(Arc::new(Memory { limit: AtomicU64::new(1 << 30), used: AtomicU64::new(0) }));
                let (a, b) = if sample % 2 == 0 { let a = round(threads, script, None); (a, round(threads, script, memory())) }
                    else { let b = round(threads, script, memory()); (round(threads, script, None), b) };
                if sample > 1 { own.push(a); shared.push(b); }
            }
            own.sort_by(f64::total_cmp);
            shared.sort_by(f64::total_cmp);
            let (a, b) = (own[own.len() / 2], shared[shared.len() / 2]);
            println!("R2 {name:18} threads {threads}: own limit {a:7.1} ms, shared {b:7.1} ms, {:+.1} %  (min {:.1} / {:.1})", (b / a - 1.0) * 100.0, own[0], shared[0]);
        }
    }
}
