// Throwaway: the app's own lua_memory.rs with one and with several busy engines, and the same with a small credit per engine.
use risunest_native_lua_experimental::{Cancellation, Limits, MemoryBudget, Runtime, Step};
use std::{sync::{atomic::{AtomicU64, Ordering::Relaxed}, mpsc, Arc, Barrier}, thread, time::{Duration, Instant}};

#[allow(dead_code)]
#[path = "r2_lua_memory_copy.rs"]
mod memory;
#[allow(dead_code)]
enum Command { Evict }
type EngineKey = (String, String, String, u8);
#[allow(dead_code)]
struct Worker { key: Option<EngineKey>, running: bool, sender: mpsc::Sender<Command>, handle: thread::JoinHandle<()> }

const CHUNK: u64 = 64 << 10;
/// Only the engine's own worker uses the credit, so it needs no atomic read-modify-write.
struct Credit { account: memory::Account, credit: AtomicU64 }
impl MemoryBudget for Credit {
    fn try_reserve(&self, bytes: usize) -> bool {
        let (credit, bytes) = (self.credit.load(Relaxed), bytes as u64);
        if credit >= bytes { self.credit.store(credit - bytes, Relaxed); return true; }
        let missing = bytes - credit;
        if self.account.memory.usage().used_bytes + missing + CHUNK <= self.account.memory.limit() && self.account.try_reserve((missing + CHUNK) as usize) {
            self.credit.store(CHUNK, Relaxed);
            return true;
        }
        if !self.account.try_reserve(missing as usize) { return false; }
        self.credit.store(0, Relaxed);
        true
    }
    fn release(&self, bytes: usize) {
        let credit = self.credit.load(Relaxed) + bytes as u64;
        if credit <= 2 * CHUNK { self.credit.store(credit, Relaxed); return; }
        self.account.release((credit - CHUNK) as usize);
        self.credit.store(CHUNK, Relaxed);
    }
}
impl Drop for Credit { fn drop(&mut self) { self.account.release(self.credit.load(Relaxed) as usize); } }

const SCRIPTS: [(&str, &str); 4] = [
    ("small objects", "local n = 0 for i = 1, 400000 do local t = { i, 'x' .. i } n = n + #t[2] end return n"),
    ("tables of rows", "local n = 0 for r = 1, 20 do local all = {} for i = 1, 8000 do all[i] = { role = 'char', data = 'row ' .. i, time = i } end n = n + #all end return n"),
    ("closures and split", "local n = 0 for i = 1, 4000 do local f = function(w) n = n + #w return w end local out = {} for w in string.gmatch('one two three four five six seven eight', '%a+') do out[#out + 1] = f(w) .. i end n = n + #table.concat(out, ' ') end return n"),
    ("text replacement", "local text = string.rep('lorem ipsum dolor ', 60) local n = 0 for i = 1, 6000 do n = n + #string.gsub(text .. i, 'ipsum', '<b>%0</b>') end return n"),
];

#[derive(Clone, Copy)]
enum Arm { Own, Shared, Credit }

fn round(threads: usize, script: &'static str, arm: Arm) -> f64 {
    let memory = memory::Memory::new(1 << 30);
    let ready = Arc::new(Barrier::new(threads + 1));
    let workers: Vec<_> = (0..threads).map(|_| {
        let (ready, memory) = (ready.clone(), memory.clone());
        thread::Builder::new().stack_size(8 << 20).spawn(move || {
            let account = memory::Account { memory, admitted: AtomicU64::new(1 << 30) };
            let budget: Option<Arc<dyn MemoryBudget>> = match arm {
                Arm::Own => None, Arm::Shared => Some(Arc::new(account)),
                Arm::Credit => Some(Arc::new(Credit { account, credit: AtomicU64::new(0) })),
            };
            let mut runtime = Runtime::with_memory_budget(Limits { memory_bytes: 256 << 20, ..Limits::default() }, budget).unwrap();
            ready.wait();
            let started = Instant::now();
            runtime.start(script, Duration::from_secs(60), Cancellation::default()).unwrap();
            loop { match runtime.step() { Step::Suspended => continue, Step::Complete(_) => break, other => panic!("{other:?}") } }
            started.elapsed().as_secs_f64() * 1000.0
        }).unwrap()
    }).collect();
    ready.wait();
    let slowest = workers.into_iter().map(|worker| worker.join().unwrap()).fold(0.0, f64::max);
    assert_eq!(memory.usage().used_bytes, 0);
    slowest
}

fn main() {
    println!("R2 cpus {}", thread::available_parallelism().unwrap());
    for (name, script) in SCRIPTS {
        for threads in [1, 2, 4] {
            let mut times = [Vec::new(), Vec::new(), Vec::new()];
            for sample in 0..13 {
                for step in 0..3 {
                    let at = (sample + step) % 3;
                    let time = round(threads, script, [Arm::Own, Arm::Shared, Arm::Credit][at]);
                    if sample > 1 { times[at].push(time); }
                }
            }
            let [own, shared, credit] = times.map(|mut all| { all.sort_by(f64::total_cmp); all[all.len() / 2] });
            println!("R2 {name:18} engines {threads}: own limit only {own:7.1} ms, shared {shared:7.1} ms ({:+.0} %), shared with a 64 KiB credit {credit:7.1} ms ({:+.0} %)",
                (shared / own - 1.0) * 100.0, (credit / own - 1.0) * 100.0);
        }
    }
}
