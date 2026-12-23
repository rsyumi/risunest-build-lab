//! Measures what one trim of the heap gives back after ten sends.

use std::{ffi::{c_int, c_void}, sync::{mpsc, LazyLock}, thread, time::Duration};

const QUIET: Duration = Duration::from_secs(25);

pub(crate) fn soon() {
    static ENDED: LazyLock<mpsc::SyncSender<()>> = LazyLock::new(|| start(QUIET, || {
        let before = memory();
        let from = std::time::Instant::now();
        let answer = trim();
        let took = from.elapsed();
        thread::sleep(Duration::from_secs(3));
        eprintln!("HEAPTRIM before {} KB, after {} KB, took {took:?}, answer {answer}", before / 1024, memory() / 1024);
    }));
    let _ = ENDED.try_send(());
}

fn start(quiet: Duration, trim: impl Fn() + Send + 'static) -> mpsc::SyncSender<()> {
    let (ended, work) = mpsc::sync_channel(1);
    let _ = thread::Builder::new().name("heap-trim".into()).spawn(move || while work.recv().is_ok() {
        while work.recv_timeout(quiet).is_ok() {}
        trim();
    });
    ended
}

#[cfg(unix)]
unsafe fn symbol(name: &std::ffi::CStr) -> *mut c_void { unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) } }

#[cfg(windows)]
fn trim() -> isize { 0 }
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn trim() -> isize { unsafe { libc::malloc_trim(0) as isize } }
#[cfg(target_os = "android")]
fn trim() -> isize {
    let found = unsafe { symbol(c"mallopt") };
    if found.is_null() { return -1; }
    let mallopt: unsafe extern "C" fn(c_int, c_int) -> c_int = unsafe { std::mem::transmute(found) };
    unsafe { mallopt(-101, 0) as isize }
}
#[cfg(any(target_os = "macos", target_os = "ios"))]
fn trim() -> isize {
    unsafe extern "C" { fn malloc_zone_pressure_relief(zone: *mut c_void, goal: usize) -> usize; }
    unsafe { malloc_zone_pressure_relief(std::ptr::null_mut(), 0) as isize }
}

/// Private dirty bytes, or the physical footprint on Apple's systems.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn memory() -> u64 {
    std::fs::read_to_string("/proc/self/smaps_rollup").ok()
        .and_then(|text| text.lines().find_map(|line| line.strip_prefix("Private_Dirty:")?.split_whitespace().next()?.parse::<u64>().ok()))
        .unwrap_or(0) * 1024
}
#[cfg(any(target_os = "macos", target_os = "ios"))]
fn memory() -> u64 {
    let found = unsafe { symbol(c"proc_pid_rusage") };
    if found.is_null() { return 0; }
    let read: unsafe extern "C" fn(c_int, c_int, *mut u64) -> c_int = unsafe { std::mem::transmute(found) };
    let mut usage = [0u64; 64];
    if unsafe { read(std::process::id() as c_int, 4, usage.as_mut_ptr()) } == 0 { usage[9] } else { 0 }
}
#[cfg(windows)]
fn memory() -> u64 { 0 }
