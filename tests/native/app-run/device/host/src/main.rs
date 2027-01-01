//! A small JavaScript host for the app checks on a phone. It gives a bundle what `../node` builds the modules of Node.js from: files, processes, TCP, a clock and some bytes work.
//! `app-run-host <bundle.js> [arguments]` runs a bundle, `app-run-host --steps <file>` runs a shell script in its own folder, which finds this program as `$HOST`.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::{fs, thread};

use rquickjs::{CatchResultExt, Context, Ctx, Exception, Function, Object, Result, Runtime, TypedArray, Value};
use sha2::Digest;

enum Event {
    Accepted(u32, u32),
    Opened(u32),
    Data(u32, Vec<u8>),
    Errors(u32, Vec<u8>),
    Ended(u32),
    Sent(u32),
    Failed(u32, String),
    Exited(u32, i32, i32),
}

enum Out {
    Bytes(Vec<u8>),
    Finish,
}

struct Link {
    stream: TcpStream,
    out: Sender<Out>,
}

static EVENTS: OnceLock<Sender<Event>> = OnceLock::new();
static LINKS: OnceLock<Mutex<HashMap<u32, Link>>> = OnceLock::new();
static CHILDREN: OnceLock<Mutex<HashMap<u32, u32>>> = OnceLock::new();
static BEGAN: OnceLock<Instant> = OnceLock::new();
static ARGUMENTS: OnceLock<Vec<String>> = OnceLock::new();
static NEXT: AtomicU32 = AtomicU32::new(1);

fn next() -> u32 { NEXT.fetch_add(1, Ordering::Relaxed) }
fn tell(event: Event) { let _ = EVENTS.get().unwrap().send(event); }
fn links() -> std::sync::MutexGuard<'static, HashMap<u32, Link>> { LINKS.get_or_init(Default::default).lock().unwrap() }
fn children() -> std::sync::MutexGuard<'static, HashMap<u32, u32>> { CHILDREN.get_or_init(Default::default).lock().unwrap() }
fn bytes(data: &TypedArray<'_, u8>) -> Vec<u8> { data.as_raw().map(|raw| unsafe { raw.as_ref() }.to_vec()).unwrap_or_default() }
fn or_throw<'js, T>(ctx: &Ctx<'js>, value: std::io::Result<T>, what: &str) -> Result<T> {
    value.map_err(|error| Exception::throw_message(ctx, &format!("{what}: {error}")))
}

/// Takes a connection into the table and tells of it, with a thread that reads it and one that writes it.
fn carry(id: u32, stream: TcpStream, event: Event) {
    let _ = stream.set_nodelay(true);
    let (out, queue) = channel::<Out>();
    let (mut reading, mut writing) = (stream.try_clone().unwrap(), stream.try_clone().unwrap());
    links().insert(id, Link { stream, out });
    tell(event);
    thread::spawn(move || {
        for item in queue {
            let done = match item {
                Out::Bytes(data) => writing.write_all(&data),
                Out::Finish => writing.shutdown(Shutdown::Write).map(|()| tell(Event::Sent(id))),
            };
            if let Err(error) = done { tell(Event::Failed(id, error.to_string())); break }
        }
    });
    thread::spawn(move || {
        let mut buffer = vec![0u8; 256 * 1024];
        loop {
            match reading.read(&mut buffer) {
                Ok(0) => break tell(Event::Ended(id)),
                Ok(count) => tell(Event::Data(id, buffer[..count].to_vec())),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => break tell(Event::Failed(id, error.to_string())),
            }
        }
    });
}

fn listen<'js>(ctx: Ctx<'js>, port: u16) -> Result<Vec<u32>> {
    let listener = or_throw(&ctx, TcpListener::bind(("127.0.0.1", port)), "listen")?;
    let (server, port) = (next(), listener.local_addr().unwrap().port());
    // The process ends with the run, so a listener that nobody needs any more only refuses.
    thread::spawn(move || for stream in listener.incoming().flatten() {
        let id = next();
        carry(id, stream, Event::Accepted(server, id));
    });
    Ok(vec![server, u32::from(port)])
}

fn connect(port: u16) -> u32 {
    let id = next();
    thread::spawn(move || match TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_secs(5)) {
        Ok(stream) => carry(id, stream, Event::Opened(id)),
        Err(error) => tell(Event::Failed(id, error.to_string())),
    });
    id
}

fn send(id: u32, data: TypedArray<'_, u8>) -> bool { links().get(&id).is_some_and(|link| link.out.send(Out::Bytes(bytes(&data))).is_ok()) }
fn finish(id: u32) { if let Some(link) = links().get(&id) { let _ = link.out.send(Out::Finish); } }
fn destroy(id: u32) { if let Some(link) = links().remove(&id) { let _ = link.stream.shutdown(Shutdown::Both); } }

fn command(words: &[String]) -> Command {
    let mut command = Command::new(&words[0]);
    command.args(&words[1..]).stdin(Stdio::null());
    command
}

/// Starts a program. Its output goes to the file if one is named, else it comes as events.
fn start<'js>(ctx: Ctx<'js>, words: Vec<String>, file: String) -> Result<u32> {
    let id = next();
    let mut command = command(&words);
    if file.is_empty() { command.stdout(Stdio::piped()).stderr(Stdio::piped()); }
    else { command.stdout(or_throw(&ctx, fs::File::create(&file), &file)?).stderr(Stdio::null()); }
    let mut child = or_throw(&ctx, command.spawn(), &words[0])?;
    children().insert(id, child.id());
    let output = child.stdout.take().map(|pipe| forward(id, pipe, Event::Data));
    let errors = child.stderr.take().map(|pipe| forward(id, pipe, Event::Errors));
    thread::spawn(move || {
        for thread in [output, errors].into_iter().flatten() { let _ = thread.join(); }
        let status = child.wait();
        children().remove(&id);
        let (code, signal) = status.map(|status| (status.code().unwrap_or(-1), status.signal().unwrap_or(0))).unwrap_or((-1, 0));
        tell(Event::Exited(id, code, signal));
    });
    Ok(id)
}
fn forward(id: u32, mut pipe: impl Read + Send + 'static, event: fn(u32, Vec<u8>) -> Event) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut buffer = vec![0u8; 64 * 1024];
        while let Ok(count @ 1..) = pipe.read(&mut buffer) { tell(event(id, buffer[..count].to_vec())) }
    })
}
fn stop(id: u32, signal: i32) {
    let Some(pid) = children().get(&id).copied() else { return };
    let _ = Command::new("kill").arg(format!("-{signal}")).arg(pid.to_string()).status();
}
/// Runs a program to its end and holds everything up meanwhile.
fn run<'js>(ctx: Ctx<'js>, words: Vec<String>) -> Result<Object<'js>> {
    let output = or_throw(&ctx, command(&words).output(), &words[0])?;
    let found = Object::new(ctx.clone())?;
    found.set("status", output.status.code())?;
    found.set("stdout", TypedArray::<u8>::new(ctx.clone(), output.stdout)?)?;
    found.set("stderr", TypedArray::<u8>::new(ctx, output.stderr)?)?;
    Ok(found)
}

fn read<'js>(ctx: Ctx<'js>, path: String) -> Result<TypedArray<'js, u8>> {
    let data = or_throw(&ctx, fs::read(&path), &path)?;
    TypedArray::new(ctx, data)
}
fn write<'js>(ctx: Ctx<'js>, path: String, data: TypedArray<'js, u8>, append: bool) -> Result<()> {
    let file = fs::OpenOptions::new().write(true).create(true).append(append).truncate(!append).open(&path);
    or_throw(&ctx, file.and_then(|mut file| file.write_all(&bytes(&data))), &path)
}
/// The size of a file, -1 for a folder and -2 for nothing.
fn size(path: String) -> f64 { fs::metadata(path).map_or(-2.0, |found| if found.is_dir() { -1.0 } else { found.len() as f64 }) }
fn list<'js>(ctx: Ctx<'js>, path: String) -> Result<Vec<String>> {
    let found = or_throw(&ctx, fs::read_dir(&path), &path)?;
    Ok(found.flatten().map(|entry| entry.file_name().to_string_lossy().into_owned()).collect())
}
fn folder<'js>(ctx: Ctx<'js>, path: String) -> Result<()> { or_throw(&ctx, fs::create_dir_all(&path), &path) }
fn remove(path: String) { let _ = if size(path.clone()) == -1.0 { fs::remove_dir_all(path) } else { fs::remove_file(path) }; }

fn now() -> f64 { SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64() * 1000.0 }
fn elapsed() -> f64 { BEGAN.get().unwrap().elapsed().as_secs_f64() * 1000.0 }
fn arguments() -> Vec<String> { ARGUMENTS.get().unwrap().clone() }
fn variable(name: String) -> Option<String> { std::env::var(name).ok() }
fn say(text: String) { println!("{text}"); let _ = std::io::stdout().flush(); }
/// Ends this process and the programs that it started.
fn leave(code: i32) {
    for pid in children().values() { let _ = Command::new("kill").arg(pid.to_string()).status(); }
    std::process::exit(code)
}

fn encode<'js>(ctx: Ctx<'js>, text: rquickjs::String<'js>) -> Result<TypedArray<'js, u8>> {
    let text = text.to_string_lossy()?;
    TypedArray::new(ctx, text.into_bytes())
}
fn decode(data: TypedArray<'_, u8>) -> String { String::from_utf8_lossy(&bytes(&data)).into_owned() }
const LETTERS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
fn to_base64(data: TypedArray<'_, u8>) -> String {
    let data = bytes(&data);
    let mut text = Vec::with_capacity(data.len().div_ceil(3) * 4);
    for part in data.chunks(3) {
        let all = u32::from(part[0]) << 16 | u32::from(*part.get(1).unwrap_or(&0)) << 8 | u32::from(*part.get(2).unwrap_or(&0));
        for index in 0..4 { text.push(if index <= part.len() { LETTERS[(all >> (18 - index * 6) & 63) as usize] } else { b'=' }) }
    }
    String::from_utf8(text).unwrap()
}
fn from_base64<'js>(ctx: Ctx<'js>, text: String) -> Result<TypedArray<'js, u8>> {
    let (mut data, mut all, mut bits) = (Vec::with_capacity(text.len() / 4 * 3), 0u32, 0);
    for letter in text.bytes() {
        let letter = match letter { b'-' => b'+', b'_' => b'/', other => other };
        let Some(value) = LETTERS.iter().position(|one| *one == letter) else { continue };
        all = all << 6 | value as u32;
        bits += 6;
        if bits >= 8 { bits -= 8; data.push((all >> bits) as u8) }
    }
    TypedArray::new(ctx, data)
}
fn sha256(data: TypedArray<'_, u8>) -> String { sha2::Sha256::digest(bytes(&data)).iter().map(|byte| format!("{byte:02x}")).collect() }
// The engine takes an u32 for a signed number.
fn crc32(data: TypedArray<'_, u8>, before: f64) -> f64 {
    f64::from(!bytes(&data).iter().fold(!(before as u32), |value, byte| (0..8).fold(value ^ u32::from(*byte), |value, _| value >> 1 ^ if value & 1 == 1 { 0xedb8_8320 } else { 0 })))
}
fn adler32(data: TypedArray<'_, u8>) -> f64 {
    let (low, high) = bytes(&data).iter().fold((1u32, 0u32), |(low, high), byte| { let low = (low + u32::from(*byte)) % 65521; (low, (high + low) % 65521) });
    f64::from(high << 16 | low)
}

fn install<'js>(ctx: &Ctx<'js>) -> Result<()> {
    let host = Object::new(ctx.clone())?;
    macro_rules! offer { ($($name:ident)*) => { $(host.set(stringify!($name), Function::new(ctx.clone(), $name)?)?;)* } }
    offer!(listen connect send finish destroy start stop run read write size list folder remove now elapsed arguments variable say leave encode decode to_base64 from_base64 sha256 crc32 adler32);
    ctx.globals().set("__host", host)
}

/// Runs the jobs of the engine, the timers that are due and then whatever comes first, the next event or the next timer.
fn serve(runtime: &Runtime, context: &Context, events: &Receiver<Event>) {
    loop {
        while runtime.is_job_pending() {
            context.with(|ctx| if ctx.drain_jobs().is_err() { eprintln!("a job failed") });
        }
        // The page of the bundle answers how long there is nothing to do, and 0 while more is due.
        let wait = context.with(|ctx| call(&ctx, "__tick", ()).and_then(|value| value.as_number()).unwrap_or(1.0));
        if wait <= 0.0 || runtime.is_job_pending() { continue }
        match events.recv_timeout(Duration::from_secs_f64(wait.min(60_000.0) / 1000.0)) {
            Ok(event) => context.with(|ctx| dispatch(&ctx, event)),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}
fn call<'js, A: rquickjs::function::IntoArgs<'js>>(ctx: &Ctx<'js>, name: &str, args: A) -> Option<Value<'js>> {
    let function = ctx.globals().get::<_, Function>(name).ok()?;
    match function.call::<A, Value>(args).catch(ctx) {
        Ok(value) => Some(value),
        Err(error) => { eprintln!("{name} failed: {error}"); None }
    }
}
fn dispatch(ctx: &Ctx<'_>, event: Event) {
    let array = |data: Vec<u8>| TypedArray::<u8>::new(ctx.clone(), data).ok();
    match event {
        Event::Accepted(server, id) => call(ctx, "__event", (server, "accept", id)),
        Event::Opened(id) => call(ctx, "__event", (id, "open")),
        Event::Data(id, data) => call(ctx, "__event", (id, "data", array(data))),
        Event::Errors(id, data) => call(ctx, "__event", (id, "errors", array(data))),
        Event::Ended(id) => call(ctx, "__event", (id, "end")),
        Event::Sent(id) => call(ctx, "__event", (id, "sent")),
        Event::Failed(id, error) => call(ctx, "__event", (id, "fail", error)),
        Event::Exited(id, code, signal) => call(ctx, "__event", (id, "exit", code, signal)),
    };
}

fn main() {
    let arguments: Vec<String> = std::env::args().collect();
    BEGAN.get_or_init(Instant::now);
    if arguments.get(1).is_some_and(|word| word == "--steps") {
        let file = std::path::Path::new(&arguments[2]);
        let status = Command::new("/system/bin/sh").arg(file).current_dir(file.parent().unwrap()).env("HOST", std::env::current_exe().unwrap()).status().expect("the shell");
        std::process::exit(status.code().unwrap_or(1));
    }
    let source = fs::read_to_string(&arguments[1]).expect("the bundle");
    ARGUMENTS.get_or_init(|| arguments);
    let (sender, events) = channel();
    EVENTS.get_or_init(|| sender);
    // The engine recurses on its own stack for each nested value and call.
    thread::Builder::new().stack_size(64 << 20).spawn(move || {
        let runtime = Runtime::new().expect("the engine");
        runtime.set_max_stack_size(48 << 20);
        runtime.set_gc_threshold(64 << 20);
        let context = Context::full(&runtime).expect("a context");
        context.with(|ctx| {
            install(&ctx).catch(&ctx).map_err(|error| error.to_string()).expect("the host");
            if let Err(error) = ctx.eval::<(), _>(source).catch(&ctx) { eprintln!("{error}"); std::process::exit(1) }
        });
        serve(&runtime, &context, &events);
    }).unwrap().join().unwrap();
}
