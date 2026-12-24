//! Gives memory back after work that allocates much. The allocator of the platform keeps most of what a send or a
//! display frees, which soon is more than the app still uses.

use std::{sync::{mpsc, OnceLock}, thread, time::Duration};

/// How long no work may end before the heap is trimmed: the displays of a streamed reply end one after another.
const QUIET: Duration = Duration::from_secs(2);

/// Trims the heap once no more work ends for a moment.
pub(crate) fn soon() {
    static ENDED: OnceLock<mpsc::SyncSender<()>> = OnceLock::new();
    after(&ENDED, QUIET, || { trim(); });
}

fn after(ended: &OnceLock<mpsc::SyncSender<()>>, quiet: Duration, trim: impl Fn() + Send + 'static) {
    // A full queue already holds a call the thread has not seen.
    let _ = ended.get_or_init(|| start(quiet, trim)).try_send(());
}

fn start(quiet: Duration, trim: impl Fn() + Send + 'static) -> mpsc::SyncSender<()> {
    let (ended, work) = mpsc::sync_channel(1);
    let _ = thread::Builder::new().name("heap-trim".into()).spawn(move || while work.recv().is_ok() {
        while work.recv_timeout(quiet).is_ok() {}
        trim();
    });
    ended
}

/// Whether Windows took the request, which names no heap and so applies to all of the process.
#[cfg(windows)]
fn trim() -> bool {
    use std::ptr::null_mut;
    use windows_sys::Win32::System::Memory::{HeapOptimizeResources, HeapSetInformation};
    use windows_sys::Win32::System::SystemServices::{HEAP_OPTIMIZE_RESOURCES_CURRENT_VERSION, HEAP_OPTIMIZE_RESOURCES_INFORMATION};
    let request = HEAP_OPTIMIZE_RESOURCES_INFORMATION { Version: HEAP_OPTIMIZE_RESOURCES_CURRENT_VERSION, Flags: 0 };
    unsafe { HeapSetInformation(null_mut(), HeapOptimizeResources, (&raw const request).cast(), size_of_val(&request)) != 0 }
}

/// Whether glibc gave anything back. The call covers the arenas of all threads.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn trim() -> bool { unsafe { libc::malloc_trim(0) != 0 } }

/// Asks all zones for as much as they can give. The answer says nothing: it is 0 also when memory was given back.
#[cfg(target_os = "macos")]
fn trim() {
    unsafe extern "C" { fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize; }
    unsafe { malloc_zone_pressure_relief(std::ptr::null_mut(), 0) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn the_heap_is_trimmed_once_after_the_last_work_of_each_burst() {
        let quiet = Duration::from_millis(400);
        let (trimmed, trims) = mpsc::channel();
        let ended = OnceLock::new();
        let work_ends = || {
            let trimmed = trimmed.clone();
            after(&ended, quiet, move || trimmed.send(Instant::now()).unwrap());
        };
        // The first burst is a single call, which arrives before the thread waits for one.
        for earlier in [0, 2, 2] {
            for _ in 0..earlier {
                work_ends();
                thread::sleep(quiet / 4);
            }
            let last = Instant::now();
            work_ends();
            assert!(trims.recv_timeout(Duration::from_secs(20)).unwrap() >= last + quiet);
        }
        assert!(trims.recv_timeout(quiet * 2).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn windows_takes_the_request() { assert!(trim()); }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn freed_memory_below_a_block_still_in_use_is_given_back() {
        // The memory of a process is measured, and the other tests change it meanwhile.
        const CHILD: &str = "RISUNEST_TEST_HEAP_TRIM";
        if std::env::var_os(CHILD).is_none() {
            let module = module_path!().split_once("::").unwrap().1;
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &format!("{module}::freed_memory_below_a_block_still_in_use_is_given_back")])
                .env(CHILD, "1").output().unwrap();
            let shown = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success() && shown.contains("1 passed"), "{shown}");
            return;
        }
        let private_kib = || std::fs::read_to_string("/proc/self/smaps_rollup").unwrap().lines()
            .find_map(|line| line.strip_prefix("Private_Dirty:")?.split_whitespace().next()?.parse::<usize>().ok()).unwrap();
        let mut blocks: Vec<_> = (0..64 * 1024).map(|_| vec![1u8; 1024]).collect();
        let last = blocks.pop();
        drop(blocks);
        let kept = private_kib();
        assert!(trim());
        assert!(private_kib() + 48 * 1024 < kept);
        drop(last);
    }
}
