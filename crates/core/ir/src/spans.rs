//! Writes how long named stages take to the file `RISUNEST_SPANS` names. Without that variable nothing is recorded.
//!
//! `S name start wall cpu thread` is a stage on one thread, `A` one that awaits or spans threads (no CPU time),
//! `H start name count wall thread` what repeated inside the stage that started at `start`, and `M` a point in time.
//! Times are microseconds, starts since the Unix epoch.

use std::{borrow::Cow, cell::{Cell, RefCell}, fmt::Write as _, io::Write as _, sync::{Mutex, OnceLock}};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

type Name = Cow<'static, str>;
struct Recorder { lines: Mutex<String>, origin: Instant, epoch_us: u64, cycles_per_us: f64 }

fn recorder() -> Option<&'static Recorder> {
    static RECORDER: OnceLock<Option<Recorder>> = OnceLock::new();
    RECORDER.get_or_init(|| {
        let path = std::env::var_os("RISUNEST_SPANS").filter(|path| !path.is_empty())?;
        let mut file = std::fs::OpenOptions::new().create(true).append(true).open(path).ok()?;
        std::thread::Builder::new().name("spans".into()).spawn(move || loop {
            std::thread::sleep(Duration::from_millis(100));
            let lines = match recorder() { Some(all) => std::mem::take(&mut *lock(&all.lines)), None => return };
            if !lines.is_empty() && file.write_all(lines.as_bytes()).is_err() { return; }
        }).ok()?;
        let cycles_per_us = cpu::cycles_per_us();
        let origin = Instant::now();
        let epoch_us = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |time| time.as_micros() as u64);
        Some(Recorder { lines: Mutex::new(String::new()), origin, epoch_us, cycles_per_us })
    }).as_ref()
}

fn lock<T>(value: &Mutex<T>) -> std::sync::MutexGuard<'_, T> { value.lock().unwrap_or_else(|error| error.into_inner()) }

struct Repeated { name: Name, count: u64, wall: u64 }
thread_local! {
    static REPEATED: RefCell<Vec<Repeated>> = const { RefCell::new(Vec::new()) };
    static STATEMENTS: RefCell<Vec<Instant>> = const { RefCell::new(Vec::new()) };
    static THREAD: Cell<u64> = const { Cell::new(0) };
}

fn thread() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    THREAD.try_with(|id| {
        if id.get() == 0 { id.set(NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)); }
        id.get()
    }).unwrap_or(0)
}

impl Recorder {
    fn at(&self, time: Instant) -> u64 { self.epoch_us + time.saturating_duration_since(self.origin).as_micros() as u64 }
    fn write(&self, line: std::fmt::Arguments<'_>) {
        let mut lines = lock(&self.lines);
        let _ = lines.write_fmt(line);
        lines.push('\n');
    }
    fn repeated(&self, start: u64, all: &[Repeated]) {
        for one in all {
            self.write(format_args!("H\t{start}\t{}\t{}\t{}\t{}", one.name, one.count, one.wall / 1000, thread()));
        }
    }
}

/// A stage of one thread, recorded when it is dropped.
pub struct Span(Option<(Name, Instant, u64, Vec<Repeated>)>);
impl Span {
    pub fn new(name: impl Into<Name>) -> Self {
        if recorder().is_none() { return Self(None); }
        let outer = REPEATED.try_with(|all| std::mem::take(&mut *all.borrow_mut())).unwrap_or_default();
        Self(Some((name.into(), Instant::now(), cpu::now(), outer)))
    }
}
impl Drop for Span {
    fn drop(&mut self) {
        let (Some((name, start, cpu, outer)), Some(all)) = (self.0.take(), recorder()) else { return };
        let (wall, cpu) = (start.elapsed().as_micros() as u64, cpu::now().saturating_sub(cpu));
        let cpu = (cpu as f64 / all.cycles_per_us) as u64;
        let inner = REPEATED.try_with(|repeated| std::mem::replace(&mut *repeated.borrow_mut(), outer)).unwrap_or_default();
        let start = all.at(start);
        all.write(format_args!("S\t{name}\t{start}\t{wall}\t{cpu}\t{}", thread()));
        all.repeated(start, &inner);
    }
}

/// A stage that awaits, or that ends on another thread than it began.
pub struct Wait(Option<(Name, Instant)>);
impl Wait {
    pub fn new(name: impl Into<Name>) -> Self { Self::since(name, Instant::now()) }
    pub fn since(name: impl Into<Name>, start: Instant) -> Self { Self(recorder().map(|_| (name.into(), start))) }
}
impl Drop for Wait {
    fn drop(&mut self) {
        let (Some((name, start)), Some(all)) = (self.0.take(), recorder()) else { return };
        all.write(format_args!("A\t{name}\t{}\t{}\t0\t{}", all.at(start), start.elapsed().as_micros(), thread()));
    }
}

/// A short stage that repeats. Its count and total are written with the stage around it.
pub struct Repeat(Option<(Name, Instant)>);
impl Repeat { pub fn new(name: impl Into<Name>) -> Self { Self(recorder().map(|_| (name.into(), Instant::now()))) } }
impl Drop for Repeat {
    fn drop(&mut self) { if let Some((name, start)) = self.0.take() { add(name, start.elapsed()); } }
}

fn add(name: Name, wall: Duration) {
    let _ = REPEATED.try_with(|all| {
        let mut all = all.borrow_mut();
        let wall = wall.as_nanos() as u64;
        match all.iter_mut().find(|one| one.name == name) {
            Some(one) => { one.count += 1; one.wall += wall; }
            None => all.push(Repeated { name, count: 1, wall }),
        }
    });
}

pub fn mark(name: impl Into<Name>) {
    if let Some(all) = recorder() { all.write(format_args!("M\t{}\t{}\t0\t0\t{}", name.into(), all.at(Instant::now()), thread())); }
}

pub fn enabled() -> bool { recorder().is_some() }
pub fn statement_begins() { let _ = STATEMENTS.try_with(|all| all.borrow_mut().push(Instant::now())); }
pub fn statement_ends(sql: &str) {
    let Some(start) = STATEMENTS.try_with(|all| all.borrow_mut().pop()).ok().flatten() else { return };
    let wall = start.elapsed();
    let mut name = String::from("sql:");
    for word in sql.split_ascii_whitespace() {
        name.push_str(word);
        name.push(' ');
        if name.len() > 90 { break; }
    }
    add(Cow::Owned(name.replace('\t', " ")), wall);
}

#[macro_export]
macro_rules! span { ($name:expr) => { $crate::spans::Span::new($name) } }
#[macro_export]
macro_rules! wait_span { ($name:expr) => { $crate::spans::Wait::new($name) } }
#[macro_export]
macro_rules! hot { ($name:expr) => { $crate::spans::Repeat::new($name) } }

/// The CPU time of the calling thread, in a unit that `cycles_per_us` counts in a microsecond.
#[cfg(target_os = "windows")]
mod cpu {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentThread() -> isize;
        fn QueryThreadCycleTime(thread: isize, cycles: *mut u64) -> i32;
    }
    pub(super) fn now() -> u64 {
        let mut cycles = 0;
        unsafe { QueryThreadCycleTime(GetCurrentThread(), &mut cycles) };
        cycles
    }
    // The best of several short spins, so that a preempted one does not count.
    pub(super) fn cycles_per_us() -> f64 {
        (0..10).map(|_| {
            let (start, cycles) = (std::time::Instant::now(), now());
            while start.elapsed().as_micros() < 2_000 { std::hint::spin_loop(); }
            (now() - cycles) as f64 / start.elapsed().as_nanos() as f64 * 1000.0
        }).fold(1.0, f64::max)
    }
}
#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
mod cpu {
    #[repr(C)]
    struct Timespec { seconds: i64, nanos: i64 }
    extern "C" { fn clock_gettime(clock: i32, time: *mut Timespec) -> i32; }
    pub(super) fn now() -> u64 {
        let mut time = Timespec { seconds: 0, nanos: 0 };
        unsafe { clock_gettime(3, &mut time) };
        time.seconds as u64 * 1_000_000_000 + time.nanos as u64
    }
    pub(super) fn cycles_per_us() -> f64 { 1000.0 }
}
#[cfg(not(any(target_os = "windows", all(target_os = "linux", target_pointer_width = "64"))))]
mod cpu {
    pub(super) fn now() -> u64 { 0 }
    pub(super) fn cycles_per_us() -> f64 { 1.0 }
}
