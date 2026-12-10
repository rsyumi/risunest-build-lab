//! Keep-alive experiment: a native ticker that shows whether the app process kept
//! running, and a loopback stream that sends one event per second.
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Default)]
struct Ticker {
    ticks: u64,
    max_gap_ms: u128,
    long_gaps: Vec<(u128, u128)>,
}

struct Running {
    stop: Arc<AtomicBool>,
    ticker: Arc<Mutex<Ticker>>,
}

static RUNNING: Mutex<Option<Running>> = Mutex::new(None);

fn phase_allowed() -> Result<(), String> {
    if crate::ios_bench_phase().starts_with("keepalive-") {
        Ok(())
    } else {
        Err("Keep-alive verification phase required".into())
    }
}

#[tauri::command]
pub fn ios_bench_keepalive_start(seconds: u64) -> Result<serde_json::Value, String> {
    phase_allowed()?;
    let stop = Arc::new(AtomicBool::new(false));
    let ticker = Arc::new(Mutex::new(Ticker::default()));
    {
        let stop = stop.clone();
        let ticker = ticker.clone();
        std::thread::spawn(move || {
            let started = Instant::now();
            let mut previous = started;
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(250));
                let now = Instant::now();
                let gap = now.duration_since(previous).as_millis();
                previous = now;
                let mut ticker = ticker.lock().unwrap();
                ticker.ticks += 1;
                ticker.max_gap_ms = ticker.max_gap_ms.max(gap);
                if gap > 1_000 {
                    ticker.long_gaps.push((now.duration_since(started).as_millis(), gap));
                }
            }
        });
    }
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|error| error.to_string())?;
    let port = listener.local_addr().map_err(|error| error.to_string())?.port();
    std::thread::spawn(move || {
        for connection in listener.incoming() {
            let Ok(mut connection) = connection else { continue };
            std::thread::spawn(move || {
                let mut request = [0u8; 2048];
                let _ = connection.read(&mut request);
                let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
                if connection.write_all(head.as_bytes()).is_err() {
                    return;
                }
                for index in 0..seconds {
                    let event = format!("data: {index}\n\n");
                    if connection.write_all(event.as_bytes()).and_then(|_| connection.flush()).is_err() {
                        return;
                    }
                    std::thread::sleep(Duration::from_secs(1));
                }
            });
        }
    });
    *RUNNING.lock().unwrap() = Some(Running { stop, ticker });
    Ok(serde_json::json!({ "port": port }))
}

#[tauri::command]
pub fn ios_bench_keepalive_take() -> Result<serde_json::Value, String> {
    phase_allowed()?;
    let running = RUNNING.lock().unwrap().take().ok_or("Keep-alive ticker not running")?;
    running.stop.store(true, Ordering::Relaxed);
    let ticker = running.ticker.lock().unwrap();
    Ok(serde_json::json!({
        "ticks": ticker.ticks,
        "maxGapMs": ticker.max_gap_ms as u64,
        "longGaps": ticker.long_gaps.iter().map(|(at, gap)| [*at as u64, *gap as u64]).collect::<Vec<_>>(),
    }))
}
