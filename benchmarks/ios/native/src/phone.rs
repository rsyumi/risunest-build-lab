//! The provider, the memory of the processes and the record of the phone phases. The record is in Documents, where a
//! run on a rented phone can collect it, and each line is on the disk before the phase goes on.
use std::io::Write;
use std::sync::{Mutex, OnceLock};
use tauri::Manager;

#[path = "../../../phone/provider.rs"]
mod provider;
use provider::{now, Provider, Reply};

/// The same in every phase, because the library of the first one names it.
const PORT: u16 = 47_813;
static PROVIDER: OnceLock<Provider> = OnceLock::new();
static PEAKS: Mutex<Peaks> = Mutex::new(Peaks { app: 0, page: 0, least_free: u64::MAX });
struct Peaks { app: u64, page: u64, least_free: u64 }

fn write(app: &tauri::AppHandle, at: &str, value: &serde_json::Value) -> Result<(), String> {
    let folder = app.path().document_dir().map_err(|e| e.to_string())?.join("phone");
    std::fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(folder.join("results.jsonl")).map_err(|e| e.to_string())?;
    let line = serde_json::json!({ "phase": super::ios_bench_phase(), "at": at, "time": now(), "value": value });
    writeln!(file, "{line}").and_then(|()| file.sync_all()).map_err(|e| e.to_string())
}

/// Starts the provider and the watch of the memory, once for a process. A second call means that the page started again.
#[tauri::command]
pub(crate) fn ios_bench_phone_start(app: tauri::AppHandle) -> Result<serde_json::Value, String> {
    if !super::ios_bench_phase().starts_with("phone-") { return Err("Phone measurement phase required".into()); }
    if let Some(provider) = PROVIDER.get() { return Ok(serde_json::json!({ "port": provider.port, "again": true })); }
    let provider = Provider::start(PORT).map_err(|e| e.to_string())?;
    let port = provider.port;
    if PROVIDER.set(provider).is_err() { return Err("Provider started twice".into()); }
    #[cfg(target_os = "ios")]
    std::thread::spawn(move || loop {
        let _ = app.run_on_main_thread({ let app = app.clone(); move || native::sample_page(&app) });
        for _ in 0..4 {
            let own = native::footprint(0).unwrap_or_default().0;
            let free = native::available();
            let mut peaks = PEAKS.lock().unwrap();
            peaks.app = peaks.app.max(own);
            peaks.least_free = peaks.least_free.min(free);
            drop(peaks);
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    });
    #[cfg(not(target_os = "ios"))]
    let _ = app;
    Ok(serde_json::json!({ "port": port, "again": false }))
}

#[tauri::command]
pub(crate) fn ios_bench_phone_say(app: tauri::AppHandle, at: String, value: serde_json::Value) -> Result<(), String> { write(&app, &at, &value) }

#[tauri::command]
pub(crate) fn ios_bench_phone_plan(label: String, words: usize, delay_ms: u64) -> Result<(), String> {
    PROVIDER.get().ok_or("Provider required")?.plan(Reply { label, words, delay_ms });
    Ok(())
}

#[tauri::command]
pub(crate) fn ios_bench_phone_requests() -> Result<serde_json::Value, String> {
    Ok(PROVIDER.get().ok_or("Provider required")?.requests().iter().map(|request| serde_json::json!({ "at": request.at, "readMs": request.read - request.at,
        "bytes": request.bytes, "sent": request.sent, "ended": request.ended, "closed": request.closed })).collect())
}

/// Records the memory now and the peaks since the last mark, in MB. `free` is what the system still gives the app.
#[tauri::command]
pub(crate) async fn ios_bench_phone_mark(app: tauri::AppHandle, at: String) -> Result<(), String> {
    #[cfg(target_os = "ios")]
    {
        let peaks = std::mem::replace(&mut *PEAKS.lock().unwrap(), Peaks { app: 0, page: 0, least_free: u64::MAX });
        let mb = |bytes: u64| bytes / 1_000_000;
        let (own, highest) = native::footprint(0).unwrap_or_default();
        let page = native::PAGE.lock().unwrap().clone();
        return write(&app, &format!("memory: {at}"), &serde_json::json!({
            "app": { "now": mb(own), "peak": mb(peaks.app), "highest": mb(highest) }, "page": { "peak": mb(peaks.page), "last": page },
            "free": mb(native::available()), "leastFree": mb(peaks.least_free.min(native::available())) }));
    }
    #[cfg(not(target_os = "ios"))]
    { let _ = (app, at); Err("iOS benchmark process required".into()) }
}

/// Ends the process, which is how a phase says that it is over.
#[tauri::command]
pub(crate) fn ios_bench_phone_end() { std::process::exit(0) }

#[cfg(target_os = "ios")]
mod native {
    use objc2::{class, msg_send, rc::autoreleasepool, runtime::{AnyClass, AnyObject}, sel};
    use std::sync::Mutex;
    use tauri::Manager;

    /// What the last look at the page's process gave, with the error of a system that refuses it.
    pub(super) static PAGE: Mutex<Option<serde_json::Value>> = Mutex::new(None);

    extern "C" {
        fn os_proc_available_memory() -> usize;
        fn proc_pid_rusage(pid: i32, flavor: i32, buffer: *mut std::ffi::c_void) -> i32;
    }
    pub(super) fn available() -> u64 { unsafe { os_proc_available_memory() as u64 } }

    /// The footprint that the system limits, now and at its highest, in bytes. 0 is this process.
    pub(super) fn footprint(pid: i32) -> Result<(u64, u64), String> {
        let mut info = std::mem::MaybeUninit::<libc::rusage_info_v4>::zeroed();
        let pid = if pid == 0 { unsafe { libc::getpid() } } else { pid };
        // The call fills the whole structure of the named version.
        if unsafe { proc_pid_rusage(pid, libc::RUSAGE_INFO_V4, info.as_mut_ptr().cast()) } != 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        let info = unsafe { info.assume_init() };
        Ok((info.ri_phys_footprint, info.ri_lifetime_max_phys_footprint))
    }

    /// Asks WebKit, on the main thread, for the process of the page and its footprint.
    pub(super) fn sample_page(app: &tauri::AppHandle) {
        let Some(window) = app.get_webview_window("main") else { return };
        let _ = window.with_webview(|view| autoreleasepool(|_| unsafe {
            let view = &*view.inner().cast::<AnyObject>();
            let known: bool = msg_send![view, respondsToSelector: sel!(_webProcessIdentifier)];
            let pid: i32 = if known { msg_send![view, _webProcessIdentifier] } else { 0 };
            let (mut size, mut source) = (0u64, "none");
            let pool: &AnyClass = class!(WKProcessPool);
            let listed: bool = msg_send![pool, respondsToSelector: sel!(_webContentProcessInfo)];
            if listed {
                let list: *mut AnyObject = msg_send![pool, _webContentProcessInfo];
                let count: usize = if list.is_null() { 0 } else { msg_send![list, count] };
                for index in 0..count {
                    let entry: *mut AnyObject = msg_send![list, objectAtIndex: index];
                    let own: i32 = msg_send![entry, pid];
                    let bytes: u64 = msg_send![entry, physicalFootprint];
                    if own == pid || count == 1 { size = bytes; source = "webkit"; }
                }
            }
            let mut refused = None;
            if size == 0 && pid > 0 {
                match footprint(pid) { Ok((bytes, _)) => { size = bytes; source = "system"; } Err(error) => refused = Some(error) }
            }
            let mut peaks = super::PEAKS.lock().unwrap();
            peaks.page = peaks.page.max(size);
            drop(peaks);
            *PAGE.lock().unwrap() = Some(serde_json::json!({ "pid": pid, "mb": size / 1_000_000, "source": source, "listed": listed, "refused": refused }));
        }));
    }
}
