//! Measures the installed agent app on a phone that is only reachable as a shell on the device itself: this program is
//! pushed with the app, starts it, serves the provider, drives the page over the debugging socket of its WebView and
//! reads the memory of both processes. It writes one JSON object per line to `results.jsonl` in its output folder.
//!
//! rustc --edition 2021 -O --target aarch64-linux-android -C linker=<NDK>/aarch64-linux-android30-clang benchmarks/phone/android.rs
//!
//! android <apk> [files] [bytes per file] [sends] [minutes until it gives up]
mod provider;

use provider::{now, Provider, Reply};
use std::{
    fs,
    io::{Read, Write},
    os::{android::net::SocketAddrExt, fd::AsFd, unix::net::{SocketAddr, UnixStream}},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::{atomic::{AtomicU32, AtomicBool, Ordering}, Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

const APP: &str = "io.github.rsyumi.risunest";
const OUTPUT: &str = "/data/local/tmp/phone";
const PAGE: &str = include_str!("../../tests/native/app-run/page.mjs");
const STEPS: &str = include_str!("page.mjs");

type Result<T> = std::result::Result<T, String>;

fn shell(command: &str) -> String {
    let output = Command::new("sh").args(["-c", command]).output();
    output.map_or_else(|error| error.to_string(), |output| format!("{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr)).trim().to_owned())
}
fn quote(text: &str) -> String {
    let mut out = String::from("\"");
    for letter in text.chars() {
        match letter {
            '"' => out.push_str("\\\""), '\\' => out.push_str("\\\\"), '\n' => out.push_str("\\n"), '\r' => out.push_str("\\r"),
            letter if (letter as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", letter as u32)),
            letter => out.push(letter),
        }
    }
    out.push('"');
    out
}
/// A line of the result, on the screen and in a file that can be collected with the pictures. `value` is JSON.
fn say(at: &str, value: &str) {
    let line = format!("{{\"at\":{},\"time\":{},\"value\":{value}}}", quote(at), now());
    println!("{line}");
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(format!("{OUTPUT}/results.jsonl")) { let _ = writeln!(file, "{line}"); }
}

fn base64(text: &str) -> Vec<u8> {
    let (mut out, mut bits, mut held) = (Vec::new(), 0u32, 0);
    for byte in text.bytes() {
        let value = match byte { b'A'..=b'Z' => byte - b'A', b'a'..=b'z' => byte - b'a' + 26, b'0'..=b'9' => byte - b'0' + 52, b'+' => 62, b'/' => 63, _ => continue };
        bits = bits << 6 | u32::from(value);
        held += 6;
        if held >= 8 { held -= 8; out.push((bits >> held) as u8); }
    }
    out
}

/// `std::io::copy` leaves a pipe and a socket to the kernel, which holds the bytes back here.
fn pass(from: &mut impl Read, to: &mut impl Write) -> std::io::Result<()> {
    let mut part = vec![0; 65_536];
    loop {
        let read = from.read(&mut part)?;
        if read == 0 { return Ok(()); }
        to.write_all(&part[..read])?;
    }
}

/// The debugging socket of the app. Only the app's own user may open it, so this program runs once more as that user,
/// which `run-as` allows for a debuggable app, and passes the bytes on.
struct Socket { relay: Child, input: Option<ChildStdin>, output: ChildStdout }
impl Socket {
    fn install() -> String {
        let own = std::env::current_exe().map(|path| path.display().to_string()).unwrap_or_default();
        shell(&format!("cat {own} | run-as {APP} sh -c 'cat > phone-relay && chmod 700 phone-relay'"))
    }
    fn connect(pid: u32) -> std::io::Result<Self> {
        let mut relay = Command::new("run-as").args([APP, "./phone-relay", "relay", &pid.to_string()]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()?;
        let (input, output) = (relay.stdin.take(), relay.stdout.take().unwrap());
        Ok(Self { relay, input, output })
    }
    /// What the second copy of this program does. A failure is its only output.
    fn relay(pid: &str) -> std::io::Result<()> {
        let mut socket = UnixStream::connect_addr(&SocketAddr::from_abstract_name(format!("webview_devtools_remote_{pid}"))?)?;
        let (mut input, mut output) = (fs::File::from(std::io::stdin().as_fd().try_clone_to_owned()?), fs::File::from(std::io::stdout().as_fd().try_clone_to_owned()?));
        let mut sent = socket.try_clone()?;
        thread::spawn(move || { let _ = pass(&mut input, &mut sent); std::process::exit(0); });
        pass(&mut socket, &mut output)
    }
}
impl Read for Socket { fn read(&mut self, data: &mut [u8]) -> std::io::Result<usize> { self.output.read(data) } }
impl Write for Socket {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> { self.input.as_mut().unwrap().write(data) }
    fn flush(&mut self) -> std::io::Result<()> { self.input.as_mut().unwrap().flush() }
}
impl Drop for Socket {
    /// The relay belongs to another user. It ends by itself when its input does.
    fn drop(&mut self) { self.input = None; let _ = self.relay.wait(); }
}

/// The page of the app over its debugging socket.
struct Page { socket: Socket, id: u64 }
impl Page {
    fn open(pid: u32) -> Result<Self> {
        let list = |()| -> std::io::Result<String> {
            let mut socket = Socket::connect(pid)?;
            socket.write_all(b"GET /json HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;
            let (mut answer, mut part) = (Vec::new(), [0; 4096]);
            // The server keeps the connection open after its answer.
            loop {
                let read = socket.read(&mut part)?;
                answer.extend_from_slice(&part[..read]);
                let text = String::from_utf8_lossy(&answer);
                let whole = text.split_once("\r\n\r\n").is_some_and(|(head, body)| head.lines()
                    .find_map(|line| line.to_ascii_lowercase().strip_prefix("content-length:")?.trim().parse().ok()).is_some_and(|size: usize| body.len() >= size));
                if read == 0 || whole { return Ok(text.into_owned()); }
            }
        };
        let answer = list(()).map_err(|error| format!("debugging socket: {error}"))?;
        let entry = answer.split('{').find(|entry| entry.contains("tauri.localhost") && entry.contains("webSocketDebuggerUrl"))
            .ok_or_else(|| format!("no page in {} bytes: {}", answer.len(), answer.chars().take(300).collect::<String>()))?;
        let path = entry.split("/devtools/page/").nth(1).and_then(|rest| rest.split('"').next()).ok_or("no address of the page")?;
        let mut socket = Socket::connect(pid).map_err(|error| error.to_string())?;
        write!(socket, "GET /devtools/page/{path} HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: c3ludGhldGljLXBob25lLTE=\r\nSec-WebSocket-Version: 13\r\n\r\n").map_err(|error| error.to_string())?;
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            socket.read_exact(&mut byte).map_err(|error| format!("handshake: {error}"))?;
            head.push(byte[0]);
        }
        if !head.starts_with(b"HTTP/1.1 101") { return Err(format!("handshake: {}", String::from_utf8_lossy(&head))); }
        let mut page = Self { socket, id: 0 };
        page.call("Inspector.enable", "{}")?;
        Ok(page)
    }
    fn write(&mut self, kind: u8, data: &[u8]) -> std::io::Result<()> {
        let mut frame = vec![0x80 | kind];
        match data.len() {
            size @ 0..=125 => frame.push(0x80 | size as u8),
            size @ 126..=65535 => { frame.push(0x80 | 126); frame.extend((size as u16).to_be_bytes()); }
            size => { frame.push(0x80 | 127); frame.extend((size as u64).to_be_bytes()); }
        }
        // A mask of zeros leaves the data as it is.
        frame.extend([0; 4]);
        frame.extend(data);
        self.socket.write_all(&frame)
    }
    fn read(&mut self) -> Result<String> {
        let mut text = Vec::new();
        loop {
            let mut take = |size: usize| -> Result<Vec<u8>> {
                let mut data = vec![0; size];
                self.socket.read_exact(&mut data).map_err(|error| format!("the page's socket ended: {error}"))?;
                Ok(data)
            };
            let head = take(2)?;
            let size = match head[1] & 127 {
                126 => u16::from_be_bytes(take(2)?.try_into().unwrap()) as usize,
                127 => u64::from_be_bytes(take(8)?.try_into().unwrap()) as usize,
                size => size as usize,
            };
            let data = take(size)?;
            match head[0] & 15 {
                0 | 1 => { text.extend(data); if head[0] & 0x80 != 0 { return Ok(String::from_utf8_lossy(&text).into_owned()); } }
                8 => return Err("the page's socket was closed".into()),
                9 => self.write(10, &data).map_err(|error| error.to_string())?,
                _ => {}
            }
        }
    }
    fn call(&mut self, method: &str, params: &str) -> Result<String> {
        self.id += 1;
        self.write(1, format!("{{\"id\":{},\"method\":\"{method}\",\"params\":{params}}}", self.id).as_bytes()).map_err(|error| error.to_string())?;
        let start = format!("{{\"id\":{},", self.id);
        loop {
            let message = self.read()?;
            if message.starts_with(&start) { return Ok(message); }
            if message.contains("Inspector.targetCrashed") { return Err("the system ended the process of the page".into()); }
        }
    }
    fn evaluate(&mut self, source: &str) -> Result<String> {
        self.call("Runtime.evaluate", &format!("{{\"expression\":{},\"awaitPromise\":true,\"returnByValue\":true}}", quote(source)))
    }
    /// Runs a step of `page.mjs` and gives its JSON.
    fn step(&mut self, name: &str, args: &str) -> Result<String> {
        let answer = self.evaluate(&format!("__phone.run({}, {args}).then(value => btoa(unescape(encodeURIComponent(value))))", quote(name)))?;
        let value = answer.split("\"value\":\"").nth(1).and_then(|rest| rest.split('"').next()).ok_or_else(|| answer.chars().take(600).collect::<String>())?;
        let value = String::from_utf8_lossy(&base64(value)).into_owned();
        say(name, &value);
        if value.starts_with("{\"error\"") { Err(value) } else { Ok(value) }
    }
}

/// The highest memory of a process since the last mark, in kB.
#[derive(Clone, Copy, Default)]
struct Peak { private: u64, rss: u64 }
#[derive(Default)]
struct Watch { app: AtomicU32, page: AtomicU32, peaks: Mutex<[Peak; 2]>, free: Mutex<u64>, ended: AtomicBool }

fn field(text: &str, name: &str) -> u64 {
    text.lines().find_map(|line| line.strip_prefix(name)).and_then(|rest| rest.split_whitespace().next()).and_then(|value| value.parse().ok()).unwrap_or(0)
}
/// Memory of its own (with what is in the compressed swap), all resident memory and the highest resident memory ever, in kB.
fn memory(pid: u32) -> Option<(Peak, u64)> {
    let text = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let rss = field(&text, "VmRSS:");
    (rss > 0).then(|| (Peak { private: field(&text, "RssAnon:") + field(&text, "VmSwap:"), rss }, field(&text, "VmHWM:")))
}
fn free() -> u64 { field(&fs::read_to_string("/proc/meminfo").unwrap_or_default(), "MemAvailable:") }

impl Watch {
    fn start() -> Arc<Self> {
        let watch = Arc::new(Self::default());
        let own = watch.clone();
        thread::spawn(move || loop {
            for (index, pid) in [&own.app, &own.page].into_iter().enumerate() {
                let pid = pid.load(Ordering::Relaxed);
                if pid == 0 { continue; }
                match memory(pid) {
                    Some((now, _)) => {
                        let peak = &mut own.peaks.lock().unwrap()[index];
                        *peak = Peak { private: peak.private.max(now.private), rss: peak.rss.max(now.rss) };
                    }
                    None => if !own.ended.swap(true, Ordering::Relaxed) { say("process ended", &format!("{{\"which\":\"{}\",\"pid\":{pid}}}", ["app", "page"][index])); }
                }
            }
            let free = free();
            let mut least = own.free.lock().unwrap();
            if *least == 0 || free < *least { *least = free; }
            drop(least);
            thread::sleep(Duration::from_millis(50));
        });
        watch
    }
    /// The memory now and the peaks since the last mark, in MB.
    fn mark(&self, at: &str) {
        let peaks = std::mem::take(&mut *self.peaks.lock().unwrap());
        let least = std::mem::take(&mut *self.free.lock().unwrap());
        let part = |pid: &AtomicU32, peak: Peak| {
            let (now, highest) = memory(pid.load(Ordering::Relaxed)).unwrap_or_default();
            format!("{{\"private\":{},\"rss\":{},\"peakPrivate\":{},\"peakRss\":{},\"highestRss\":{}}}", now.private / 1024, now.rss / 1024, peak.private / 1024, peak.rss / 1024, highest / 1024)
        };
        say(&format!("memory: {at}"), &format!("{{\"app\":{},\"page\":{},\"free\":{},\"leastFree\":{}}}", part(&self.app, peaks[0]), part(&self.page, peaks[1]), free() / 1024, least / 1024));
    }
}

fn wait<T>(label: &str, seconds: u64, mut read: impl FnMut() -> Option<T>) -> Result<T> {
    let end = Instant::now() + Duration::from_secs(seconds);
    loop {
        if let Some(value) = read() { return Ok(value); }
        if Instant::now() > end { return Err(format!("timeout: {label}")); }
        thread::sleep(Duration::from_millis(200));
    }
}
fn renderers() -> Vec<u32> {
    shell("ps -A -o PID,NAME").lines().filter(|line| line.contains("webview") && line.contains("sandboxed_process")).filter_map(|line| line.split_whitespace().next()?.parse().ok()).collect()
}
fn picture(name: &str) { shell(&format!("screencap -p {OUTPUT}/{name}.png")); }

struct Phone { provider: Provider, watch: Arc<Watch> }
impl Phone {
    /// Starts the app and connects to its page. `measured` leaves out the first start, whose library is replaced.
    fn launch(&self, measured: bool) -> Result<Page> {
        let before = renderers();
        let from = Instant::now();
        let started = shell(&format!("am start -W -n {APP}/.MainActivity"));
        let pid: u32 = wait("the process of the app", 60, || shell(&format!("pidof -s {APP}")).parse().ok()).map_err(|error| format!("{error}: {started}"))?;
        let mut page = None;
        let mut last = String::new();
        wait("the page of the app", 120, || {
            match Page::open(pid) { Ok(open) => page = Some(open), Err(error) => last = error }
            page.is_some().then_some(())
        }).map_err(|error| format!("{error}: {last}"))?;
        let mut page = page.unwrap();
        wait("the bridge of the app", 60, || page.evaluate("String(!!globalThis.__TAURI_INTERNALS__?.invoke && !!document.body)").ok()?.contains("\"true\"").then_some(()))?;
        for (source, install) in [(PAGE, "installPageTools"), (STEPS, "installPhoneSteps")] {
            let answer = page.evaluate(&format!("(() => {{ {}\n{install}() }})()", source.replace("export function", "function")))?;
            if answer.contains("exceptionDetails") { return Err(answer.chars().take(600).collect()); }
        }
        let renderer = renderers().into_iter().find(|pid| !before.contains(pid)).unwrap_or(0);
        self.watch.ended.store(false, Ordering::Relaxed);
        self.watch.app.store(pid, Ordering::Relaxed);
        self.watch.page.store(renderer, Ordering::Relaxed);
        if measured {
            page.step("ready", "{}")?;
            say("started", &format!("{{\"ms\":{},\"app\":{pid},\"page\":{renderer}}}", from.elapsed().as_millis()));
        }
        Ok(page)
    }
    fn kill(&self) {
        self.watch.app.store(0, Ordering::Relaxed);
        self.watch.page.store(0, Ordering::Relaxed);
        shell(&format!("am force-stop {APP}"));
        thread::sleep(Duration::from_secs(2));
    }
    /// The memory once the app is quiet, with what the system itself counts for the app's process, in kB.
    fn rest(&self, at: &str) {
        thread::sleep(Duration::from_secs(8));
        self.watch.mark(at);
        let counted = shell(&format!("dumpsys meminfo {}", self.watch.app.load(Ordering::Relaxed)));
        for (name, start) in [("system", "TOTAL PSS:"), ("native heap", "Native Heap ")] {
            if let Some(line) = counted.lines().map(str::trim).find(|line| line.starts_with(start)) { say(&format!("{name}: {at}"), &quote(&line.split_whitespace().collect::<Vec<_>>().join(" "))); }
        }
    }
    fn request(&self, before: usize, pressed: &str) -> Result<()> {
        let request = wait("the request", 300, || self.provider.requests().get(before).cloned())?;
        let at: u64 = pressed.trim_start_matches("{\"at\":").trim_end_matches('}').parse().unwrap_or(0);
        say("request", &format!("{{\"afterMs\":{},\"readMs\":{},\"bytes\":{}}}", request.at.saturating_sub(at), request.read - request.at, request.bytes));
        Ok(())
    }
    /// One send with its reply. A send that the app refuses is a result.
    fn send(&self, page: &mut Page, text: &str, label: &str) -> Result<()> {
        let before = self.provider.requests().len();
        self.provider.plan(Reply { label: label.into(), words: 40, delay_ms: 20 });
        let pressed = page.step("send", &format!("{{\"text\":{}}}", quote(text)))?;
        let settled = page.step("settled", &format!("{{\"label\":{}}}", quote(label)))?;
        if settled.contains("\"end\":\"reply\"") { self.request(before, &pressed) } else { Ok(()) }
    }

    fn files(&self) -> Result<()> {
        let mut page = self.launch(true)?;
        self.rest("start");
        page.step("open", "{\"id\":\"files\",\"shown\":\"C0002z\"}")?;
        self.rest("files open");
        self.send(&mut page, "What do you hear?", "HEARD")?;
        self.watch.mark("files sent");
        self.rest("files rest");
        page.step("stored", "{\"id\":\"files\"}")?;
        picture("files");
        // The history sends the files once more.
        self.send(&mut page, "And what else?", "AGAIN")?;
        self.watch.mark("files sent again");
        self.rest("files rest again");
        thread::sleep(Duration::from_secs(60));
        self.rest("files idle");
        page.step("state", "{}")?;
        self.kill();
        Ok(())
    }
    fn sends(&self, count: usize) -> Result<()> {
        let mut page = self.launch(true)?;
        self.rest("start");
        page.step("open", "{\"id\":\"long\",\"shown\":\"A1999z\"}")?;
        self.rest("2,000 messages open");
        for index in 1..=count {
            self.send(&mut page, &format!("Synthetic question {index}?"), &format!("REPLY{index:03}E"))?;
            self.watch.mark(&format!("send {index}"));
        }
        self.rest("sends rest");
        thread::sleep(Duration::from_secs(30));
        self.watch.mark("sends idle");
        page.step("stored", "{\"id\":\"long\"}")?;
        page.step("state", "{}")?;
        picture("long");
        // A reply that is stopped keeps what has arrived.
        page.step("open", "{\"id\":\"short\",\"shown\":\"B0005z\"}")?;
        self.provider.plan(Reply { label: "STOPPED".into(), words: 600, delay_ms: 50 });
        page.step("send", "{\"text\":\"Tell me a long story.\"}")?;
        page.step("shown", "{\"label\":\"STOPPED\"}")?;
        thread::sleep(Duration::from_secs(3));
        page.step("stop", "{}")?;
        thread::sleep(Duration::from_secs(1));
        let last = self.provider.requests().last().cloned().unwrap_or_default();
        say("stopped request", &format!("{{\"sent\":{},\"closed\":{}}}", last.sent, last.closed));
        page.step("stored", "{\"id\":\"short\"}")?;
        self.send(&mut page, "One more question.", "AFTERWARDS")?;
        page.step("stored", "{\"id\":\"short\"}")?;
        self.kill();
        // The replies are there after a new start.
        let mut page = self.launch(true)?;
        page.step("stored", "{\"id\":\"long\"}")?;
        page.step("stored", "{\"id\":\"short\"}")?;
        self.kill();
        Ok(())
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let apk = args.first().expect("the path of the app");
    if apk == "relay" {
        if let Err(error) = Socket::relay(&args[1]) { println!("relay: {error}"); }
        return;
    }
    let number = |index: usize, other: usize| args.get(index).and_then(|value| value.parse().ok()).unwrap_or(other);
    let (files, bytes, sends) = (number(1, 6), number(2, 15_000_000), number(3, 10));
    shell(&format!("rm -rf {OUTPUT}; mkdir -p {OUTPUT}"));
    // What is written until then can still be collected.
    let minutes = number(4, 30) as u64;
    thread::spawn(move || { thread::sleep(Duration::from_secs(minutes * 60)); failed("time", "it took too long"); std::process::exit(1); });
    let property = |name: &str| quote(&shell(&format!("getprop {name}")));
    say("device", &format!("{{\"model\":{},\"release\":{},\"sdk\":{},\"totalMb\":{},\"user\":{},\"webview\":{}}}", property("ro.product.model"), property("ro.build.version.release"),
        property("ro.build.version.sdk"), field(&fs::read_to_string("/proc/meminfo").unwrap_or_default(), "MemTotal:") / 1024, quote(&shell("id -un")),
        quote(shell("dumpsys webviewupdate").lines().find(|line| line.contains("Current WebView package")).unwrap_or("").trim())));
    shell("svc power stayon true; input keyevent KEYCODE_WAKEUP; wm dismiss-keyguard");
    shell(&format!("pm uninstall {APP}"));
    say("install", &quote(&shell(&format!("pm install -t -g {apk}"))));
    say("relay", &quote(&Socket::install()));
    let phone = Phone { provider: Provider::start(0).expect("a loopback port"), watch: Watch::start() };
    let run = || -> Result<()> {
        let mut page = phone.launch(false)?;
        page.step("seed", &format!("{{\"origin\":\"http://127.0.0.1:{}\",\"files\":{files},\"bytes\":{bytes}}}", phone.provider.port))?;
        picture("seeded");
        phone.kill();
        // A part that fails, also because the system ended the app, leaves the others to be measured.
        for (name, result) in [("files", phone.files()), ("sends", phone.sends(sends))] {
            if let Err(error) = result { failed(name, &error); phone.kill(); }
        }
        Ok(())
    };
    if let Err(error) = run() { failed("seed", &error); }
    let exits = shell(&format!("dumpsys activity exit-info {APP}"));
    for exit in exits.lines().filter(|line| line.contains("reason=")) { say("exit", &quote(exit.trim())); }
    shell(&format!("am force-stop {APP}; pm uninstall {APP}"));
}
fn failed(name: &str, error: &str) {
    picture(&format!("failed-{name}"));
    say(&format!("failed: {name}"), &quote(error));
}
