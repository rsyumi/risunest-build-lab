//! Gives memory back after work that allocates much. The Windows heap keeps most of what a send or a display frees, which
//! soon is more than the app still uses.

use std::{ptr::null_mut, sync::{mpsc, LazyLock}, thread, time::Duration};
use windows_sys::Win32::System::Memory::{HeapOptimizeResources, HeapSetInformation};
use windows_sys::Win32::System::SystemServices::{HEAP_OPTIMIZE_RESOURCES_CURRENT_VERSION, HEAP_OPTIMIZE_RESOURCES_INFORMATION};

/// How long no work may end before the heap is trimmed: the displays of a streamed reply end one after another.
const QUIET: Duration = Duration::from_secs(2);

/// Trims the heap once no more work ends for a moment.
pub(crate) fn soon() {
    static ENDED: LazyLock<mpsc::SyncSender<()>> = LazyLock::new(|| start(QUIET, || { trim(); }));
    // A full queue already holds a call the thread has not seen.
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

/// Whether Windows took the request, which names no heap and so applies to all of the process.
fn trim() -> bool {
    let request = HEAP_OPTIMIZE_RESOURCES_INFORMATION { Version: HEAP_OPTIMIZE_RESOURCES_CURRENT_VERSION, Flags: 0 };
    unsafe { HeapSetInformation(null_mut(), HeapOptimizeResources, (&raw const request).cast(), size_of_val(&request)) != 0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn the_heap_is_trimmed_once_after_the_last_work_of_each_burst() {
        let quiet = Duration::from_millis(400);
        let (trimmed, trims) = mpsc::channel();
        let ended = start(quiet, move || trimmed.send(Instant::now()).unwrap());
        for _ in 0..2 {
            for _ in 0..2 {
                let _ = ended.try_send(());
                thread::sleep(quiet / 4);
            }
            let last = Instant::now();
            let _ = ended.try_send(());
            assert!(trims.recv_timeout(Duration::from_secs(20)).unwrap() >= last + quiet);
        }
        assert!(trims.recv_timeout(quiet * 2).is_err());
    }

    #[test]
    fn windows_takes_the_request() { assert!(trim()); }
}
